//! Helpers for the `live_smoke*` tests against real clients on localhost.
//! They build synthetic `.torrent` files with `transmission-create`
//! rather than wait on a public magnet's DHT metadata, which is flaky in
//! containers.

use std::path::PathBuf;

/// A synthetic multi-file `.torrent` in a tempdir. Keep the guard alive:
/// some clients refuse a torrent whose files are missing. `None` (with a
/// skip message) without `transmission-create`.
///
/// Seven zero-filled files, like an anime batch:
/// - `testpack/episode_1.mkv` .. `episode_5.mkv`, 8 KB each (the wanted
///   ones)
/// - `testpack/sample.mkv`, 2 KB
/// - `testpack/readme.txt`, 512 B
pub(crate) fn build_testpack_torrent() -> Option<(tempfile::TempDir, PathBuf)> {
    build_inner("testpack", false)
}

/// [`build_testpack_torrent`] plus a `pack_name.txt` holding `name`, so
/// each name gives a distinct infohash. Eight files.
pub(crate) fn build_named_torrent(name: &str) -> Option<(tempfile::TempDir, PathBuf)> {
    build_inner(name, true)
}

/// Upload a `.torrent` to qBit, paused, in `category`. Sends both
/// `paused` and `stopped` (qBit 5.x renamed it). Returns the hash once qBit
/// lists it, polling for that hash so callers sharing a category don't
/// race.
pub(crate) async fn upload_torrent_file_qbit(
    base_url: &str,
    user: &str,
    pass: &str,
    category: &str,
    torrent_path: &std::path::Path,
) -> String {
    let bytes = std::fs::read(torrent_path).expect("read .torrent");
    let expected = bencode_info_hash(&bytes)
        .expect("bencode_info_hash on uploaded .torrent")
        .to_ascii_lowercase();

    let client = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .expect("reqwest client");
    let login = client
        .post(format!("{base_url}/api/v2/auth/login"))
        .form(&[("username", user), ("password", pass)])
        .send()
        .await
        .expect("qBit login");
    // qBittorrent 5 answers 204, older ones 200.
    assert!(
        login.status().is_success(),
        "qBit login failed: {}",
        login.status()
    );
    let part = reqwest::multipart::Part::bytes(bytes)
        .file_name("testpack.torrent")
        .mime_str("application/x-bittorrent")
        .unwrap();
    let form = reqwest::multipart::Form::new()
        .part("torrents", part)
        .text("category", category.to_string())
        .text("paused", "true")
        .text("stopped", "true");
    let resp = client
        .post(format!("{base_url}/api/v2/torrents/add"))
        .multipart(form)
        .send()
        .await
        .expect("qBit add");
    assert_eq!(resp.status(), 200, "qBit add returned {}", resp.status());

    for _ in 0..10 {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let list_resp = client
            .get(format!("{base_url}/api/v2/torrents/info?hashes={expected}"))
            .send()
            .await
            .expect("qBit info-by-hash");
        let torrents: Vec<serde_json::Value> =
            list_resp.json().await.expect("qBit info-by-hash json");
        if torrents.iter().any(|t| {
            t.get("hash")
                .and_then(|v| v.as_str())
                .map(|h| h.eq_ignore_ascii_case(&expected))
                .unwrap_or(false)
        }) {
            return expected;
        }
    }
    panic!("uploaded torrent {expected} never registered in qBit");
}

/// The v1 infohash of a `.torrent` (SHA-1 of its bencoded `info` dict).
pub(crate) fn bencode_info_hash(bytes: &[u8]) -> Option<String> {
    crate::services::torrent_file::torrent_info_hash(bytes)
}

fn build_inner(name: &str, with_name_file: bool) -> Option<(tempfile::TempDir, PathBuf)> {
    if std::process::Command::new("transmission-create")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping: transmission-create not installed");
        return None;
    }
    let tmp = tempfile::tempdir().expect("tempdir creation failed");
    let pack_dir = tmp.path().join(name);
    std::fs::create_dir(&pack_dir).expect("create pack dir");
    for i in 1..=5 {
        std::fs::write(pack_dir.join(format!("episode_{i}.mkv")), vec![0u8; 8192])
            .expect("write episode file");
    }
    std::fs::write(pack_dir.join("sample.mkv"), vec![0u8; 2048]).expect("write sample");
    std::fs::write(pack_dir.join("readme.txt"), b"test readme").expect("write readme");
    if with_name_file {
        std::fs::write(pack_dir.join("pack_name.txt"), name.as_bytes()).expect("write pack_name");
    }
    let torrent_path = tmp.path().join(format!("{name}.torrent"));
    let output = std::process::Command::new("transmission-create")
        .args([
            "-o",
            torrent_path.to_str().unwrap(),
            "-t",
            "http://localhost:1/announce",
        ])
        .arg(&pack_dir)
        .output()
        .expect("transmission-create spawn failed");
    assert!(
        output.status.success(),
        "transmission-create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some((tmp, torrent_path))
}

