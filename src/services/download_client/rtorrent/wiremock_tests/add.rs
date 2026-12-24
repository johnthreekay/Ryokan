//! `add_torrent`. `load.*` returns 0 for junk, fresh adds and duplicates
//! alike, so the impl checks the URL and the hash list first, reads a link
//! itself, looks for the hash afterwards, and stamps the label through the
//! load's post-load command.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{
    array_response, calls, hash_row, held_row, install_file_loads, install_load, install_xmlrpc,
    int_response, link_server, methods, new_fixture, torrent_file,
};
use crate::services::download_client::AddOutcome;
use crate::services::download_client::rtorrent::RtorrentClient;
use crate::services::download_client::{DownloadClient, is_link_error};
use crate::services::upgrade::client_unreachable;

const MAGNET: &str = "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd";
const HASH_LC: &str = "aabbccddeeff00112233445566778899aabbccdd";
const HASH_UC: &str = "AABBCCDDEEFF00112233445566778899AABBCCDD";

#[tokio::test]
async fn happy_path_returns_added_when_hash_absent_pre_check() {
    let (server, client) = new_fixture().await;
    install_load(&server, "load.start_verbose", vec![hash_row(HASH_LC)]).await;
    let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn silent_0_return_with_existing_hash_reports_already_present() {
    // `load.start_verbose` can't tell a duplicate, so the hash list
    // decides before it is called.
    let (server, client) = new_fixture().await;
    let row = held_row(HASH_LC, (true, 0, 100), "ryokan-test");
    install_xmlrpc(&server, "d.multicall2", array_response(&[row])).await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>load.start_verbose</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(0)
        .mount(&server)
        .await;
    let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

#[tokio::test]
async fn malformed_url_rejected_before_rpc_fires() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(0)
        .mount(&server)
        .await;
    let err = client.add_torrent("not-a-url", HASH_LC).await.unwrap_err();
    assert!(
        err.to_lowercase().contains("scheme") || err.to_lowercase().contains("reject"),
        "malformed URL should be rejected with a clear reason: {err}"
    );
}

#[tokio::test]
async fn schemes_are_matched_case_insensitively() {
    // Schemes are case-insensitive (RFC 3986); some indexers send
    // uppercase.
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    install_load(&server, "load.raw_start", vec![hash_row(&hash)]).await;
    let url = link.uri().replacen("http://", "HTTP://", 1);
    let outcome = client
        .add_torrent(&format!("{url}/file.torrent"), &hash)
        .await
        .expect("add uppercase http");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn add_torrent_paused_sets_all_files_skip_flushes_and_pauses() {
    // `d.pause` alone lets chunks keep flowing, so the paused add must
    // skip every file, flush with `d.update_priorities`, then pause.
    let (server, client) = new_fixture().await;

    // The duplicate check sees nothing; later settle-loop checks see the
    // hash.
    let present_row =
        format!("<array><data><value><string>{HASH_UC}</string></value></data></array>");
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>d.multicall2</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(array_response(&[])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>d.multicall2</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(array_response(&[present_row])))
        .mount(&server)
        .await;

    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;

    // First answer is the `<HASH>.meta` placeholder. Stopping the wait
    // on it would skip only the phantom file and let the real ones flow.
    let meta_row = format!(
        "<array><data>\
            <value><string>{HASH_UC}.meta</string></value>\
            <value><i8>1</i8></value>\
            <value><i8>1</i8></value>\
            <value><i8>0</i8></value>\
            <value><i8>1</i8></value>\
        </data></array>"
    );
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>f.multicall</methodName>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(array_response(&[meta_row])))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let file_row = "<array><data>\
            <value><string>release/file1.mkv</string></value>\
            <value><i8>1000000</i8></value>\
            <value><i8>1</i8></value>\
            <value><i8>0</i8></value>\
            <value><i8>1000</i8></value>\
        </data></array>"
        .to_string();
    let file_row2 = "<array><data>\
            <value><string>release/file2.mkv</string></value>\
            <value><i8>2000000</i8></value>\
            <value><i8>1</i8></value>\
            <value><i8>0</i8></value>\
            <value><i8>2000</i8></value>\
        </data></array>"
        .to_string();
    install_xmlrpc(
        &server,
        "f.multicall",
        array_response(&[file_row, file_row2]),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>f.priority.set</methodName>",
        ))
        .and(body_string_contains("<i8>0</i8>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(2)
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
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.pause</methodName>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;

    client
        .add_torrent_paused(MAGNET, HASH_LC)
        .await
        .expect("add paused");
}

#[tokio::test]
async fn label_command_appears_in_load_start_verbose_body() {
    // The post-load command runs before the torrent starts, so it is
    // never listed unlabeled.
    let (server, client) = new_fixture().await;
    install_load(&server, "load.start_verbose", vec![hash_row(HASH_LC)]).await;
    client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    let loads = calls(&server, "load.start_verbose").await;
    assert_eq!(loads.len(), 1);
    assert!(loads[0].contains("d.custom1.set"), "{}", loads[0]);
    assert!(loads[0].contains("ryokan-test"), "{}", loads[0]);
}

/// The link an indexer proxy serves for a release its tracker has only a
/// magnet for. rtorrent answers 0 to such a link and adds nothing.
#[tokio::test]
async fn a_link_that_redirects_to_a_magnet_adds_the_magnet() {
    let (server, client) = new_fixture().await;
    let link = link_server(ResponseTemplate::new(302).insert_header("Location", MAGNET)).await;
    install_load(&server, "load.start_verbose", vec![hash_row(HASH_LC)]).await;
    let outcome = client
        .add_torrent(&format!("{}/dl?file=a", link.uri()), HASH_LC)
        .await
        .expect("add");
    assert_eq!(outcome, AddOutcome::Added);
    let loads = calls(&server, "load.start_verbose").await;
    assert_eq!(loads.len(), 1);
    assert!(loads[0].contains(MAGNET), "{}", loads[0]);
}

/// The answer to a load says nothing, so a release that never shows in the
/// list is a failed add: recorded as a grab, it would be marked removed and
/// taken again by the next search.
#[tokio::test]
async fn a_load_that_never_shows_in_the_list_is_an_error() {
    let (server, client) = new_fixture().await;
    install_load(&server, "load.start_verbose", vec![]).await;
    let err = client.add_torrent(MAGNET, HASH_LC).await.unwrap_err();
    assert!(err.contains("did not add the release"), "{err}");
}

/// A list that can't be read proves nothing: the download may be under way.
#[tokio::test]
async fn a_list_that_cannot_be_read_after_the_load_is_not_a_failed_add() {
    let (server, client) = new_fixture().await;
    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;
    let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn a_link_with_no_release_behind_it_is_never_loaded() {
    let (server, client) = new_fixture().await;
    let link = link_server(ResponseTemplate::new(404)).await;
    install_load(&server, "load.start_verbose", vec![]).await;
    let err = client
        .add_torrent(&format!("{}/dl?file=a", link.uri()), HASH_LC)
        .await
        .unwrap_err();
    assert!(err.contains("404"), "{err}");
    // Nothing was sent, so a narrowed grab has nothing to ask twice for.
    assert!(is_link_error(&err), "{err}");
    assert!(calls(&server, "load.start_verbose").await.is_empty());
}

/// A release listed with no hash is followed by the hash its file has.
#[tokio::test]
async fn the_files_own_hash_is_the_id_of_a_release_listed_without_one() {
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    install_load(&server, "load.raw_start", vec![hash_row(&hash)]).await;
    let added = client
        .add_torrent_returning_id(&link.uri(), "")
        .await
        .expect("add");
    assert_eq!(added, (AddOutcome::Added, hash));
}

/// A release listed under a wrong hash, already in rtorrent under its own:
/// "added" would let a cancelled picker delete it.
#[tokio::test]
async fn a_release_held_under_its_real_hash_is_not_loaded_again() {
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    let row = held_row(&hash, (true, 0, 100), "");
    install_xmlrpc(&server, "d.multicall2", array_response(&[row])).await;
    install_xmlrpc(&server, "d.custom1.set", int_response(0)).await;
    let added = client
        .add_torrent_returning_id(&link.uri(), HASH_LC)
        .await
        .expect("add");
    assert_eq!(added, (AddOutcome::AlreadyPresent, hash));
}

#[tokio::test]
async fn refuses_a_non_url_release_before_any_request() {
    let (server, client) = super::fixture::new_fixture().await;
    crate::services::download_client::test_helpers::assert_refuses_non_url_releases(
        &client, &server,
    )
    .await;
}

/// rtorrent fetches links one at a time and drops the ones it does not get
/// to within a minute, so grabs sent together must not queue there: each
/// file is handed over, and no link is.
#[tokio::test]
async fn grabs_sent_together_hand_over_their_files_not_their_links() {
    let (server, client) = new_fixture().await;
    install_file_loads(&server, "load.raw_start").await;
    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;
    let mut links = Vec::new();
    for episode in 4..=8 {
        let (file, hash) = torrent_file(&format!("Show - {episode:02} (480p).mkv"));
        let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
        links.push((format!("{}/a.torrent", link.uri()), hash, link));
    }
    let adds = links
        .iter()
        .map(|(url, hash, _)| client.add_torrent(url, hash));
    for added in futures_util::future::join_all(adds).await {
        assert_eq!(added, Ok(AddOutcome::Added));
    }

    assert_eq!(calls(&server, "load.raw_start").await.len(), 5);
    assert!(calls(&server, "load.start_verbose").await.is_empty());
}

/// A pack's `.torrent` can be over the request size rtorrent or its web
/// server allows. The link still gets it in.
#[tokio::test]
async fn a_file_too_big_to_hand_over_goes_as_its_link() {
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>load.raw_start</methodName>",
        ))
        .respond_with(ResponseTemplate::new(413))
        .mount(&server)
        .await;
    install_load(&server, "load.start_verbose", vec![hash_row(&hash)]).await;
    let url = format!("{}/a.torrent", link.uri());
    let outcome = client.add_torrent(&url, &hash).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
    let loads = calls(&server, "load.start_verbose").await;
    assert_eq!(loads.len(), 1);
    assert!(loads[0].contains(&url), "{}", loads[0]);
}

/// And when the link gets it nowhere, the grab fails and says both.
#[tokio::test]
async fn a_file_refused_both_ways_is_an_error() {
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>load.raw_start</methodName>",
        ))
        .respond_with(ResponseTemplate::new(413))
        .mount(&server)
        .await;
    install_load(&server, "load.start_verbose", vec![]).await;
    let err = client.add_torrent(&link.uri(), &hash).await.unwrap_err();
    assert!(err.contains("did not add the release"), "{err}");
    assert!(err.contains("413"), "{err}");
}

