//! Adds by an http(s) link. qBittorrent answers `torrents/add` before it
//! fetches a link, so the impl fetches the link and hands over what it
//! holds: the `.torrent` as an upload, or the magnet it redirects to.

use std::time::{Duration, Instant};

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::download_client::{
    AddOutcome, DownloadClient, SelectiveOutcome, is_link_error,
};
use crate::services::torrent_file::torrent_info_hash;

const TORRENT: &[u8] = b"d4:infod6:lengthi5e4:name5:a.mkv12:piece lengthi16384e6:pieces0:ee";

/// An indexer answering its download link with `answer`, and the link.
async fn indexer(answer: ResponseTemplate) -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/1/download"))
        .respond_with(answer)
        .mount(&server)
        .await;
    let link = format!("{}/1/download?apikey=k&file=x", server.uri());
    (server, link)
}

/// `torrents/add` as qBittorrent 5.3 answers a link: accepted, nothing
/// fetched yet.
async fn takes_adds(qbit: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({
            "added_torrent_ids": [], "failure_count": 0, "pending_count": 1, "success_count": 0
        })))
        .mount(qbit)
        .await;
}

/// The bodies of every `torrents/add`, as text.
async fn adds(qbit: &MockServer) -> Vec<String> {
    let is_add = |r: &&Request| r.url.path() == "/api/v2/torrents/add";
    let sent = qbit.received_requests().await.unwrap();
    sent.iter()
        .filter(is_add)
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect()
}

/// A torznab item with no hash whose link redirects to its magnet, as
/// Prowlarr answers for a tracker with magnets only. The hash comes back
/// as the grab's id, so the import finds the download whatever its name.
#[tokio::test]
async fn a_link_that_redirects_to_a_magnet_is_added_by_the_magnet_and_its_hash() {
    const HASH: &str = "4e3fb14ed7db863dfed06b609c1b0f18a8b3a91c";
    let magnet = format!(
        "magnet:?xt=urn:btih:{HASH}&dn=%5BSubsPlease%5D%20Sousou%20no%20Frieren%20-%2006\
         %20(1080p)%20%5BABCD1206%5D.mkv"
    );
    let (_indexer, link) =
        indexer(ResponseTemplate::new(301).insert_header("Location", magnet.as_str())).await;
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;

    let (outcome, id) = client.add_torrent_returning_id(&link, "").await.unwrap();
    assert_eq!((outcome, id.as_str()), (AddOutcome::Added, HASH));
    let adds = adds(&qbit).await;
    assert_eq!(adds.len(), 1);
    assert!(
        adds[0].starts_with("urls=magnet%3A%3Fxt%3Durn%3Abtih%3A4e3fb14e"),
        "{adds:?}"
    );
}

#[tokio::test]
async fn a_torrent_link_is_uploaded_and_its_hash_returned() {
    let (indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(TORRENT)).await;
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;

    let hash = torrent_info_hash(TORRENT).unwrap();
    let (outcome, id) = client.add_torrent_returning_id(&link, "").await.unwrap();
    assert_eq!((outcome, id), (AddOutcome::Added, hash));
    let adds = adds(&qbit).await;
    assert_eq!(adds.len(), 1);
    let add = &adds[0];
    assert!(add.contains(std::str::from_utf8(TORRENT).unwrap()), "{add}");
    assert!(add.contains("filename="), "sent as a file: {add}");
    // Running, whatever qBittorrent's own setting for new torrents is.
    for field in ["stopped", "paused"] {
        let part = format!("name=\"{field}\"\r\n\r\nfalse");
        assert!(add.contains(&part), "{field} in {add}");
    }
    assert!(
        add.contains("name=\"category\"\r\n\r\nryokan-test"),
        "{add}"
    );
    assert!(!add.contains("apikey"), "the link stays here: {add}");
    assert_eq!(indexer.received_requests().await.unwrap().len(), 1);
}

