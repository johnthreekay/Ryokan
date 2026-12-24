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

/// One row of the delete's lookup: hash, base path, directory, name,
/// complete (these are) and whether the item is multi-file.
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
            {COMPLETE}\
            <value><i8>{}</i8></value>\
        </data></array>",
        i64::from(multi_file)
    )
}

const COMPLETE: &str = "<value><i4>1</i4></value>";

/// The same row for an item with chunks missing.
fn unfinished(row: String) -> String {
    assert!(row.contains(COMPLETE));
    row.replace(COMPLETE, "<value><i4>0</i4></value>")
}

/// The same row with when rTorrent first started the item, in unix seconds.
fn started(row: String, at: u64) -> String {
    let end = "</data></array>";
    assert!(row.ends_with(end));
    row.replace(end, &format!("<value><i8>{at}</i8></value>{end}"))
}

fn a_minute_ago() -> u64 {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap();
    now.as_secs() - 60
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

/// A pack in its own folder below `save`.
fn pack_row(hash: &str, save: &str, name: &str) -> String {
    let folder = format!("{save}/{name}");
    delete_row_of(hash, &folder, &folder, name, true)
}

/// Remove `HASH_UC` with its files from an rtorrent that holds `rows`,
/// through the pool's client for a row with this Download path. The answer
/// is where the queue's Remove says files were left.
async fn delete_through(download_path: &std::path::Path, rows: &[String]) -> Option<String> {
    let (server, _) = new_fixture().await;
    install_xmlrpc(
        &server,
        "d.multicall2",
        super::fixture::array_response(rows),
    )
    .await;
    install_files(&server, "", &["Show - 01.mkv", "Show - 20.mkv"]).await;
    erase_ok(&server).await;
    let client = client_with_download_path(&server, download_path).await;
    let db = crate::test_support::in_memory_pool().await;
    let state = crate::test_support::build_test_app_state(db, Some(client));
    let form = serde_json::json!({ "hash": HASH_LC, "client_id": 1, "delete_files": true });
    let axum::Json(answer) = crate::handlers::downloads::api_delete_torrent(
        axum::extract::State(state),
        axum::Json(serde_json::from_value(form).unwrap()),
    )
    .await
    .expect("delete+fs");
    assert_eq!(calls(&server, "d.erase").await.len(), 1);
    // The rows' columns, in the order they are asked for.
    let lookup = calls(&server, "d.multicall2").await.remove(0);
    let at = |getter: &str| lookup.find(getter).expect(getter);
    assert!(at("d.complete=") < at("d.is_multi_file="));
    assert!(at("d.is_multi_file=") < at("d.timestamp.started="));
    answer["files_left"].as_str().map(str::to_string)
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

/// The same with nothing else in rtorrent to show which folder that is: a
/// pack is grabbed again after its torrent went and its files stayed, and
/// removed while it downloads in `temp`. A single file is no different.
#[tokio::test]
async fn delete_with_files_of_an_unfinished_download_leaves_a_guessed_folder() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let copies = [
        write_file(&tmp.path().join(TWIN), "Show - 01.mkv"),
        write_file(&tmp.path().join(TWIN), "Show - 20.mkv"),
        write_file(tmp.path(), "Show - 13.mkv"),
    ];
    let single = delete_row(
        &format!("{TEMP}/Show - 13.mkv"),
        TEMP,
        "Show - 13.mkv",
        false,
    );
    for row in [pack_row(HASH_UC, TEMP, TWIN), single] {
        // Alone, and with another download beside it that proves nothing.
        let other = unfinished(pack_row(OTHER_UC, TEMP, "Other Show"));
        delete_through(tmp.path(), &[unfinished(row.clone())]).await;
        delete_through(tmp.path(), &[unfinished(row), other]).await;
    }
    for copy in copies {
        assert!(copy.exists(), "{} is gone", copy.display());
    }
}

/// Where Ryokan sees rtorrent's own folder there is nothing to guess, and an
/// unfinished download goes with its files: below the Download path, and with
/// none set.
#[tokio::test]
async fn delete_with_files_removes_an_unfinished_download_it_sees() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let temp = tmp.path().join("temp");
    let finished = write_file(
        &tmp.path().join("complete/ryokan").join(TWIN),
        "Show - 01.mkv",
    );
    let same_paths = temp.to_string_lossy().into_owned();
    for (save, download_path) in [
        (TEMP, tmp.path()),
        (same_paths.as_str(), std::path::Path::new("")),
    ] {
        write_file(&temp.join(TWIN), "Show - 01.mkv");
        delete_through(download_path, &[unfinished(pack_row(HASH_UC, save, TWIN))]).await;
        assert!(!temp.join(TWIN).exists(), "{save}");
    }
    assert!(finished.exists());
}