/// An error about the release's link, or about the file, is not one about
/// rtorrent: a sync that took it for one would send rtorrent nothing more.
#[tokio::test]
async fn a_dead_link_does_not_read_as_an_unreachable_rtorrent() {
    let (server, client) = new_fixture().await;
    install_load(&server, "load.raw_start", vec![]).await;
    for url in [
        "http://127.0.0.1:9/dl.torrent",
        "http://no-such-host.invalid/dl.torrent",
    ] {
        let err = client.add_torrent(url, HASH_LC).await.unwrap_err();
        assert!(err.contains("no connection to its server"), "{err}");
        assert!(!client_unreachable(&err), "{err}");
    }
    // A loop of redirects.
    let link = link_server(ResponseTemplate::new(302).insert_header("Location", "/again")).await;
    let err = client.add_torrent(&link.uri(), HASH_LC).await.unwrap_err();
    assert!(err.contains("redirects too often"), "{err}");
    assert!(!client_unreachable(&err), "{err}");
    assert!(calls(&server, "load.raw_start").await.is_empty());
}

#[tokio::test]
async fn a_file_the_web_server_refuses_does_not_read_as_an_unreachable_rtorrent() {
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    for (status, named) in [(502, false), (413, true)] {
        let (server, client) = new_fixture().await;
        Mock::given(method("POST"))
            .and(path("/RPC2"))
            .and(body_string_contains(
                "<methodName>load.raw_start</methodName>",
            ))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        install_load(&server, "load.start_verbose", vec![]).await;
        let err = client.add_torrent(&link.uri(), &hash).await.unwrap_err();
        assert!(err.contains("did not add the release"), "{err}");
        assert_eq!(err.contains(&status.to_string()), named, "{err}");
        assert!(!client_unreachable(&err), "{err}");
    }
}