/// The link's own hash is looked up as well: a hashless grab of a release
/// qBittorrent already has must not read as one this add created, or the
/// file picker's cancel would delete it.
#[tokio::test]
async fn a_torrent_link_to_a_release_already_there_adds_nothing() {
    let (_indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(TORRENT)).await;
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;
    let hash = torrent_info_hash(TORRENT).unwrap();
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(held(&hash)))
        .mount(&qbit)
        .await;

    let (outcome, id) = client.add_torrent_returning_id(&link, "").await.unwrap();
    assert_eq!((outcome, id), (AddOutcome::AlreadyPresent, hash));
    assert_eq!(adds(&qbit).await, Vec::<String>::new());
}

fn held(hash: &str) -> serde_json::Value {
    serde_json::json!([{
        "hash": hash, "name": "a.mkv", "size": 5, "progress": 0.5, "dlspeed": 0,
        "state": "downloading", "category": "ryokan-test", "eta": 0
    }])
}

/// `torrents/info` answering `[]` for the first `misses` lookups, then
/// with `hash`.
async fn arrives_after(qbit: &MockServer, misses: u64, hash: &str) {
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .up_to_n_times(misses)
        .mount(qbit)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(held(hash)))
        .mount(qbit)
        .await;
}

/// qBittorrent on libtorrent 2 lists a hybrid torrent under its v2 hash,
/// so its v1 hash would never be found: the grab keeps the id it had.
#[tokio::test]
async fn a_hybrid_torrents_v1_hash_is_not_given_as_its_id() {
    let hybrid = b"d4:infod6:lengthi5e12:meta versioni2e4:name5:a.mkv6:pieces0:ee";
    let (_indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(&hybrid[..])).await;
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;
    let (outcome, id) = client.add_torrent_returning_id(&link, "").await.unwrap();
    assert_eq!((outcome, id.as_str()), (AddOutcome::Added, ""));
    assert!(adds(&qbit).await[0].contains("filename="));
}