/// The finished one is still removed, with others on their way in `temp`.
#[tokio::test]
async fn delete_with_files_removes_a_finished_pack_while_others_download() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    write_file(&tmp.path().join(TWIN), "Show - 01.mkv");
    delete_through(
        tmp.path(),
        &[
            unfinished(pack_row(OTHER_UC, TEMP, "Other Show")),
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

/// `write_file`, last written at `time`.
fn write_file_at(
    folder: &std::path::Path,
    file: &str,
    time: std::time::SystemTime,
) -> std::path::PathBuf {
    let path = write_file(folder, file);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|f| f.set_modified(time))
        .unwrap();
    path
}

/// `write_file`, last written an hour ago.
fn an_older_copy(folder: &std::path::Path, file: &str) -> std::path::PathBuf {
    let hour = std::time::Duration::from_secs(3600);
    write_file_at(folder, file, std::time::SystemTime::now() - hour)
}

/// The Download path is filled in with rtorrent's own path. Nothing is
/// guessed then, and an unfinished download at the top of it goes too.
#[tokio::test]
async fn delete_with_files_trusts_a_download_path_that_is_rtorrents_own() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let root = tmp.path().to_string_lossy().into_owned();
    write_file(&tmp.path().join(TWIN), "Show - 01.mkv");
    let single = write_file(tmp.path(), "Show - 13.mkv");
    let single_row = delete_row(&single.to_string_lossy(), &root, "Show - 13.mkv", false);
    for row in [pack_row(HASH_UC, &root, TWIN), single_row] {
        delete_through(tmp.path(), &[started(unfinished(row), a_minute_ago())]).await;
    }
    assert!(!tmp.path().join(TWIN).exists(), "the pack stays");
    assert!(!single.exists(), "the single file stays");
}

/// Downloads run in `/ssd/torrents` and finish in `/hdd/torrents`, and only
/// `/hdd` is there for Ryokan. The folder of the same name is found below the
/// Download path, so nothing says it is a guess, and the copy in it is older.
#[tokio::test]
async fn delete_with_files_leaves_a_copy_in_a_folder_of_the_same_name() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let done = tmp.path().join("torrents");
    let copy = an_older_copy(&done.join(TWIN), "Show - 01.mkv");
    write_file(&done.join("Other Show"), "Show - 01.mkv");
    let pack = unfinished(pack_row(HASH_UC, "/ssd/torrents", TWIN));
    let pack = started(pack, a_minute_ago());
    let other = pack_row(OTHER_UC, "/hdd/torrents", "Other Show");
    delete_through(tmp.path(), &[pack.clone(), other]).await;
    assert!(copy.exists(), "gone, with a finished torrent beside it");
    delete_through(tmp.path(), &[pack]).await;
    assert!(copy.exists(), "gone");
}

/// Complete says nothing of where the torrent is: one loaded over data that
/// is all there gets no finish-move and stays in `temp`.
#[tokio::test]
async fn delete_with_files_of_a_complete_download_in_temp_leaves_an_older_copy() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let copy = an_older_copy(&tmp.path().join(TWIN), "Show - 01.mkv");
    let pack = started(pack_row(HASH_UC, TEMP, TWIN), a_minute_ago());
    delete_through(tmp.path(), &[pack]).await;
    assert!(copy.exists(), "the finished copy is gone");
}

/// The finish-move fails on a folder that is there, and rtorrent has set the
/// torrent's folder to it by then: the kept copy stays, and so do the new
/// files in `temp`, which rtorrent no longer names. With a Download path and
/// with none, for a pack and a single file.
#[tokio::test]
async fn delete_with_files_leaves_the_copy_a_finish_move_failed_on() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let done = tmp.path().join("complete/ryokan");
    let temp = tmp.path().join("temp");
    let files = [
        an_older_copy(&done.join(TWIN), "Show - 01.mkv"),
        an_older_copy(&done.join(TWIN), "Show - 20.mkv"),
        an_older_copy(&done, "Show - 13.mkv"),
        write_file(&temp.join(TWIN), "Show - 01.mkv"),
        write_file(&temp.join(TWIN), "Show - 20.mkv"),
        write_file(&temp, "Show - 13.mkv"),
    ];
    let same_paths = done.to_string_lossy().into_owned();
    for (save, download_path) in [
        (DONE, tmp.path()),
        (same_paths.as_str(), std::path::Path::new("")),
    ] {
        let single = format!("{save}/Show - 13.mkv");
        for row in [
            pack_row(HASH_UC, save, TWIN),
            delete_row(&single, save, "Show - 13.mkv", false),
        ] {
            delete_through(download_path, &[started(row, a_minute_ago())]).await;
        }
        for file in &files {
            assert!(file.exists(), "{save}: {} is gone", file.display());
        }
    }
}

/// A torrent added again over files of its own first run: what it wrote this
/// time goes, and what was there stays, which the page is told. One that was
/// never started wrote nothing.
#[tokio::test]
async fn delete_with_files_leaves_what_was_there_before_the_start() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let done = tmp.path().join("complete/ryokan");
    let same_paths = done.to_string_lossy().into_owned();
    for (save, download_path) in [
        (DONE, tmp.path()),
        (same_paths.as_str(), std::path::Path::new("")),
    ] {
        let old = an_older_copy(&done.join(TWIN), "Show - 01.mkv");
        let new = write_file(&done.join(TWIN), "Show - 20.mkv");
        let pack = pack_row(HASH_UC, save, TWIN);
        let there = Some(done.join(TWIN).to_string_lossy().into_owned());
        let left = delete_through(download_path, &[started(pack.clone(), 0)]).await;
        assert!(old.exists() && new.exists(), "{save}: never started");
        assert_eq!(left, there, "{save}: never started");
        let left = delete_through(download_path, &[started(pack, a_minute_ago())]).await;
        assert!(old.exists(), "{save}: the older file is gone");
        assert!(!new.exists(), "{save}: its own file stays");
        assert_eq!(left, there, "{save}");
    }
}

