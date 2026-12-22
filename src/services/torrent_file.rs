//! Reading a torrent's v1 info-hash from a magnet link or a `.torrent`
//! file, for grabs that arrive without one (an autobrr push with no
//! `{{.InfoHash}}`). Without a hash the grab can only be found in the
//! client by name, which a single-file torrent named after its file never
//! matches, so post-processing would mark it removed mid-download.
//!
//! [`fetch_release`] reads a link for a client that cannot be trusted to
//! read it itself (rTorrent).

use std::sync::LazyLock;
use std::time::Duration;

/// A real `.torrent` is well under this; a season pack with small
/// pieces reaches a few MB.
const TORRENT_BODY_CAP: usize = 10 << 20;

/// How long a link gets when only its info-hash is wanted: the client is
/// handed the link all the same.
const HASH_READ_TIMEOUT: Duration = Duration::from_secs(30);

static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Ryokan/0.1")
        .timeout(HASH_READ_TIMEOUT)
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .expect("torrent-file HTTP client")
});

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
    if bytes.first() != Some(&b'd') {
        return None;
    }
    let mut i = 1;
    while *bytes.get(i)? != b'e' {
        let (key, after_key) = bencode_string(bytes, i)?;
        let end = bencode_end(bytes, after_key, 0)?;
        if key == b"info" {
            if bytes[after_key] != b'd' {
                return None;
            }
            let mut hasher = sha1_smol::Sha1::new();
            hasher.update(&bytes[after_key..end]);
            return Some(hasher.digest().to_string());
        }
        i = end;
    }
    None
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

/// Why a release's link could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkError {
    /// No whole answer in the time given.
    TooSlow,
    /// Not reached, or an error status. Says which, but not the link,
    /// which can carry an API key.
    Failed(String),
}

/// Where a release's http(s) link leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkTarget {
    /// A redirect to a magnet link: how Prowlarr answers for a release its
    /// indexer has no `.torrent` of.
    Magnet(String),
    Body(Vec<u8>),
}

/// Follow a release's http(s) link and read what it leads to, within
/// `timeout`.
pub(crate) async fn follow_link(url: &str, timeout: Duration) -> Result<LinkTarget, LinkError> {
    let read = async {
        let resp = HTTP_CLIENT
            .get(url)
            // The timeout below ends it first, and is told apart.
            .timeout(timeout + Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| {
                // In words of its own. reqwest's are how
                // `upgrade::client_unreachable` tells that the download
                // client is down, and here it is the release's server.
                let why = if e.is_connect() {
                    "no connection to its server"
                } else if e.is_redirect() {
                    "it redirects too often"
                } else {
                    "its server broke off"
                };
                // The cause (a refused connection, a certificate, DNS).
                tracing::debug!(error = ?e.without_url(), "a release's link could not be read");
                LinkError::Failed(why.to_string())
            })?;
        // reqwest follows http redirects and hands back any other.
        if resp.status().is_redirection()
            && let Some(target) = resp.headers().get(reqwest::header::LOCATION)
            // A release's name may stand in it as it is.
            && let target = String::from_utf8_lossy(target.as_bytes())
            && target
                .get(..7)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:"))
        {
            return Ok(LinkTarget::Magnet(format!("magnet:{}", &target[7..])));
        }
        if !resp.status().is_success() {
            return Err(LinkError::Failed(format!("it answered {}", resp.status())));
        }
        super::http_body::read_capped(resp, TORRENT_BODY_CAP)
            .await
            .map(LinkTarget::Body)
            .map_err(LinkError::Failed)
    };
    tokio::time::timeout(timeout, read)
        .await
        .unwrap_or(Err(LinkError::TooSlow))
}

/// How long [`fetch_release`] waits. An indexer proxy fetches from the
/// tracker on the way, some through a challenge solver.
const RELEASE_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// A release, read from its http(s) link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchedRelease {
    /// The `.torrent` itself and its info-hash.
    Torrent { info_hash: String, bytes: Vec<u8> },
    /// The magnet the link redirected to.
    Magnet(String),
}