/// nginx refuses an upload over 1 MB by default.
#[tokio::test]
async fn a_proxy_that_refuses_the_upload_gets_the_link() {
    let (_indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(TORRENT)).await;
    let (qbit, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .and(wiremock::matchers::body_string_contains("filename="))
        .respond_with(ResponseTemplate::new(413))
        .mount(&qbit)
        .await;
    takes_adds(&qbit).await;
    let hash = torrent_info_hash(TORRENT).unwrap();
    arrives_after(&qbit, 1, &hash).await;
    let added = client.add_torrent_returning_id(&link, "").await;
    assert_eq!(added, Ok((AddOutcome::Added, hash)));
    let adds = adds(&qbit).await;
    assert_eq!(adds.len(), 2);
    assert!(adds[1].starts_with("urls=http"), "{adds:?}");
}

/// A client that can't be logged in to costs the indexer nothing.
#[tokio::test]
async fn a_link_is_not_fetched_for_a_client_that_refuses_the_login() {
    let (indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(TORRENT)).await;
    let qbit = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Fails."))
        .mount(&qbit)
        .await;
    let client = crate::services::download_client::qbittorrent::QbitClient::new(
        &qbit.uri(),
        "admin",
        "wrong",
        "ryokan-test",
    );
    let err = client.add_torrent(&link, "").await.unwrap_err();
    assert!(err.contains("qbit auth failed"), "{err}");
    assert_eq!(indexer.received_requests().await.unwrap().len(), 0);
}

/// The session cookie expired: the upload is sent again after the login.
#[tokio::test]
async fn an_upload_is_repeated_after_a_new_login() {
    let (_indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(TORRENT)).await;
    let (qbit, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .mount(&qbit)
        .await;
    takes_adds(&qbit).await;
    client.add_torrent(&link, "").await.unwrap();
    let adds = adds(&qbit).await;
    assert_eq!(adds.len(), 2);
    assert!(adds.iter().all(|a| a.contains("filename=")), "{adds:?}");
}

/// A usenet indexer saved as Torznab hands out NZBs, and an expired
/// session a login page. qBittorrent accepts either link and drops it
/// afterwards, so neither is sent and the grab fails with the reason.
#[tokio::test]
async fn a_link_that_holds_no_torrent_is_refused_and_not_sent() {
    let nzb = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
               <nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"></nzb>";
    let page = "<!doctype html><html><body>Rate limited. Please log in.</body></html>";
    for (body, said) in [(nzb, "an NZB"), (page, "a web page")] {
        let (_indexer, link) = indexer(ResponseTemplate::new(200).set_body_string(body)).await;
        let (qbit, client) = new_fixture().await;
        takes_adds(&qbit).await;
        let err = client
            .add_torrent_returning_id(&link, "")
            .await
            .unwrap_err();
        assert!(err.contains(said) && is_link_error(&err), "{err}");
        assert!(!err.contains("apikey"), "{err}");
        assert_eq!(adds(&qbit).await, Vec::<String>::new(), "{said}");
    }
}

/// The indexer is down or throttling. qBittorrent would accept the link
/// and drop it, and the item would count as grabbed for good.
#[tokio::test]
async fn a_link_that_answers_an_error_fails_the_grab() {
    for status in [404, 429, 500, 503] {
        let (_indexer, link) = indexer(ResponseTemplate::new(status)).await;
        let (qbit, client) = new_fixture().await;
        takes_adds(&qbit).await;
        for hash in ["", "aabbccddeeff00112233445566778899aabbccdd"] {
            let err = client.add_torrent(&link, hash).await.unwrap_err();
            assert!(err.contains(&format!("answered {status}")), "{err}");
            assert!(is_link_error(&err), "{err}");
            assert!(
                !crate::services::upgrade::client_unreachable(&err),
                "the link failed, not qBittorrent: {err}"
            );
        }
        assert_eq!(adds(&qbit).await, Vec::<String>::new(), "{status}");
    }
}

/// Links Ryokan can't read but qBittorrent may: one that wants a login,
/// one on a host that doesn't answer here, and a login page where the
/// indexer named a hash. qBittorrent gets the link, and the add counts
/// once the torrent is there.
#[tokio::test]
async fn a_link_ryokan_cant_read_counts_once_qbittorrent_has_the_torrent() {
    const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";
    let (_a, wants_login) = indexer(ResponseTemplate::new(403)).await;
    let (_b, login_page) =
        indexer(ResponseTemplate::new(200).set_body_string("<html>Log in</html>")).await;
    // Nothing listens on port 9.
    let no_answer = "http://127.0.0.1:9/1/download".to_string();
    for (link, hash) in [
        (&wants_login, HASH),
        (&wants_login, ""),
        (&login_page, HASH),
        (&no_answer, HASH),
        (&no_answer, ""),
    ] {
        let (qbit, client) = new_fixture().await;
        takes_adds(&qbit).await;
        arrives_after(&qbit, 2, HASH).await;
        let client = client.with_session_wait(std::time::Duration::from_secs(5));
        let added = client.add_torrent_returning_id(link, hash).await;
        assert_eq!(added, Ok((AddOutcome::Added, hash.to_string())), "{link}");
        let adds = adds(&qbit).await;
        assert_eq!(adds.len(), 1);
        assert!(adds[0].starts_with("urls=http"), "{adds:?}");
    }
}

/// The same links when qBittorrent can't fetch them either.
#[tokio::test]
async fn a_link_neither_can_fetch_fails_the_grab() {
    const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";
    // Already there before the add: not what the link brought.
    let other = held("1111111111111111111111111111111111111111");
    for hash in [HASH, ""] {
        let (qbit, client) = new_fixture().await;
        takes_adds(&qbit).await;
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&other))
            .mount(&qbit)
            .await;
        let client = client.with_session_wait(std::time::Duration::from_millis(200));
        let err = client
            .add_torrent("http://127.0.0.1:9/1/download?apikey=k", hash)
            .await
            .unwrap_err();
        assert!(err.contains("no connection to its server"), "{err}");
        assert!(is_link_error(&err), "{err}");
        assert!(!err.contains("apikey"), "{err}");
        assert!(!crate::services::upgrade::client_unreachable(&err), "{err}");
    }
}

