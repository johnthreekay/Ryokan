//! Fetching what a release's link holds, and reading a torrent's v1
//! info-hash from a magnet link or a `.torrent` file, for grabs that
//! arrive without one (an autobrr push with no `{{ .TorrentHash }}`). Without a
//! hash the grab can only be found in the client by name, which a
//! single-file torrent named after its file never matches, so
//! post-processing would mark it removed mid-download.
//!
//! And the file list of a `.torrent`, for a pack whose title doesn't say
//! which episodes it holds (`rss::pack_files`).

use std::sync::LazyLock;
use std::time::Duration;

/// A real `.torrent` is well under this; a season pack with small
/// pieces reaches a few MB.
const TORRENT_BODY_CAP: usize = 10 << 20;

/// How long a link gets when only its info-hash is wanted: the client is
/// handed the link all the same.
const HASH_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a grab waits for its release's link to answer, whichever
/// client it goes to. An indexer behind FlareSolverr needs 10 to 60 s, and
/// a person can be waiting on the page.
pub(crate) const LINK_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_REDIRECTS: usize = 5;

/// Follows no redirect by itself, `follow` does. A release's link can lead
/// to a magnet, and reqwest names the link it came from, with an indexer's
/// API key in it, to the next server (`Referer`).
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Ryokan/0.1")
        .timeout(HASH_READ_TIMEOUT)
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("torrent-file HTTP client")
});

pub(crate) fn is_magnet(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:"))
}

/// The info-hash a magnet link names (`xt=urn:btih:`, 40 hex or 32
/// base32 characters), as lowercase hex.
pub fn magnet_info_hash(uri: &str) -> Option<String> {
    let query = uri.strip_prefix("magnet:?")?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if !key.eq_ignore_ascii_case("xt") {
            return None;
        }
        let hash = value
            .get(..9)
            .filter(|p| p.eq_ignore_ascii_case("urn:btih:"))
            .map(|_| &value[9..])?;
        match hash.len() {
            40 => super::download_client::normalize_info_hash(hash),
            32 => base32_to_hex(hash),
            _ => None,
        }
    })
}

fn base32_to_hex(s: &str) -> Option<String> {
    let mut bits: u64 = 0;
    let mut count = 0;
    let mut out = Vec::with_capacity(20);
    for c in s.bytes() {
        let v = match c.to_ascii_uppercase() {
            c @ b'A'..=b'Z' => c - b'A',
            c @ b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        bits = (bits << 5) | u64::from(v);
        count += 5;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    (out.len() == 20).then(|| hex::encode(out))
}

/// The v1 info-hash of a `.torrent`: the SHA-1 of the top-level `info`
/// value's bencoded bytes. `None` for anything that isn't a dictionary
/// with an `info` dictionary (an NZB, an HTML error page).
pub fn torrent_info_hash(bytes: &[u8]) -> Option<String> {
    let mut hasher = sha1_smol::Sha1::new();
    hasher.update(info_dict(bytes)?);
    Some(hasher.digest().to_string())
}

/// The top-level `info` dictionary's bencoded bytes.
fn info_dict(bytes: &[u8]) -> Option<&[u8]> {
    dict_value(bytes, b"info").filter(|v| v.first() == Some(&b'd'))
}

/// Whether a `.torrent` has a v2 hash (v2 only, or a hybrid). A client
/// may list such a torrent under that one, not under the v1 hash.
fn has_v2_hash(bytes: &[u8]) -> bool {
    dict_value(bytes, b"info").is_some_and(|info| dict_value(info, b"meta version").is_some())
}

/// The bencoded value under `key` in the dictionary `bytes` opens with.
fn dict_value<'a>(bytes: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    if bytes.first() != Some(&b'd') {
        return None;
    }
    let mut i = 1;
    while *bytes.get(i)? != b'e' {
        let (name, value) = bencode_string(bytes, i)?;
        let end = bencode_end(bytes, value, 0)?;
        if name == key {
            return bytes.get(value..end);
        }
        i = end;
    }
    None
}

/// The files a `.torrent` lists, in its order, each with its folders as a
/// client shows them (`Show S01/Show - S01E01.mkv`). `None` for anything
/// without a v1 `info` dictionary.
pub fn torrent_file_names(bytes: &[u8]) -> Option<Vec<String>> {
    let info = dict_entries(info_dict(bytes)?)?;
    let value = |key: &[u8]| info.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    let name = bencode_text(value(b"name")?)?;
    let Some(files) = value(b"files") else {
        return Some(vec![name]);
    };
    list_items(files)?
        .into_iter()
        .map(|file| {
            let entries = dict_entries(file)?;
            let (_, path) = entries.iter().find(|(key, _)| *key == b"path")?;
            let mut parts = vec![name.clone()];
            for part in list_items(path)? {
                parts.push(bencode_text(part)?);
            }
            Some(parts.join("/"))
        })
        .collect()
}