/// rtorrent itself down still ends the pass: every other add would wait out
/// the same error.
#[tokio::test]
async fn an_rtorrent_that_is_down_reads_as_unreachable() {
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    let client = RtorrentClient::new("http://127.0.0.1:9", "", "", "ryokan-test");
    let err = client.add_torrent(&link.uri(), &hash).await.unwrap_err();
    assert!(client_unreachable(&err), "{err}");
}

/// A client whose rtorrent holds `row`'s torrent and answers what adopting
/// it takes.
async fn holding(row: String) -> (wiremock::MockServer, impl DownloadClient) {
    let (server, client) = new_fixture().await;
    install_xmlrpc(&server, "d.multicall2", array_response(&[row])).await;
    for method in ["d.custom1.set", "d.open", "d.start", "d.resume"] {
        install_xmlrpc(&server, method, int_response(0)).await;
    }
    (server, client)
}

/// A release the user once started by hand and stopped part-way: recorded
/// as a grab, it has to download.
#[tokio::test]
async fn grabbing_a_release_that_sits_stopped_starts_it() {
    let (server, client) = holding(held_row(HASH_LC, (false, 90, 10), "")).await;
    let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
    let methods = methods(&server).await;
    for step in ["d.open", "d.start", "d.resume", "d.custom1.set"] {
        assert!(methods.iter().any(|m| m == step), "{step}: {methods:?}");
    }
}