/// qBittorrent's log as `/log/main` gives it: `before` the add, and `since`.
async fn logs(qbit: &MockServer, before: &[(i64, String)], since: &[(i64, String)]) {
    let last = before.last().map_or(-1, |(id, _)| *id);
    for (after, entries) in [(-1, before), (last, since)] {
        let entries: Vec<_> = entries
            .iter()
            .map(|(id, message)| {
                serde_json::json!({
                    "id": id, "message": message, "timestamp": 1_766_440_000, "type": 4
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/api/v2/log/main"))
            .and(query_param("last_known_id", after.to_string()))
            .and(query_param("normal", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(entries))
            .up_to_n_times(if after == -1 { 1 } else { u64::MAX })
            .mount(qbit)
            .await;
    }
}

/// The indexer is down. qBittorrent 5 says so in its log at once, in the
/// language it is set to, and nobody waits out the time it could take.
#[tokio::test]
async fn a_dead_link_ends_the_wait_once_qbittorrent_has_logged_it() {
    let link = "http://127.0.0.1:9/1/download?apikey=k&file=x";
    for (hash, said) in [
        (
            "aabbccddeeff00112233445566778899aabbccdd",
            format!("Failed to add torrent. Source: \"{link}\". Reason: \"Connection refused\""),
        ),
        (
            "",
            format!("无法添加 Torrent。来源：“{link}”。原因：“Connection refused”"),
        ),
    ] {
        let (qbit, client) = new_fixture().await;
        takes_adds(&qbit).await;
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&qbit)
            .await;
        logs(&qbit, &[(11, "UPnP: no router".into())], &[(19, said)]).await;

        let asked = Instant::now();
        let err = client
            .add_torrent_returning_id(link, hash)
            .await
            .unwrap_err();

        assert!(asked.elapsed() < Duration::from_secs(10), "{hash:?}");
        assert!(err.contains("no connection to its server"), "{err}");
        assert!(is_link_error(&err), "{err}");
        assert!(!err.contains("apikey"), "{err}");
        assert!(!crate::services::upgrade::client_unreachable(&err), "{err}");
    }
}

/// What the log says of this link before the add is an earlier try's, and
/// what it says since can be another link's. The torrent still comes.
#[tokio::test]
async fn a_warning_that_is_not_about_this_add_does_not_end_the_wait() {
    const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";
    let link = "http://127.0.0.1:9/1/download?apikey=k&file=x";
    let failed = |link: &str| {
        format!("Failed to add torrent. Source: \"{link}\". Reason: \"Connection refused\"")
    };
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;
    arrives_after(&qbit, 2, HASH).await;
    logs(
        &qbit,
        &[(11, failed(link))],
        &[(19, failed(&format!("{link}2")))],
    )
    .await;

    let added = client.add_torrent_returning_id(link, HASH).await;

    assert_eq!(added, Ok((AddOutcome::Added, HASH.to_string())));
}

/// The link failed by the log, and qBittorrent has the torrent all the same:
/// somebody gave it the release another way meanwhile.
#[tokio::test]
async fn a_torrent_that_is_there_outweighs_the_log() {
    const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";
    let link = "http://127.0.0.1:9/1/download";
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;
    arrives_after(&qbit, 1, HASH).await;
    let said = format!("Failed to add torrent. Source: \"{link}\". Reason: \"Timeout\"");
    logs(&qbit, &[], &[(0, said)]).await;

    let added = client.add_torrent_returning_id(link, HASH).await;

    assert_eq!(added, Ok((AddOutcome::Added, HASH.to_string())));
}

/// A link that never comes: qBittorrent would only wait on it in turn, and
/// add the torrent after the grab has ended if it came by then.
#[tokio::test]
async fn a_link_that_never_answers_sends_qbittorrent_nothing() {
    let (_indexer, link) = indexer(
        ResponseTemplate::new(200)
            .set_body_bytes(TORRENT)
            .set_delay(Duration::from_secs(30)),
    )
    .await;
    let (qbit, mut client) = new_fixture().await;
    client.link_timeout = Duration::from_millis(200);
    takes_adds(&qbit).await;

    let err = client.add_torrent(&link, "").await.unwrap_err();

    assert!(err.contains("did not answer"), "{err}");
    assert!(is_link_error(&err), "{err}");
    assert_eq!(adds(&qbit).await, Vec::<String>::new());
}

/// A pack narrowed by its `.torrent` link: the upload is held at its file
/// list like a link would be, and only the wanted file downloads.
#[tokio::test]
async fn a_narrowed_pack_is_uploaded_and_held_at_its_file_list() {
    let hash = torrent_info_hash(TORRENT).unwrap();
    let (_indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(TORRENT)).await;
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;
    lists_two_files(&qbit).await;

    let outcome = client
        .add_torrent_with_file_filter(&link, &hash, &mut |_| Some(vec![1]))
        .await
        .unwrap();

    assert!(matches!(outcome, SelectiveOutcome::Filtered(ids) if ids == [1]));
    let adds = adds(&qbit).await;
    assert_eq!(adds.len(), 1);
    assert!(adds[0].contains("filename="), "{adds:?}");
    for (field, value) in [
        ("stopCondition", "MetadataReceived"),
        ("stopped", "false"),
        ("paused", "false"),
    ] {
        let part = format!("name=\"{field}\"\r\n\r\n{value}");
        assert!(adds[0].contains(&part), "{field} in {}", adds[0]);
    }
}

/// The torrent has another hash than its indexer gave. Waited for under
/// the wrong one, it would stay held at its file list for good.
#[tokio::test]
async fn a_narrowing_add_says_when_the_torrent_has_another_hash() {
    const NAMED: &str = "aabbccddeeff00112233445566778899aabbccdd";
    let (_indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(TORRENT)).await;
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;
    lists_two_files(&qbit).await;

    let err = client
        .add_torrent_with_file_filter(&link, NAMED, &mut |_| Some(vec![1]))
        .await
        .expect_err("not narrowed under the wrong hash");

    assert!(err.contains(&torrent_info_hash(TORRENT).unwrap()), "{err}");
    // The link is good, so the grab goes on under the torrent's own hash.
    assert!(!is_link_error(&err), "{err}");
}

/// Nothing held yet, two files in every list, and every other `POST` is
/// taken.
async fn lists_two_files(qbit: &MockServer) {
    let file =
        |name: &str| serde_json::json!({"name": name, "size": 1, "progress": 0.0, "priority": 1});
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(qbit)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            file("Pack/01.mkv"),
            file("Pack/02.mkv")
        ])))
        .mount(qbit)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(qbit)
        .await;
}