/// A bencoded dictionary's keys with their values' bencoded bytes.
fn dict_entries(dict: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    if dict.first() != Some(&b'd') {
        return None;
    }
    let mut entries = Vec::new();
    let mut i = 1;
    while *dict.get(i)? != b'e' {
        let (key, start) = bencode_string(dict, i)?;
        i = bencode_end(dict, start, 0)?;
        entries.push((key, &dict[start..i]));
    }
    Some(entries)
}

/// A bencoded list's values, each as its bencoded bytes.
fn list_items(list: &[u8]) -> Option<Vec<&[u8]>> {
    if list.first() != Some(&b'l') {
        return None;
    }
    let mut items = Vec::new();
    let mut i = 1;
    while *list.get(i)? != b'e' {
        let end = bencode_end(list, i, 0)?;
        items.push(&list[i..end]);
        i = end;
    }
    Some(items)
}

fn bencode_text(value: &[u8]) -> Option<String> {
    let (text, _) = bencode_string(value, 0)?;
    Some(String::from_utf8_lossy(text).into_owned())
}

/// A byte string at `start`: its contents and the index past it.
fn bencode_string(bytes: &[u8], start: usize) -> Option<(&[u8], usize)> {
    let colon = start + bytes.get(start..)?.iter().position(|&b| b == b':')?;
    let len: usize = std::str::from_utf8(&bytes[start..colon])
        .ok()?
        .parse()
        .ok()?;
    let end = colon.checked_add(1)?.checked_add(len)?;
    Some((bytes.get(colon + 1..end)?, end))
}

/// The index just past the bencoded value at `start`. Depth-limited so
/// a hostile file can't exhaust the stack.
fn bencode_end(bytes: &[u8], start: usize, depth: u32) -> Option<usize> {
    if depth > 64 {
        return None;
    }
    match *bytes.get(start)? {
        b'd' | b'l' => {
            let mut i = start + 1;
            while *bytes.get(i)? != b'e' {
                i = bencode_end(bytes, i, depth + 1)?;
            }
            Some(i + 1)
        }
        b'i' => Some(start + bytes.get(start..)?.iter().position(|&b| b == b'e')? + 1),
        b'0'..=b'9' => bencode_string(bytes, start).map(|(_, end)| end),
        _ => None,
    }
}

/// Fetch a `.torrent` and read its info-hash. `None` on any failure.
pub async fn fetch_torrent_info_hash(url: &str) -> Option<String> {
    match read_release_link(url).await {
        ReleaseLink::Torrent(hash) => Some(hash),
        ReleaseLink::Nzb | ReleaseLink::NoRelease | ReleaseLink::Unread => None,
    }
}

/// Why a release's link gave nothing to go by, for a person. Never holds
/// the link: an indexer's carries its API key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkError {
    /// No whole answer in the time given.
    TooSlow,
    /// An error status no other program would get past (404, 429, a
    /// server error).
    Refused(reqwest::StatusCode),
    /// Not reached, not let in, or nothing Ryokan can read. A download
    /// client may still get the release: it can hold the site's cookie or
    /// reach a host Ryokan can't.
    Failed(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooSlow => f.write_str("it took too long to answer"),
            Self::Refused(status) => write!(f, "it answered {status}"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

fn failed<T>(why: impl Into<String>) -> Result<T, LinkError> {
    Err(LinkError::Failed(why.into()))
}

/// Where a release's http(s) link leads.
enum LinkTarget {
    /// How Prowlarr and Jackett answer for a release its indexer has no
    /// `.torrent` of.
    Magnet(String),
    Body(Vec<u8>),
}

async fn follow(url: &str, timeout: Duration) -> Result<LinkTarget, LinkError> {
    let Ok(mut url) = reqwest::Url::parse(url.trim()) else {
        return failed("it is not a valid address");
    };
    for _ in 0..=MAX_REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            return failed("it is not an http link");
        }
        let resp = HTTP_CLIENT
            .get(url.clone())
            // The caller's limit ends it first, and is told apart.
            .timeout(timeout + Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| {
                // In words of its own. reqwest's are how
                // `upgrade::client_unreachable` tells that the download
                // client is down, and here it is the release's server.
                let why = if e.is_connect() {
                    "no connection to its server"
                } else {
                    "its server broke off"
                };
                // The cause (a refused connection, a certificate, DNS).
                tracing::debug!(error = ?e.without_url(), "a release's link could not be read");
                LinkError::Failed(why.to_string())
            })?;
        let status = resp.status();
        if status.is_redirection()
            && let Some(target) = resp.headers().get(reqwest::header::LOCATION)
        {
            // Lossy: a magnet's name can hold raw UTF-8.
            let target = String::from_utf8_lossy(target.as_bytes());
            let target = target.trim();
            if is_magnet(target) {
                // In small letters, as the clients look for it.
                return Ok(LinkTarget::Magnet(format!("magnet:{}", &target[7..])));
            }
            let Ok(next) = url.join(target) else {
                return failed("it redirects to an address that is not valid");
            };
            url = next;
            continue;
        }
        if status.is_success() {
            return super::http_body::read_capped(resp, TORRENT_BODY_CAP)
                .await
                .map(LinkTarget::Body)
                .map_err(LinkError::Failed);
        }
        // 401 and 403: not signed in, as far as Ryokan is concerned.
        return if matches!(status.as_u16(), 401 | 403) || status.is_redirection() {
            failed(format!("it answered {status}"))
        } else {
            Err(LinkError::Refused(status))
        };
    }
    failed("it redirects too often")
}