/// A finished torrent the user stopped seeding stays stopped: the import
/// takes it as it is.
#[tokio::test]
async fn grabbing_a_finished_release_does_not_seed_it_again() {
    for row in [
        held_row(HASH_LC, (true, 0, 100), ""),
        held_row(HASH_LC, (false, 0, 40), ""),
    ] {
        let (server, client) = holding(row).await;
        let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
        assert_eq!(outcome, AddOutcome::AlreadyPresent);
        assert!(!methods(&server).await.iter().any(|m| m == "d.start"));
    }
}

/// A torrent rtorrent can't start is no grab: it would never download.
#[tokio::test]
async fn a_stopped_release_that_will_not_start_is_an_error() {
    let (server, client) = new_fixture().await;
    let row = held_row(HASH_LC, (false, 90, 10), "");
    install_xmlrpc(&server, "d.multicall2", array_response(&[row])).await;
    client.add_torrent(MAGNET, HASH_LC).await.unwrap_err();
    assert!(calls(&server, "d.custom1.set").await.is_empty());
}

/// A pack left with one film's file, finished and stopped, grabbed again for
/// another of its files: the newly wanted file needs it running.
#[tokio::test]
async fn narrowing_a_finished_part_of_a_stopped_pack_starts_it() {
    let (server, client) = new_fixture().await;
    // The pre-check's row, then the readiness poll's (hash, base path).
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("d.is_partially_done="))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(array_response(&[held_row(
                HASH_LC,
                (false, 0, 40),
                "",
            )])),
        )
        .mount(&server)
        .await;
    let ready = format!(
        "<array><data><value><string>{HASH_UC}</string></value>\
         <value><string>/downloads/Pack</string></value></data></array>"
    );
    install_xmlrpc(&server, "d.multicall2", array_response(&[ready])).await;
    let files: Vec<String> = [("Film 2.mkv", 1), ("Film 3.mkv", 0)]
        .iter()
        .map(|(name, priority)| {
            format!(
                "<array><data>\
                    <value><string>{name}</string></value>\
                    <value><i8>1000</i8></value>\
                    <value><i8>{priority}</i8></value>\
                    <value><i8>0</i8></value>\
                    <value><i8>10</i8></value>\
                </data></array>"
            )
        })
        .collect();
    install_xmlrpc(&server, "f.multicall", array_response(&files)).await;
    for step in [
        "d.custom1.set",
        "d.open",
        "d.start",
        "d.resume",
        "f.priority.set",
        "d.update_priorities",
        // Asked where a pack is listed under its own folder.
        "d.is_multi_file",
    ] {
        install_xmlrpc(&server, step, int_response(0)).await;
    }

    client
        .add_torrent_with_file_filter(MAGNET, HASH_LC, &mut |_| Some(vec![1]))
        .await
        .expect("narrow");
    assert_eq!(calls(&server, "d.start").await.len(), 1);
    assert_eq!(calls(&server, "f.priority.set").await.len(), 1);
}