/// With qBittorrent's "Don't create subfolder" a pack's files are listed
/// without the folder that names the show, and the misgrab check removes
/// the pack. Every add asks for the torrent's own layout.
#[tokio::test]
async fn every_add_keeps_the_torrents_own_folder() {
    const HASH: &str = "67800d5b21d0ba4480c264c8586701cd4189b466";
    let magnet = format!("magnet:?xt=urn:btih:{HASH}");
    let (_indexer, link) = indexer(ResponseTemplate::new(200).set_body_bytes(TORRENT)).await;
    let (qbit, client) = new_fixture().await;
    takes_adds(&qbit).await;
    // The list is there at once, so neither picker add waits for it.
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"name": "Pack/01.mkv", "size": 1, "progress": 0.0, "priority": 1}
        ])))
        .mount(&qbit)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&qbit)
        .await;

    client.add_torrent(&magnet, HASH).await.unwrap();
    client.add_torrent_paused(&magnet, HASH).await.unwrap();
    client
        .add_torrent_with_file_filter(&magnet, HASH, &mut |_| None)
        .await
        .unwrap();
    client.add_torrent(&link, "").await.unwrap();

    let adds = adds(&qbit).await;
    assert_eq!(adds.len(), 4);
    for add in &adds[..3] {
        assert!(add.contains("&contentLayout=Original"), "{add}");
    }
    assert!(
        adds[3].contains("name=\"contentLayout\"\r\n\r\nOriginal"),
        "{}",
        adds[3]
    );
}
