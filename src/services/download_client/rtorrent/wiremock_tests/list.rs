//! `list_scoped`: `d.multicall2` over `main`, filtered on custom1.

use super::fixture::{array_response, install_xmlrpc, new_fixture};
use crate::services::download_client::DownloadClient;

#[tokio::test]
async fn list_scoped_parses_multicall2_array_of_rows() {
    let (server, client) = new_fixture().await;
    // list_scoped's columns in order (a missing 14th, d.ignore_commands,
    // reads as unset):
    //   0: d.hash=        <string>
    //   1: d.name=        <string>
    //   2: d.size_bytes=  <i8>
    //   3: d.bytes_done=  <i8>
    //   4: d.down.rate=   <i8>
    //   5: d.custom1=     <string>
    //   6: d.complete=    <i4>
    //   7: d.is_active=   <i4>
    //   8: d.hashing=     <i4>
    //   9: d.is_open=     <i4>
    //  10: d.message=     <string>
    //  11: d.base_path=   <string>
    //  12: d.directory=   <string>
    let row = "<array><data>\
            <value><string>AABBCCDDEEFF00112233445566778899AABBCCDD</string></value>\
            <value><string>Test.Release</string></value>\
            <value><i8>1000000000</i8></value>\
            <value><i8>1000000000</i8></value>\
            <value><i8>0</i8></value>\
            <value><string>ryokan-test</string></value>\
            <value><i4>1</i4></value>\
            <value><i4>0</i4></value>\
            <value><i4>0</i4></value>\
            <value><i4>1</i4></value>\
            <value><string></string></value>\
            <value><string>/downloads/Test.Release</string></value>\
            <value><string>/downloads</string></value>\
        </data></array>"
        .to_string();
    install_xmlrpc(&server, "d.multicall2", array_response(&[row])).await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(items.len(), 1);
    // Uppercase on the wire, lowercase at the trait.
    assert_eq!(items[0].hash, "aabbccddeeff00112233445566778899aabbccdd");
    assert_eq!(items[0].name, "Test.Release");
}

#[tokio::test]
async fn list_scoped_filters_on_custom1_equal_to_label() {
    let (server, client) = new_fixture().await;
    let ours_row = "<array><data>\
            <value><string>AABBCCDDEEFF00112233445566778899AABBCCDD</string></value>\
            <value><string>Ours</string></value>\
            <value><i8>1</i8></value>\
            <value><i8>1</i8></value>\
            <value><i8>0</i8></value>\
            <value><string>ryokan-test</string></value>\
            <value><i4>1</i4></value>\
            <value><i4>0</i4></value>\
            <value><i4>0</i4></value>\
            <value><i4>1</i4></value>\
            <value><string></string></value>\
            <value><string>/downloads/Ours</string></value>\
            <value><string>/downloads</string></value>\
        </data></array>"
        .to_string();
    let theirs_row = "<array><data>\
            <value><string>BBCCDDEEFF00112233445566778899AABBCCDDEE</string></value>\
            <value><string>Theirs</string></value>\
            <value><i8>1</i8></value>\
            <value><i8>1</i8></value>\
            <value><i8>0</i8></value>\
            <value><string>some-other-label</string></value>\
            <value><i4>1</i4></value>\
            <value><i4>0</i4></value>\
            <value><i4>0</i4></value>\
            <value><i4>1</i4></value>\
            <value><string></string></value>\
            <value><string>/downloads/Theirs</string></value>\
            <value><string>/downloads</string></value>\
        </data></array>"
        .to_string();
    install_xmlrpc(
        &server,
        "d.multicall2",
        array_response(&[ours_row, theirs_row]),
    )
    .await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "Ours");
    let all = client.list_all().await.expect("list_all");
    let paths: Vec<&str> = all.iter().map(|item| item.content_path.as_str()).collect();
    assert_eq!(paths, ["/downloads/Ours", "/downloads/Theirs"]);

    let theirs = client
        .held("bbccddeeff00112233445566778899aabbccddee")
        .await
        .expect("answers");
    assert_eq!(theirs.expect("held").category, "some-other-label");
    let gone = client
        .held("ccddeeff00112233445566778899aabbccddeeff")
        .await
        .expect("answers");
    assert!(gone.is_none());
}

#[tokio::test]
async fn list_scoped_empty_multicall2_returns_empty_vec() {
    let (server, client) = new_fixture().await;
    install_xmlrpc(&server, "d.multicall2", array_response(&[])).await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert!(items.is_empty());
}

/// One `d.multicall2` row in list_scoped's 13-column order, with the
/// three flags that decide `seeding_done`.
fn flag_row(hash: &str, complete: i32, is_active: i32, is_open: i32, ignore: i32) -> String {
    format!(
        "<array><data>\
            <value><string>{hash}</string></value>\
            <value><string>Row</string></value>\
            <value><i8>10</i8></value>\
            <value><i8>10</i8></value>\
            <value><i8>0</i8></value>\
            <value><string>ryokan-test</string></value>\
            <value><i4>{complete}</i4></value>\
            <value><i4>{is_active}</i4></value>\
            <value><i4>0</i4></value>\
            <value><i4>{is_open}</i4></value>\
            <value><string></string></value>\
            <value><string>/downloads/Row</string></value>\
            <value><string>/downloads</string></value>\
            <value><i4>{ignore}</i4></value>\
        </data></array>"
    )
}