/// The picker only looks at a torrent rtorrent already holds, stopped or
/// not: it can be another app's, and Cancel puts nothing back. The label is
/// for the commit to set.
#[tokio::test]
async fn opening_the_picker_leaves_a_held_torrent_as_it_is() {
    for row in [
        held_row(HASH_LC, (false, 90, 10), ""),
        held_row(HASH_LC, (true, 0, 100), ""),
    ] {
        let (server, client) = holding(row).await;
        let outcome = client
            .add_torrent_paused(MAGNET, HASH_LC)
            .await
            .expect("add paused");
        assert_eq!(outcome, AddOutcome::AlreadyPresent);
        assert_eq!(methods(&server).await, ["d.multicall2"]);

        client.take_over(HASH_LC).await.expect("take over");
        let labels = calls(&server, "d.custom1.set").await;
        assert_eq!(labels.len(), 1);
        assert!(labels[0].contains(HASH_UC), "{}", labels[0]);
        assert!(labels[0].contains("ryokan-test"), "{}", labels[0]);
    }
}

/// Sonarr's download of the same release. Ryokan's label in place of its own
/// would hide it from Sonarr, and Ryokan removes what carries its label,
/// files and all, once it has seeded. Every way to add leaves it as it is,
/// stopped or not.
#[tokio::test]
async fn a_torrent_under_another_apps_label_is_refused_and_left_alone() {
    // The second is a label with a space, as ruTorrent stores it.
    for (custom1, shown) in [("tv-sonarr", "tv-sonarr"), ("my%20shows", "my shows")] {
        for add in ["grab", "narrowed", "picker", "confirm"] {
            let (server, client) = holding(held_row(HASH_LC, (false, 90, 10), custom1)).await;
            let err = match add {
                "grab" => client.add_torrent(MAGNET, HASH_LC).await.unwrap_err(),
                "narrowed" => client
                    .add_torrent_with_file_filter(MAGNET, HASH_LC, &mut |_| Some(vec![0]))
                    .await
                    .unwrap_err(),
                "picker" => client
                    .add_torrent_paused(MAGNET, HASH_LC)
                    .await
                    .unwrap_err(),
                _ => client.take_over(HASH_LC).await.unwrap_err(),
            };
            assert!(
                err.contains(&format!("\"{shown}\"")) && err.contains("\"ryokan-test\""),
                "{add}: {err}"
            );
            assert!(!client_unreachable(&err), "{err}");
            assert_eq!(methods(&server).await, ["d.multicall2"], "{add}");
        }
    }
}

/// The same for a release listed with no hash or a wrong one: whose torrent
/// it is shows once the link is read.
#[tokio::test]
async fn another_apps_torrent_is_told_by_the_files_own_hash() {
    for listed_as in ["", HASH_LC] {
        let (server, client) = new_fixture().await;
        let (file, hash) = torrent_file("a.mkv");
        let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
        let row = held_row(&hash, (false, 90, 10), "tv-sonarr");
        install_xmlrpc(&server, "d.multicall2", array_response(&[row])).await;
        let err = client
            .add_torrent_returning_id(&link.uri(), listed_as)
            .await
            .unwrap_err();
        assert!(err.contains("\"tv-sonarr\""), "{err}");
        assert!(methods(&server).await.iter().all(|m| m == "d.multicall2"));
    }
}

/// One added by hand, with no label, is Ryokan's to follow, and so is one
/// whose label ruTorrent wrote its own way. One listed as Ryokan's already
/// is not labeled again.
#[tokio::test]
async fn a_torrent_with_no_label_is_adopted_and_our_own_is_not_labeled_again() {
    for (custom1, set) in [("", 1), ("ryokan%2Dtest", 1), ("ryokan-test", 0)] {
        let (server, client) = holding(held_row(HASH_LC, (true, 0, 100), custom1)).await;
        let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
        assert_eq!(outcome, AddOutcome::AlreadyPresent);
        let labels = calls(&server, "d.custom1.set").await;
        assert_eq!(labels.len(), set, "{custom1:?}");
        assert!(labels.iter().all(|c| c.contains("ryokan-test")));
    }
}