/// Release URLs every client must refuse before sending anything: local
/// paths (Transmission's `filename` and rTorrent's `load.start_verbose`
/// would read them on the client's machine), other schemes, and strings
/// that aren't URLs at all.
const NON_URL_RELEASES: &[&str] = &[
    "file:///etc/passwd",
    "/config/torrents/planted.torrent",
    "ftp://tracker.example/x.torrent",
    "javascript:alert(1)",
    "not-a-url",
    "",
    // A second source on its own line, as qBittorrent reads it.
    "http://172.17.0.1:18501/download/2192747.torrent\n/downloads/www/2190218.torrent",
    "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd\r\nmagnet:?xt=urn:btih:00",
    "https://tracker.example/x.torrent\t/etc/x.torrent",
];

/// Drive every trait add method with each of [`NON_URL_RELEASES`] and
/// assert `check_release_url` refused it with no request reaching
/// `server`.
pub(crate) async fn assert_refuses_non_url_releases(
    client: &dyn super::DownloadClient,
    server: &wiremock::MockServer,
) {
    const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";
    let sent = || async { server.received_requests().await.map_or(0, |r| r.len()) };
    let before = sent().await;
    for url in NON_URL_RELEASES {
        let refused = |method: &str, err: Option<String>| {
            let err = err.unwrap_or_else(|| panic!("{method} accepted {url:?}"));
            assert!(
                err.starts_with("add rejected url="),
                "{method} {url:?}: {err}"
            );
        };
        refused("add_torrent", client.add_torrent(url, HASH).await.err());
        refused(
            "add_torrent_paused",
            client.add_torrent_paused(url, HASH).await.err(),
        );
        refused(
            "add_torrent_returning_id",
            client.add_torrent_returning_id(url, HASH).await.err(),
        );
        let mut pick = |_: &[String]| -> Option<Vec<usize>> { None };
        refused(
            "add_torrent_with_file_filter",
            client
                .add_torrent_with_file_filter(url, HASH, &mut pick)
                .await
                .err(),
        );
    }
    assert_eq!(
        sent().await,
        before,
        "a refused URL must not reach the client"
    );
}

/// One finished item in an rTorrent daemon that knows no other, answering
/// each getter with what rTorrent 0.16.29 reports for it.
pub(crate) struct RtorrentItem {
    pub hash: &'static str,
    pub name: String,
    /// `d.directory`: a pack's own folder, a single file's save folder.
    pub directory: String,
    /// `d.base_path`: empty for a closed item after an rTorrent restart.
    pub base_path: String,
    pub multi_file: bool,
    /// `f.path`: below the pack's own folder.
    pub files: Vec<String>,
}

/// The label of [`RtorrentItem::serve`]'s client.
const RTORRENT_LABEL: &str = "ryokan-test";

impl RtorrentItem {
    /// An open pack whose folder is in `save_folder`.
    pub(crate) fn pack(hash: &'static str, save_folder: &str, name: &str, files: &[&str]) -> Self {
        let directory = format!("{save_folder}/{name}");
        Self {
            hash,
            name: name.to_string(),
            base_path: directory.clone(),
            directory,
            multi_file: true,
            files: files.iter().map(|f| f.to_string()).collect(),
        }
    }

    /// The daemon and a client on it.
    pub(crate) async fn serve(self) -> (wiremock::MockServer, super::rtorrent::RtorrentClient) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/RPC2"))
            .respond_with(self)
            .mount(&server)
            .await;
        let client = super::rtorrent::RtorrentClient::new(&server.uri(), "", "", RTORRENT_LABEL);
        (server, client)
    }

    fn value(&self, getter: &str) -> String {
        let text = |s: &str| {
            let escaped = s
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            format!("<value><string>{escaped}</string></value>")
        };
        match getter {
            "d.hash" => text(&self.hash.to_ascii_uppercase()),
            "d.name" => text(&self.name),
            "d.directory" => text(&self.directory),
            "d.base_path" => text(&self.base_path),
            "d.custom1" => text(RTORRENT_LABEL),
            "d.message" => text(""),
            "d.is_multi_file" => format!("<value><i8>{}</i8></value>", self.multi_file as i32),
            "d.complete" | "d.size_bytes" | "d.bytes_done" => "<value><i8>1</i8></value>".into(),
            _ => "<value><i8>0</i8></value>".into(),
        }
    }
}

impl wiremock::Respond for RtorrentItem {
    fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
        let body = String::from_utf8_lossy(&request.body);
        let method = body
            .split_once("<methodName>")
            .and_then(|(_, rest)| rest.split_once("</methodName>"))
            .map_or("", |(method, _)| method);
        let array = |values: String| format!("<value><array><data>{values}</data></array></value>");
        let answer = match method {
            "d.multicall2" => {
                let columns = body
                    .split("<string>")
                    .filter_map(|part| part.split_once("=</string>"))
                    .map(|(getter, _)| self.value(getter))
                    .collect();
                array(array(columns))
            }
            "f.multicall" => array(
                self.files
                    .iter()
                    .map(|path| {
                        array(format!(
                            "<value><string>{path}</string></value>\
                             <value><i8>13</i8></value><value><i8>1</i8></value>\
                             <value><i8>1</i8></value><value><i8>1</i8></value>"
                        ))
                    })
                    .collect(),
            ),
            getter => self.value(getter),
        };
        wiremock::ResponseTemplate::new(200).set_body_string(format!(
            "<?xml version=\"1.0\"?><methodResponse><params><param>{answer}</param></params></methodResponse>"
        ))
    }
}