/// [`follow_link`] for a client that is only handed the release itself. An
/// error says why there is no release to be had from the link, and never
/// holds the link: an indexer's carries its key.
pub async fn fetch_release(url: &str) -> Result<FetchedRelease, String> {
    let bytes = match follow_link(url, RELEASE_FETCH_TIMEOUT).await {
        Ok(LinkTarget::Body(bytes)) => bytes,
        Ok(LinkTarget::Magnet(uri)) => return Ok(FetchedRelease::Magnet(uri)),
        Err(LinkError::TooSlow) => {
            return Err(format!(
                "The release's download link did not answer within {} seconds.",
                RELEASE_FETCH_TIMEOUT.as_secs()
            ));
        }
        Err(LinkError::Failed(why)) => {
            return Err(format!(
                "The release's download link could not be read: {why}."
            ));
        }
    };
    // A bencode walk and a SHA-1 over up to the cap: off the runtime.
    let (hash, bytes) = tokio::task::spawn_blocking(move || (torrent_info_hash(&bytes), bytes))
        .await
        .map_err(|e| format!("The release's .torrent file could not be read: {e}"))?;
    match hash {
        Some(info_hash) => Ok(FetchedRelease::Torrent { info_hash, bytes }),
        None => Err("The release's download link did not lead to a .torrent file.".to_string()),
    }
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
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return ReleaseLink::Unread;
    }
    let body = match follow_link(url, HASH_READ_TIMEOUT).await {
        Ok(LinkTarget::Body(body)) => body,
        Ok(LinkTarget::Magnet(uri)) => {
            return magnet_info_hash(&uri).map_or(ReleaseLink::Unread, ReleaseLink::Torrent);
        }
        Err(_) => return ReleaseLink::Unread,
    };
    // A bencode walk and a SHA-1 over up to the cap: off the runtime.
    tokio::task::spawn_blocking(move || release_in(&body))
        .await
        .unwrap_or(ReleaseLink::Unread)
}

pub(crate) fn release_in(body: &[u8]) -> ReleaseLink {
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

    /// Prowlarr turns every link of a feed into one of its own, and answers
    /// one for a magnet-only release with a redirect to the magnet.
    #[tokio::test]
    async fn a_link_that_redirects_to_a_magnet_has_the_magnets_hash() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let hash = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
        let magnet = format!("magnet:?xt=urn:btih:{hash}&dn=a%20release&tr=udp%3A%2F%2Fx%3A1");
        let server = MockServer::start().await;
        for (from, to) in [("/1/download", "/moved"), ("/moved", magnet.as_str())] {
            Mock::given(method("GET"))
                .and(path(from))
                .respond_with(ResponseTemplate::new(301).insert_header("Location", to))
                .mount(&server)
                .await;
        }
        let link = format!("{}/1/download", server.uri());
        assert_eq!(
            follow_link(&link, Duration::from_secs(5)).await,
            Ok(LinkTarget::Magnet(magnet))
        );
        assert_eq!(
            read_release_link(&link).await,
            ReleaseLink::Torrent(hash.to_string())
        );
    }

    const MAGNET: &str = "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=A%20B";

    async fn answering(response: wiremock::ResponseTemplate) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn a_link_that_redirects_to_a_magnet_gives_the_magnet() {
        for status in [301, 302, 307] {
            let server = answering(
                wiremock::ResponseTemplate::new(status).insert_header("Location", MAGNET),
            )
            .await;
            assert_eq!(
                fetch_release(&format!("{}/dl?apikey=secret", server.uri())).await,
                Ok(FetchedRelease::Magnet(MAGNET.to_string())),
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn a_link_gives_the_torrent_it_leads_to() {
        let torrent = b"d4:infod6:lengthi5e4:name5:a.mkvee".to_vec();
        let file = answering(wiremock::ResponseTemplate::new(200).set_body_bytes(torrent.clone()));
        let file = file.await;
        let hop = answering(
            wiremock::ResponseTemplate::new(302)
                .insert_header("Location", format!("{}/a.torrent", file.uri())),
        )
        .await;
        assert_eq!(
            fetch_release(&hop.uri()).await,
            Ok(FetchedRelease::Torrent {
                info_hash: torrent_info_hash(&torrent).unwrap(),
                bytes: torrent,
            })
        );
    }

    #[tokio::test]
    async fn a_link_without_a_release_is_an_error_that_hides_the_link() {
        let gone = answering(wiremock::ResponseTemplate::new(404)).await;
        let page = answering(
            wiremock::ResponseTemplate::new(200).set_body_string("<!doctype html><html></html>"),
        )
        .await;
        for base in [gone.uri(), page.uri(), "http://127.0.0.1:9".to_string()] {
            let err = fetch_release(&format!("{base}/dl?apikey=secret"))
                .await
                .unwrap_err();
            assert!(!err.contains("secret"), "{err}");
        }
    }
}