/// A finished download, its files written after its start, goes: from a
/// folder Ryokan sees, from the top of the Download path, and with none set.
/// An import that hardlinked a file keeps its link.
#[tokio::test]
async fn delete_with_files_removes_what_was_written_after_the_start() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let done = tmp.path().join("complete/ryokan");
    let imported = tmp.path().join("library.mkv");
    let same_paths = done.to_string_lossy().into_owned();
    for (folder, save, download_path) in [
        (done.as_path(), DONE, tmp.path()),
        (tmp.path(), "/downloads", tmp.path()),
        (
            done.as_path(),
            same_paths.as_str(),
            std::path::Path::new(""),
        ),
    ] {
        let episode = write_file(&folder.join(TWIN), "Show - 01.mkv");
        std::fs::hard_link(&episode, &imported).unwrap();
        let pack = started(pack_row(HASH_UC, save, TWIN), a_minute_ago());
        let left = delete_through(download_path, &[pack]).await;
        assert!(!folder.join(TWIN).exists(), "{save}: the pack stays");
        assert_eq!(left, None, "{save}");

        // Stopped, so rtorrent gives no base path.
        let single = write_file(folder, "Show - 13.mkv");
        let row = started(delete_row("", save, "Show - 13.mkv", false), a_minute_ago());
        delete_through(download_path, &[row]).await;
        assert!(!single.exists(), "{save}: the single file stays");
        std::fs::remove_file(&imported).expect("the library's link");
    }
}

/// The same for one that is still downloading in `temp`, or has files
/// skipped, where Ryokan sees `temp` without a Download path. The finished
/// copy of an earlier grab is not in its way.
#[tokio::test]
async fn delete_with_files_removes_an_unfinished_download_without_a_download_path() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let temp = tmp.path().join("temp");
    let kept = an_older_copy(
        &tmp.path().join("complete/ryokan").join(TWIN),
        "Show - 01.mkv",
    );
    write_file(&temp.join(TWIN), "Show - 01.mkv");
    write_file(&temp.join(TWIN), "Show - 20.mkv");
    let pack = unfinished(pack_row(HASH_UC, &temp.to_string_lossy(), TWIN));
    delete_through(std::path::Path::new(""), &[started(pack, a_minute_ago())]).await;
    assert!(!temp.join(TWIN).exists());
    assert!(kept.exists());
}

/// The start is a whole second, so a file of that second is the torrent's.
/// It is measured against the start and not against now: a download from
/// long ago goes as well.
#[tokio::test]
async fn delete_with_files_compares_files_with_the_second_of_the_start() {
    use std::time::Duration;
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let start = a_minute_ago() - 30 * 24 * 3600;
    let at = std::time::UNIX_EPOCH + Duration::from_secs(start);
    let before = write_file_at(
        &tmp.path().join(TWIN),
        "Show - 01.mkv",
        at - Duration::from_millis(1),
    );
    let own = write_file_at(&tmp.path().join(TWIN), "Show - 20.mkv", at);
    let pack = started(
        pack_row(HASH_UC, &tmp.path().to_string_lossy(), TWIN),
        start,
    );
    delete_through(std::path::Path::new(""), &[pack]).await;
    assert!(before.exists(), "older than the start");
    assert!(!own.exists(), "of the start's second");
}

/// Files that were not found are told apart: with no folder where they
/// should be the Download path is wrong, and with one it may be. So are
/// files that are there and may not be the torrent's.
#[test]
fn a_delete_that_leaves_files_says_why() {
    use crate::services::download_client::rtorrent::{DataLeft, find_data};
    use std::path::Path;

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let root = tmp.path().to_string_lossy().into_owned();
    let left = |target: &str, complete: bool, download_path: &str| {
        find_data(Path::new(target), complete, &[], download_path).err()
    };
    let remove = |target: &str, download_path: &str| left(target, true, download_path);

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
    // Something of its name is there, which only a finished one had to be.
    let there = write_file(tmp.path(), "there.mkv");
    assert_eq!(
        left("/downloads/temp/there.mkv", false, &root),
        Some(DataLeft::Unproven(there.clone()))
    );
    assert_eq!(left("/downloads/there.mkv", true, &root), None);
    assert_eq!(left(&there.to_string_lossy(), false, ""), None);
    // A move-mode import took it from a folder that is really there.
    std::fs::create_dir(tmp.path().join("temp")).unwrap();
    assert_eq!(remove("/downloads/temp/x.mkv", &root), None);
    assert_eq!(remove(&format!("{root}/x.mkv"), ""), None);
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