/// Whose it is can't be told, so it is not taken.
#[tokio::test]
async fn a_held_torrent_whose_label_is_not_said_is_left_alone() {
    let (server, client) = holding(hash_row(HASH_LC)).await;
    let err = client.add_torrent(MAGNET, HASH_LC).await.unwrap_err();
    assert!(err.contains("does not say under which label"), "{err}");
    assert_eq!(methods(&server).await, ["d.multicall2"]);
}

/// The look before the add failed, and rtorrent answers a load of what it
/// already has like any other.
#[tokio::test]
async fn a_torrent_found_only_after_the_load_can_be_another_apps() {
    for (custom1, taken) in [
        ("tv-sonarr", None),
        ("ryokan-test", Some(AddOutcome::Added)),
    ] {
        let (server, client) = new_fixture().await;
        Mock::given(method("POST"))
            .and(path("/RPC2"))
            .and(body_string_contains(
                "<methodName>d.multicall2</methodName>",
            ))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let row = held_row(HASH_LC, (false, 90, 10), custom1);
        install_xmlrpc(&server, "d.multicall2", array_response(&[row])).await;
        install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;
        let added = client.add_torrent(MAGNET, HASH_LC).await;
        assert_eq!(added.ok(), taken, "{custom1}");
        assert!(calls(&server, "d.custom1.set").await.is_empty());
        assert!(calls(&server, "d.start").await.is_empty());
    }
}

/// Not knowing whether rtorrent holds it, the picker would skip the files of
/// another app's torrent and delete it on Cancel.
#[tokio::test]
async fn the_picker_adds_nothing_when_it_cannot_tell_a_duplicate() {
    let (server, client) = new_fixture().await;
    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;
    client
        .add_torrent_paused(MAGNET, HASH_LC)
        .await
        .unwrap_err();
    assert!(calls(&server, "load.start_verbose").await.is_empty());
}

/// The picker's add on a link that takes longer to answer than rtorrent
/// takes to list a torrent. Started, the whole pack downloads for as long as
/// the picker is open.
#[tokio::test]
async fn the_picker_loads_a_slow_links_torrent_stopped_with_every_file_skipped() {
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(
        ResponseTemplate::new(200)
            .set_body_bytes(file)
            .set_delay(std::time::Duration::from_millis(2500)),
    )
    .await;
    install_load(&server, "load.raw", vec![hash_row(&hash)]).await;
    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;
    let files: Vec<String> = ["Pack/01.mkv", "Pack/02.mkv", "Pack/03.mkv"]
        .iter()
        .map(|name| {
            format!(
                "<array><data>\
                    <value><string>{name}</string></value>\
                    <value><i8>1000</i8></value>\
                    <value><i8>1</i8></value>\
                    <value><i8>0</i8></value>\
                    <value><i8>10</i8></value>\
                </data></array>"
            )
        })
        .collect();
    install_xmlrpc(&server, "f.multicall", array_response(&files)).await;
    install_xmlrpc(&server, "f.priority.set", int_response(0)).await;
    install_xmlrpc(&server, "d.update_priorities", int_response(0)).await;

    let outcome = client
        .add_torrent_paused(&format!("{}/dl?file=pack", link.uri()), &hash)
        .await
        .expect("add paused");
    assert_eq!(outcome, AddOutcome::Added);

    let methods = methods(&server).await;
    assert_eq!(methods.iter().filter(|m| *m == "load.raw").count(), 1);
    for started in ["load.raw_start", "load.start_verbose", "d.start"] {
        assert!(!methods.iter().any(|m| m == started), "{methods:?}");
    }
    let skipped = calls(&server, "f.priority.set").await;
    assert_eq!(skipped.len(), 3);
    assert!(skipped.iter().all(|c| c.contains("<i8>0</i8>")));
    assert_eq!(methods.last().unwrap(), "d.update_priorities");
}