#[tokio::test]
async fn list_scoped_marks_a_closed_complete_item_as_done_seeding() {
    // Only closed + ignore flag (the ratio-group action) is done. A
    // manual stop stays open, a restart reloads closed without the flag,
    // an active item is still seeding.
    let (server, client) = new_fixture().await;
    let closed = flag_row("AAAA000000000000000000000000000000000001", 1, 0, 0, 1);
    let stopped_open = flag_row("AAAA000000000000000000000000000000000002", 1, 0, 1, 0);
    let seeding = flag_row("AAAA000000000000000000000000000000000003", 1, 1, 1, 0);
    let closed_incomplete = flag_row("AAAA000000000000000000000000000000000004", 0, 0, 0, 1);
    let closed_no_flag = flag_row("AAAA000000000000000000000000000000000005", 1, 0, 0, 0);
    install_xmlrpc(
        &server,
        "d.multicall2",
        array_response(&[
            closed,
            stopped_open,
            seeding,
            closed_incomplete,
            closed_no_flag,
        ]),
    )
    .await;
    let items = client.list_scoped().await.expect("list_scoped");
    let done = |suffix: &str| {
        items
            .iter()
            .find(|i| i.hash.ends_with(suffix))
            .unwrap()
            .seeding_done
    };
    assert!(done("01"), "closed complete item");
    assert!(
        !done("02"),
        "stopped but open: a ruTorrent Stop, not a ratio close"
    );
    assert!(!done("03"), "still seeding");
    assert!(!done("04"), "closed but incomplete");
    assert!(
        !done("05"),
        "closed without the ignore flag: a restart or a custom action"
    );
}

#[tokio::test]
async fn list_scoped_reads_an_empty_client() {
    // A fresh rtorrent 0.16 answers with `<data/>`.
    let (server, client) = new_fixture().await;
    install_xmlrpc(
        &server,
        "d.multicall2",
        r#"<?xml version="1.0"?><methodResponse><params><param><value><array><data/></array></value></param></params></methodResponse>"#.to_string(),
    )
    .await;
    let items = client.list_scoped().await.expect("an empty list is a list");
    assert!(items.is_empty());
}

/// One row in list_scoped's full order, with what decides completion:
/// `d.complete`, then `d.is_partially_done`, `d.wanted_chunks` and
/// `d.completed_chunks` after the ignore flag.
fn chunk_row(hash: &str, flags: (i32, i32, i32), chunks: (i32, i32, i32)) -> String {
    let (complete, is_active, is_open) = flags;
    let (partially_done, wanted, completed) = chunks;
    format!(
        "<array><data>\
            <value><string>{hash}</string></value>\
            <value><string>Row</string></value>\
            <value><i8>9267225</i8></value>\
            <value><i8>6193152</i8></value>\
            <value><i8>0</i8></value>\
            <value><string>ryokan-test</string></value>\
            <value><i4>{complete}</i4></value>\
            <value><i4>{is_active}</i4></value>\
            <value><i4>0</i4></value>\
            <value><i4>{is_open}</i4></value>\
            <value><string></string></value>\
            <value><string>/downloads/Row</string></value>\
            <value><string>/downloads/Row</string></value>\
            <value><i4>0</i4></value>\
            <value><i4>{partially_done}</i4></value>\
            <value><i8>{wanted}</i8></value>\
            <value><i8>{completed}</i8></value>\
        </data></array>"
    )
}

/// A torrent with a file skipped never gets `d.complete`. Once its wanted
/// chunks are all done it is finished (the values rTorrent 0.16.29 gave
/// for a three-file pack with the third file skipped, open and after a
/// stop, close and restart). Still downloading, a half download stopped
/// and closed, and the picker's preview (every file skipped, nothing
/// downloaded) are not; a finished narrowed torrent is never done
/// seeding, which only the ratio close of a complete one is.
#[tokio::test]
async fn list_scoped_reads_a_torrent_with_skipped_files_as_finished_once_its_wanted_chunks_are() {
    use crate::services::download_client::DownloadItemState;
    let (server, client) = new_fixture().await;
    let rows = [
        chunk_row(
            "BBBB000000000000000000000000000000000001",
            (0, 1, 1),
            (1, 0, 378),
        ),
        chunk_row(
            "BBBB000000000000000000000000000000000002",
            (0, 0, 0),
            (1, 0, 378),
        ),
        chunk_row(
            "BBBB000000000000000000000000000000000003",
            (0, 1, 1),
            (0, 311, 75),
        ),
        chunk_row(
            "BBBB000000000000000000000000000000000004",
            (0, 0, 0),
            (0, 383, 183),
        ),
        chunk_row(
            "BBBB000000000000000000000000000000000005",
            (0, 0, 1),
            (1, 0, 0),
        ),
    ];
    install_xmlrpc(&server, "d.multicall2", array_response(&rows)).await;
    let items = client.list_scoped().await.expect("list_scoped");
    let item = |suffix: &str| items.iter().find(|i| i.hash.ends_with(suffix)).unwrap();

    assert_eq!(item("01").state_kind, DownloadItemState::Seeding);
    assert_eq!(item("01").progress, 1.0);
    assert!(!item("01").seeding_done);
    assert_eq!(item("02").state_kind, DownloadItemState::PausedComplete);
    assert!(!item("02").seeding_done);
    assert_eq!(item("03").state_kind, DownloadItemState::Downloading);
    assert_eq!(item("04").state_kind, DownloadItemState::Paused);
    assert_eq!(item("05").state_kind, DownloadItemState::Paused);
    for suffix in ["03", "04", "05"] {
        assert!(!item(suffix).state_kind.is_complete(), "{suffix}");
    }
}