/// A `.torrent` as its link served it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TorrentFile {
    pub bytes: Vec<u8>,
    /// The v1 info-hash, lowercase hex.
    pub hash: String,
    /// It has a v2 hash too, so `hash` may not be the client's id for it.
    pub v2: bool,
}

/// [`ReleaseLink`] with the release itself, for a client that is handed
/// the release instead of its link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchedRelease {
    Torrent(TorrentFile),
    /// The link redirects to this magnet.
    Magnet(String),
    Nzb,
    NoRelease,
}

/// Fetch what a release's http(s) link holds. `timeout` is for all of it,
/// redirects and body included.
pub(crate) async fn fetch_release(
    url: &str,
    timeout: Duration,
) -> Result<FetchedRelease, LinkError> {
    let body = match tokio::time::timeout(timeout, follow(url, timeout)).await {
        Ok(Ok(LinkTarget::Body(body))) => body,
        Ok(Ok(LinkTarget::Magnet(uri))) => return Ok(FetchedRelease::Magnet(uri)),
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(LinkError::TooSlow),
    };
    // A bencode walk and a SHA-1 over up to the cap: off the runtime.
    tokio::task::spawn_blocking(move || match release_in(&body) {
        ReleaseLink::Torrent(hash) => Ok(FetchedRelease::Torrent(TorrentFile {
            hash,
            v2: has_v2_hash(&body),
            bytes: body,
        })),
        ReleaseLink::Nzb => Ok(FetchedRelease::Nzb),
        ReleaseLink::NoRelease => Ok(FetchedRelease::NoRelease),
        ReleaseLink::Unread => failed("its answer is not a torrent Ryokan can read"),
    })
    .await
    .unwrap_or_else(|_| failed("its answer could not be read"))
}

/// What a release's http(s) link answered with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseLink {
    /// A `.torrent`, or a magnet it redirects to, with its info-hash.
    Torrent(String),
    Nzb,
    /// The whole body was read and it is neither: a details page, a
    /// login page, an error page served with a 200.
    NoRelease,
    /// Nothing to go by: no answer, an error status, no body, or bytes
    /// that may yet be a release (a torrent that does not parse, an
    /// archive). The client may still get the release from the link.
    Unread,
}

/// Read a release's link and say what it holds.
pub async fn read_release_link(url: &str) -> ReleaseLink {
    match fetch_release(url, HASH_READ_TIMEOUT).await {
        Ok(FetchedRelease::Torrent(file)) => ReleaseLink::Torrent(file.hash),
        Ok(FetchedRelease::Magnet(uri)) => {
            magnet_info_hash(&uri).map_or(ReleaseLink::Unread, ReleaseLink::Torrent)
        }
        Ok(FetchedRelease::Nzb) => ReleaseLink::Nzb,
        Ok(FetchedRelease::NoRelease) => ReleaseLink::NoRelease,
        Err(_) => ReleaseLink::Unread,
    }
}

/// The files the `.torrent` behind a release's link lists. `None` when
/// the link can't be read or is something else.
pub async fn fetch_torrent_file_names(url: &str) -> Option<Vec<String>> {
    let Ok(FetchedRelease::Torrent(file)) = fetch_release(url, HASH_READ_TIMEOUT).await else {
        return None;
    };
    // A bencode walk over up to the cap: off the runtime.
    tokio::task::spawn_blocking(move || torrent_file_names(&file.bytes))
        .await
        .ok()?
}

