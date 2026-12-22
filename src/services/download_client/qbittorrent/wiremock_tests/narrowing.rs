//! `add_torrent_with_file_filter`: the torrent is held at its file list
//! until the files are picked.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::download_client::{DownloadClient, SelectiveOutcome};

const LINK: &str = "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd";
const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";

/// Every `POST` answers `Ok.`; `/torrents/files` answers `lists` in
/// order, the last one for good.
async fn mount(server: &MockServer, held: bool, lists: &[Option<[i32; 2]>]) {
    let torrents = if held {
        serde_json::json!([{
            "hash": HASH, "name": "Pack", "size": 2, "progress": 0.0, "dlspeed": 0,
            "state": "stoppedDL", "category": "ryokan-test", "eta": 0
        }])
    } else {
        serde_json::json!([])
    };
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(torrents))
        .mount(server)
        .await;
    for (i, list) in lists.iter().enumerate() {
        let answer = match list {
            None => ResponseTemplate::new(404),
            Some(priorities) => ResponseTemplate::new(200).set_body_json(
                priorities
                    .iter()
                    .enumerate()
                    .map(|(i, priority)| {
                        serde_json::json!({
                            "name": format!("Show - 0{}.mkv", i + 1), "size": 1,
                            "progress": 0.0, "priority": priority
                        })
                    })
                    .collect::<serde_json::Value>(),
            ),
        };
        let mock = Mock::given(method("GET"))
            .and(path("/api/v2/torrents/files"))
            .respond_with(answer);
        if i + 1 < lists.len() {
            mock.up_to_n_times(1).mount(server).await;
        } else {
            mock.mount(server).await;
        }
    }
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .mount(server)
        .await;
}

/// The `POST`s after the login: the endpoint's name and the form.
pub(super) async fn posts(server: &MockServer) -> Vec<(String, String)> {
    let requests = server.received_requests().await.unwrap_or_default();
    requests
        .iter()
        .filter(|r| r.method.as_str() == "POST" && !r.url.path().contains("/auth/"))
        .map(|r| {
            let name = r.url.path().rsplit('/').next().unwrap_or_default();
            (
                name.to_string(),
                String::from_utf8_lossy(&r.body).into_owned(),
            )
        })
        .collect()
}

pub(super) fn names(posts: &[(String, String)]) -> Vec<&str> {
    posts.iter().map(|(name, _)| name.as_str()).collect()
}

#[tokio::test]
async fn the_files_are_picked_before_the_torrent_starts() {
    let (server, client) = new_fixture().await;
    mount(&server, false, &[Some([1, 1])]).await;

    let outcome = client
        .add_torrent_with_file_filter(LINK, HASH, &mut |_| Some(vec![1]))
        .await
        .unwrap();

    assert!(matches!(outcome, SelectiveOutcome::Filtered(ids) if ids == [1]));
    let posts = posts(&server).await;
    assert_eq!(names(&posts), ["add", "filePrio", "filePrio", "start"]);
    for field in [
        "stopCondition=MetadataReceived",
        "stopped=false",
        "paused=false",
    ] {
        assert!(posts[0].1.contains(field), "{field} in {}", posts[0].1);
    }
    assert!(posts[1].1.contains("id=0&priority=0"), "{}", posts[1].1);
}

/// The pack's files, one of them at priority 0. Wins over [`mount`]'s.
async fn mount_pack_with_a_skipped_file(server: &MockServer) {
    let file = |name: &str, priority: i32| serde_json::json!({"name": name, "size": 1, "progress": 0.0, "priority": priority});
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            file("Pack/readme.txt", 0),
            file("Pack/Show S2 - 01.mkv", 1),
            file("Pack/Show S2 - 02.mkv", 1),
        ])))
        .mount(server)
        .await;
}

/// qBittorrent's "Excluded file names" sets the matching files of a fresh
/// add to priority 0. No earlier grab chose them.
#[tokio::test]
async fn a_file_qbittorrent_excludes_by_itself_does_not_stop_the_narrowing() {
    let (server, client) = new_fixture().await;
    mount_pack_with_a_skipped_file(&server).await;
    mount(&server, false, &[None]).await;

    let outcome = client
        .add_torrent_with_file_filter(LINK, HASH, &mut |_| Some(vec![1]))
        .await
        .unwrap();

    assert!(matches!(outcome, SelectiveOutcome::Filtered(ids) if ids == [1]));
    let posts = posts(&server).await;
    assert_eq!(names(&posts), ["add", "filePrio", "filePrio", "start"]);
    assert!(posts[1].1.contains("id=0%7C2&priority=0"), "{}", posts[1].1);
    assert!(posts[2].1.contains("id=1&priority=1"), "{}", posts[2].1);
}

/// In a torrent that was there the same file is an earlier grab's choice:
/// what that grab wants stays wanted.
#[tokio::test]
async fn a_torrent_narrowed_before_only_gains_files() {
    let (server, client) = new_fixture().await;
    mount_pack_with_a_skipped_file(&server).await;
    mount(&server, true, &[None]).await;

    client
        .add_torrent_with_file_filter(LINK, HASH, &mut |_| Some(vec![0, 1]))
        .await
        .unwrap();

    let posts = posts(&server).await;
    assert_eq!(names(&posts), ["filePrio", "start"]);
    assert!(posts[0].1.contains("id=0&priority=1"), "{}", posts[0].1);
}

/// Nothing to narrow: the held torrent is let go.
#[tokio::test]
async fn a_pack_kept_whole_is_started() {
    let (server, client) = new_fixture().await;
    mount(&server, false, &[Some([1, 1])]).await;

    let outcome = client
        .add_torrent_with_file_filter(LINK, HASH, &mut |_| None)
        .await
        .unwrap();

    assert!(matches!(outcome, SelectiveOutcome::FullDownload));
    assert_eq!(names(&posts(&server).await), ["add", "start"]);
}

/// A torrent that was there, stopped before it had its file list, never
/// gets one unless it is started.
#[tokio::test]
async fn a_torrent_stopped_without_its_file_list_is_started_to_fetch_it() {
    let (server, client) = new_fixture().await;
    mount(&server, true, &[None, None, Some([1, 1])]).await;

    let outcome = client
        .add_torrent_with_file_filter(LINK, HASH, &mut |_| Some(vec![0]))
        .await
        .unwrap();

    assert!(matches!(outcome, SelectiveOutcome::Filtered(ids) if ids == [0]));
    assert_eq!(
        names(&posts(&server).await),
        ["start", "filePrio", "filePrio", "start"]
    );
}

/// A plain add leaves the torrent to qBittorrent's own settings.
#[tokio::test]
async fn a_plain_add_is_not_held() {
    let (server, client) = new_fixture().await;
    mount(&server, false, &[None]).await;

    client.add_torrent(LINK, HASH).await.unwrap();

    let posts = posts(&server).await;
    assert_eq!(names(&posts), ["add"]);
    for field in ["stopCondition", "stopped", "paused"] {
        assert!(!posts[0].1.contains(field), "{field} in {}", posts[0].1);
    }
}
