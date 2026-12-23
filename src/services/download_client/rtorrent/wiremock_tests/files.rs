//! `get_files`, and `set_file_wanted`: `f.priority.set` only stages a
//! priority, and nothing changes until `d.update_priorities` runs.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{array_response, calls, install_xmlrpc, int_response, new_fixture};
use crate::services::download_client::test_helpers::RtorrentItem;
use crate::services::download_client::{DownloadClient, compute_content_path};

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

const PACK: &str = "[Judas] Daitoshokan no Hitsujikai (A Good Librarian Like a Good Shepherd) [BD 1080p][HEVC x265 10bit][Eng-Subs]";
const PACK_FILES: &[&str] = &[
    "[Judas] Daitokai - S01E01.mkv",
    "[Judas] Daitokai - S01E02.mkv",
    "Extras/[Judas] Daitokai - NCED01.mkv",
];

/// The save path, the content path and the file names of the one item, as
/// the trait reports them.
async fn reported(item: RtorrentItem) -> (String, String, Vec<String>) {
    let (_server, client) = item.serve().await;
    let listed = client.list_scoped().await.expect("list_scoped");
    let files = client.get_files(HASH_LC).await.expect("get_files");
    assert_eq!(listed.len(), 1);
    // The two calls agree, whichever shape the item has.
    assert_eq!(
        listed[0].content_path,
        compute_content_path(&listed[0].save_path, &files)
    );
    (
        listed[0].save_path.clone(),
        listed[0].content_path.clone(),
        files.into_iter().map(|f| f.name).collect(),
    )
}

/// As qBittorrent, Deluge and Transmission list one: the save folder, and
/// each file with the pack's own folder in front.
#[tokio::test]
async fn a_pack_is_listed_with_its_own_folder_in_front_of_every_file() {
    let item = RtorrentItem::pack(HASH_LC, "/downloads/complete/ryokan", PACK, PACK_FILES);
    let (save_path, content_path, names) = reported(item).await;
    assert_eq!(save_path, "/downloads/complete/ryokan");
    assert_eq!(content_path, format!("/downloads/complete/ryokan/{PACK}"));
    assert_eq!(
        names,
        PACK_FILES
            .iter()
            .map(|f| format!("{PACK}/{f}"))
            .collect::<Vec<_>>()
    );
}

/// A pack closed before rTorrent restarted has no `d.base_path`.
#[tokio::test]
async fn a_closed_pack_is_listed_where_an_open_one_is() {
    let open = RtorrentItem::pack(HASH_LC, "/downloads", PACK, PACK_FILES);
    let closed = RtorrentItem {
        base_path: String::new(),
        ..RtorrentItem::pack(HASH_LC, "/downloads", PACK, PACK_FILES)
    };
    assert_eq!(reported(closed).await, reported(open).await);
}

#[tokio::test]
async fn a_single_file_and_a_pack_without_its_folder_are_listed_as_they_are() {
    let file = "[Judas] Nama-Anaru - S01E11.mkv";
    let single = RtorrentItem {
        hash: HASH_LC,
        name: file.to_string(),
        directory: "/downloads".to_string(),
        base_path: format!("/downloads/{file}"),
        multi_file: false,
        files: vec![file.to_string()],
    };
    assert_eq!(
        reported(single).await,
        (
            "/downloads".to_string(),
            format!("/downloads/{file}"),
            vec![file.to_string()]
        )
    );

    // `d.directory_base.set`: the files lie in the save folder itself.
    let loose = RtorrentItem {
        directory: "/downloads".to_string(),
        base_path: "/downloads".to_string(),
        ..RtorrentItem::pack(HASH_LC, "/downloads", PACK, &PACK_FILES[..2])
    };
    assert_eq!(
        reported(loose).await,
        (
            "/downloads".to_string(),
            "/downloads".to_string(),
            PACK_FILES[..2].iter().map(|f| f.to_string()).collect()
        )
    );
}

/// The narrowing reads the names the import will read.
#[tokio::test]
async fn a_narrowed_pack_is_picked_from_by_the_names_get_files_gives() {
    let item = RtorrentItem::pack(HASH_LC, "/downloads", PACK, PACK_FILES);
    let (_server, client) = item.serve().await;
    let mut offered = Vec::new();
    client
        .add_torrent_with_file_filter(
            &format!("magnet:?xt=urn:btih:{HASH_LC}"),
            HASH_LC,
            &mut |names| {
                offered = names.to_vec();
                None
            },
        )
        .await
        .expect("add with a filter");
    let listed: Vec<String> = client
        .get_files(HASH_LC)
        .await
        .expect("get_files")
        .into_iter()
        .map(|f| f.name)
        .collect();
    assert_eq!(offered, listed);
    assert_eq!(offered[0], format!("{PACK}/{}", PACK_FILES[0]));
}

/// Each file is told by its own index: the pick is wanted and the rest are
/// not. A pack an earlier grab narrowed only gains the pick.
#[tokio::test]
async fn narrowing_wants_the_picked_file_and_leaves_an_earlier_pick_wanted() {
    for (priorities, told) in [
        ([1, 1, 1], vec![(0, 0), (1, 1), (2, 0)]),
        ([1, 0, 0], vec![(1, 1)]),
    ] {
        let item = RtorrentItem::pack(HASH_LC, "/downloads", PACK, PACK_FILES);
        let (server, client) = item.serve().await;
        let rows = priorities.map(|priority| {
            format!(
                "<array><data><value><string>a.mkv</string></value><value><i8>13</i8></value>\
                 <value><i8>{priority}</i8></value><value><i8>0</i8></value>\
                 <value><i8>1</i8></value></data></array>"
            )
        });
        Mock::given(body_string_contains("<methodName>f.multicall</methodName>"))
            .respond_with(ResponseTemplate::new(200).set_body_string(array_response(&rows)))
            .with_priority(1)
            .mount(&server)
            .await;

        client
            .add_torrent_with_file_filter(
                &format!("magnet:?xt=urn:btih:{HASH_LC}"),
                HASH_LC,
                &mut |_| Some(vec![1]),
            )
            .await
            .expect("narrowing");

        let expected: Vec<(String, String)> = told
            .iter()
            .map(|(i, p)| {
                (
                    format!("<string>{HASH_UC}:f{i}</string>"),
                    format!("<i8>{p}</i8>"),
                )
            })
            .collect();
        let sent = calls(&server, "f.priority.set").await;
        assert_eq!(sent.len(), expected.len(), "{sent:#?}");
        for (body, (file, priority)) in sent.iter().zip(&expected) {
            assert!(body.contains(file) && body.contains(priority), "{body}");
        }
    }
}