fn release_in(body: &[u8]) -> ReleaseLink {
    if let Some(hash) = torrent_info_hash(body) {
        return ReleaseLink::Torrent(hash);
    }
    // A bencoded dictionary, gzip and zip: a release's own shapes, so
    // not being able to read one says nothing.
    let maybe_release = matches!(body, [b'd', b'0'..=b'9', ..])
        || body.starts_with(&[0x1f, 0x8b])
        || body.starts_with(b"PK");
    if body.is_empty() || maybe_release {
        return ReleaseLink::Unread;
    }
    // An NZB opens with an XML declaration, a doctype and comments.
    let head = String::from_utf8_lossy(&body[..body.len().min(4096)]).to_ascii_lowercase();
    if head.contains("<nzb") {
        ReleaseLink::Nzb
    } else {
        ReleaseLink::NoRelease
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnet_hashes_read_in_hex_and_base32() {
        let hex = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
        assert_eq!(
            magnet_info_hash(&format!(
                "magnet:?dn=x&xt=urn:btih:{}&tr=y",
                hex.to_uppercase()
            )),
            Some(hex.to_string())
        );
        // The same hash in base32.
        assert_eq!(
            magnet_info_hash("magnet:?xt=urn:btih:YEX6DQDLXISUVHOJ6UM3GNNKPQJWPKEK"),
            Some(hex.to_string())
        );
        assert_eq!(magnet_info_hash("magnet:?xt=urn:btih:abc"), None);
        assert_eq!(magnet_info_hash("https://x/y.torrent"), None);
    }

    #[test]
    fn the_info_hash_is_the_top_level_info_dict_only() {
        let info = b"d6:lengthi5e4:name5:a.mkv12:piece lengthi16384e6:pieces0:e";
        // An `info` key inside another value (here, the announce URL's
        // text and a nested dict) must not be taken for the real one.
        let mut file = b"d8:announce15:http://x/4:info6:nested".to_vec();
        file.extend_from_slice(b"d4:info");
        file.extend_from_slice(b"d1:ai1eee");
        file.extend_from_slice(b"4:info");
        file.extend_from_slice(info);
        file.push(b'e');
        let mut hasher = sha1_smol::Sha1::new();
        hasher.update(info);
        assert_eq!(torrent_info_hash(&file), Some(hasher.digest().to_string()));

        assert_eq!(torrent_info_hash(b"<?xml version=\"1.0\"?><nzb/>"), None);
        assert_eq!(
            torrent_info_hash(b"d4:infoi1ee"),
            None,
            "info must be a dict"
        );
        assert_eq!(torrent_info_hash(b"d4:info"), None, "truncated");
        let deep = format!("d4:info{}{}e", "l".repeat(100), "e".repeat(100));
        assert_eq!(
            torrent_info_hash(deep.as_bytes()),
            None,
            "nesting is bounded"
        );
        assert_eq!(torrent_info_hash(b"d99999999999999999999:x"), None);
    }

    #[test]
    fn a_v2_hash_is_told_by_the_info_dicts_own_version() {
        let v1 = b"d4:infod6:lengthi5e4:name5:a.mkvee";
        assert!(!has_v2_hash(v1));
        let hybrid = b"d4:infod6:lengthi5e12:meta versioni2e4:name5:a.mkvee";
        assert!(has_v2_hash(hybrid));
        // The words in a file's name are not the key.
        let named = b"d4:infod6:lengthi5e4:name12:meta versionee";
        assert!(!has_v2_hash(named));
    }

    const WAIT: Duration = Duration::from_secs(5);

    /// A server answering `GET /dl` with `status` and `location`.
    async fn redirecting(status: u16, location: &str) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/dl"))
            .respond_with(
                wiremock::ResponseTemplate::new(status).insert_header("Location", location),
            )
            .mount(&server)
            .await;
        server
    }

    /// Prowlarr and Jackett answer a magnet-only release's link this way.
    #[tokio::test]
    async fn a_link_that_redirects_to_a_magnet_gives_the_magnets_hash() {
        let magnet = "magnet:?xt=urn:btih:4e3fb14ed7db863dfed06b609c1b0f18a8b3a91c\
                      &dn=%5BSubsPlease%5D%20Sousou%20no%20Frieren%20-%2006%20(1080p)%20%5BABCD1206%5D.mkv";
        let hash = "4e3fb14ed7db863dfed06b609c1b0f18a8b3a91c";
        for status in [301, 302, 307] {
            let server = redirecting(status, magnet).await;
            let link = format!("{}/dl", server.uri());
            assert_eq!(
                read_release_link(&link).await,
                ReleaseLink::Torrent(hash.to_string()),
                "{status}"
            );
            assert_eq!(fetch_torrent_info_hash(&link).await.as_deref(), Some(hash));
            assert_eq!(
                fetch_release(&link, WAIT).await,
                Ok(FetchedRelease::Magnet(magnet.to_string()))
            );
        }
    }

    #[tokio::test]
    async fn http_redirects_are_followed_and_a_loop_ends() {
        use wiremock::matchers::{method, path};
        let torrent = b"d4:infod6:lengthi5e4:name5:a.mkvee".to_vec();
        let server = redirecting(302, "files/a.torrent").await;
        wiremock::Mock::given(method("GET"))
            .and(path("/files/a.torrent"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(torrent.clone()))
            .mount(&server)
            .await;
        assert_eq!(
            fetch_release(&format!("{}/dl?apikey=secret", server.uri()), WAIT).await,
            Ok(FetchedRelease::Torrent(TorrentFile {
                hash: torrent_info_hash(&torrent).unwrap(),
                bytes: torrent,
                v2: false,
            }))
        );
        let asked = server.received_requests().await.unwrap();
        assert_eq!(asked.len(), 2);
        assert!(
            asked[1].headers.get("referer").is_none(),
            "the link holds the indexer's API key"
        );

        let looping = redirecting(302, "/dl").await;
        assert_eq!(
            read_release_link(&format!("{}/dl", looping.uri())).await,
            ReleaseLink::Unread
        );
        assert_eq!(
            looping.received_requests().await.unwrap().len(),
            MAX_REDIRECTS + 1
        );
    }

    #[tokio::test]
    async fn a_links_error_says_why_and_hides_the_link() {
        use wiremock::matchers::method;
        let mut links = vec![("http://127.0.0.1:9".to_string(), "no connection")];
        let mut servers = Vec::new();
        for (status, why) in [(404, "404"), (503, "503"), (403, "403"), (304, "304")] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(method("GET"))
                .respond_with(wiremock::ResponseTemplate::new(status))
                .mount(&server)
                .await;
            links.push((server.uri(), why));
            servers.push(server);
        }
        for (base, why) in links {
            let err = fetch_release(&format!("{base}/dl?apikey=secret"), WAIT)
                .await
                .unwrap_err();
            let refused = matches!(why, "404" | "503");
            assert_eq!(matches!(err, LinkError::Refused(_)), refused, "{err}");
            let err = err.to_string();
            assert!(err.contains(why) && !err.contains("secret"), "{err}");
            assert!(!crate::services::upgrade::client_unreachable(&err), "{err}");
        }
    }

    #[test]
    fn a_torrents_files_are_read_with_their_folders() {
        let pack = b"d8:announce9:http://x/4:infod5:filesl\
            d6:lengthi5e4:pathl15:Show S01E01.mkvee\
            d6:lengthi5e4:pathl6:Extras4:NCOPeee\
            4:name8:Show S0112:piece lengthi16384eee";
        assert_eq!(
            torrent_file_names(pack).unwrap(),
            ["Show S01/Show S01E01.mkv", "Show S01/Extras/NCOP"]
        );
        assert_eq!(
            torrent_file_names(b"d4:infod6:lengthi5e4:name5:a.mkvee").unwrap(),
            ["a.mkv"]
        );
        for unreadable in [
            &b"<!doctype html>"[..],
            b"d4:infod4:name5:a.mkv",
            // A path that is no list.
            b"d4:infod5:filesld4:path3:abcee4:name1:aee",
        ] {
            assert_eq!(torrent_file_names(unreadable), None);
        }
    }

    #[test]
    fn a_links_body_is_a_release_only_when_it_reads_as_one() {
        assert!(matches!(
            release_in(b"d4:infod6:lengthi5e4:name5:a.mkvee"),
            ReleaseLink::Torrent(_)
        ));
        assert_eq!(
            release_in(
                b"<?xml version=\"1.0\"?>\n<!-- made by x -->\n<NZB xmlns=\"http://www.newzbin.com\">"
            ),
            ReleaseLink::Nzb
        );
        for page in [
            &b"<!doctype html><html></html>"[..],
            b"{\"error\":\"log in\"}",
            b"Not Found",
        ] {
            assert_eq!(release_in(page), ReleaseLink::NoRelease);
        }
        // Cut short, packed or empty: no telling.
        for unclear in [
            &b"d8:announce15:http://x/4:info"[..],
            &[0x1f, 0x8b, 8, 0],
            b"PK\x03\x04",
            b"",
        ] {
            assert_eq!(release_in(unclear), ReleaseLink::Unread);
        }
    }
}
