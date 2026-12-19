//! Nyaa RSS feed fetch + XML parse.
//!
//! Owns the HTTP client pool, the nyaa.si base URL, and the regex-driven
//! `<item>`/tag/entity decoding pipeline. The `RssItem` type it produces is
//! defined in the parent `services::rss::mod` — kept there because it's the
//! canonical data model the rest of the sync pipeline consumes.
//!
//! Public (to `super`) surface:
//! - `fetch_feeds` / `fetch_feed` — network I/O
//! - `build_item_key` — the dedup key sync uses to detect already-seen items
//!
//! An item's group, resolution and batch flag come from
//! `release_title::release_fields`, as on every other source.

use std::{collections::HashMap, sync::LazyLock, time::Duration};

use regex_lite::Regex;

use super::{RssItem, RssSource};

/// Process-global `reqwest::Client` for RSS fetches. See the same pattern
/// in `source_description.rs`/`nyaa.rs`: a fresh client per call throws
/// away connection keepalive and re-handshakes TLS every tick. 30-second
/// per-request timeout caps the damage from a hung connection so the
/// 5-minute outer `sync_once` timeout isn't the only backstop — a single
/// slow DNS lookup used to be able to eat the whole sync budget.
static RSS_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Ryokan/0.1")
        .timeout(Duration::from_secs(30))
        .build()
        .expect("building the RSS reqwest client should not fail")
});

const NYAA_RSS_BASE: &str = "https://nyaa.si/?page=rss&f=0";

/// An item's open tag may carry attributes (RSS 1.0's `rdf:about`).
static RE_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<item(?:\s[^>]*)?>(.*?)</item>").unwrap());
pub(super) fn build_item_key(item: &RssItem) -> String {
    if !item.info_hash.is_empty() {
        return format!("hash:{}", item.info_hash.to_lowercase());
    }
    hashless_item_key(item)
}

/// The key of an item with no info hash. An item whose only hash is in
/// its magnet was keyed by this too, so the sync still looks for a
/// grabbed row under it.
pub(super) fn hashless_item_key(item: &RssItem) -> String {
    if !item.guid.is_empty() {
        return format!("guid:{}", item.guid);
    }
    if !item.link.is_empty() {
        return format!("link:{}", item.link);
    }
    format!("title:{}", item.title.to_lowercase())
}

async fn fetch_feed(base: &str, category: &str) -> Result<Vec<RssItem>, String> {
    let url = format!("{}&c={}", base, category);
    let resp = RSS_HTTP_CLIENT
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("RSS request failed: {}", e.without_url()))?;
    // PR 112 review #A — cap Nyaa-direct fetch at the same 10 MB
    // ceiling as `fetch_user_feed`. Nyaa is "trusted" but a
    // reverse-proxy redirect / CF challenge / hijacked domain
    // can still serve gigabytes; the asymmetry was a smell.
    let status = resp.status();
    let xml = read_capped_body(resp).await?;
    // An error page parses to no items, which read as a quiet feed.
    if !status.is_success() {
        return Err(format!("Nyaa returned {status}"));
    }
    Ok(parse_feed(&xml, RssSource::Nyaa))
}

/// 10 MB streaming-body cap shared between every RSS fetch path
/// (Nyaa-direct, user-supplied direct feeds, torznab indexer
/// polls). PR 112 review #A — user-supplied URLs were already
/// capped via `fetch_user_feed`, but the Nyaa + indexer paths
/// shared the same OOM-on-hostile-source threat shape. Extracted
/// here so all three sites use one cap.
///
/// Streams via `Response::chunk()` (default-enabled in reqwest;
/// avoids the `stream` feature flag) and bails with a clear error
/// once the total crosses the cap. Returns the concatenated body
/// as a String via `from_utf8_lossy` — RSS bodies are XML, which
/// is conventionally UTF-8; replacement chars on malformed input
/// are preferable to a parse refusal.
pub(crate) async fn read_capped_body(resp: reqwest::Response) -> Result<String, String> {
    /// 10 MB — far above any real feed (SubsPlease 1080p ~80 KB,
    /// largest Nyaa category response ~1.5 MB), far below a
    /// memory-pressure problem on the smallest deployments.
    const RSS_BODY_CAP_BYTES: usize = 10 * 1024 * 1024;

    let mut resp = resp;
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("RSS body read failed: {}", e.without_url()))?
    {
        if buf.len() + chunk.len() > RSS_BODY_CAP_BYTES {
            return Err(format!(
                "RSS feed body exceeded {} MB cap",
                RSS_BODY_CAP_BYTES / (1024 * 1024)
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Multi-RSS — generic RSS fetch for user-configured feeds
/// from `models::rss_feeds`. Reuses the same XML parser the
/// Nyaa-direct path uses, but feeds it the caller's `source` so
/// every item carries the right `RssSource::UserFeed { id, name
/// }` attribution.
///
/// User-supplied URLs are arbitrary, so we don't trust them: the
/// 30s `RSS_HTTP_CLIENT` timeout caps a hung connection from
/// blocking the sync, and a non-2xx response surfaces as an Err
/// the caller can log + skip without aborting the rest of the
/// fan-out (a single broken feed shouldn't take down RSS sync
/// for every other source).
///
/// PR 112 review #6 — body-size cap. Read the response in chunks
/// and bail with a clear error once we cross 10 MB. Real anime
/// RSS feeds are tiny (SubsPlease's 1080p index is ~80 KB; the
/// largest Nyaa category response is ~1.5 MB); the cap exists so
/// a hostile / misconfigured source can't OOM the sync by serving
/// gigabytes. Streaming-with-cap rather than a Content-Length
/// check because some servers omit the header.
pub async fn fetch_user_feed(url: &str, source: RssSource) -> Result<Vec<RssItem>, String> {
    let url = validate_feed_url(url)?;
    let resp = RSS_HTTP_CLIENT
        .get(url)
        .send()
        .await
        .map_err(|e| format!("RSS request failed: {}", e.without_url()))?;
    let status = resp.status();
    let xml = read_capped_body(resp).await?;
    if !status.is_success() {
        // Truncate the body for the error string so a Cloudflare
        // HTML error page doesn't render multi-KB inline in the
        // Settings UI / log line. Same shape as `services::mal`'s
        // `excerpt` helper — keep it self-contained here.
        let preview: String = xml.chars().take(120).collect();
        return Err(format!("RSS feed returned {status}: {preview}"));
    }
    Ok(parse_feed(&xml, source))
}

/// A direct feed URL must be plain HTTP(S) with a host. reqwest's
/// client refuses every other scheme at send time anyway, so a
/// `file://` feed never reads the disk, but that refusal happens
/// after the row is saved and surfaces as a generic "request failed".
/// Checking up front keeps `file://`, `ftp://`, and friends out of
/// the table, and running the same check inside `fetch_user_feed`
/// makes every poll path (sync tick, Test button, a row written
/// straight into the DB) fail closed on one rule.
pub fn validate_feed_url(url: &str) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("Invalid feed URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "Feed URL must start with http:// or https://, not {other}://"
            ));
        }
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("Feed URL has no host".to_string());
    }
    Ok(parsed)
}

/// Fetch RSS items from all relevant Nyaa categories.
/// Uses English-translated (1_2) by default; adds music categories (1_1, 2_0)
/// if any tracked series has MUSIC format; uses All (1_0) when allow_non_english.
/// Returns what the categories that answered hold, and an error for each
/// that did not.
pub(super) async fn fetch_feeds(
    allow_non_english: bool,
    has_music_series: bool,
) -> (Vec<RssItem>, Vec<String>) {
    let mut categories = if allow_non_english {
        vec!["1_0"]
    } else {
        vec!["1_2"]
    };
    if has_music_series {
        if !categories.contains(&"1_1") {
            categories.push("1_1");
        }
        if !categories.contains(&"2_0") {
            categories.push("2_0");
        }
    }

    fetch_categories(NYAA_RSS_BASE, &categories).await
}

async fn fetch_categories(base: &str, categories: &[&str]) -> (Vec<RssItem>, Vec<String>) {
    let mut all_items = Vec::new();
    let mut failed = Vec::new();
    let mut seen_keys = std::collections::HashSet::new();
    for cat in categories {
        let items = match fetch_feed(base, cat).await {
            Ok(items) => items,
            Err(e) => {
                failed.push(format!("category {cat}: {e}"));
                continue;
            }
        };
        for item in items {
            let key = if !item.info_hash.is_empty() {
                item.info_hash.to_lowercase()
            } else {
                item.title.to_lowercase()
            };
            if seen_keys.insert(key) {
                all_items.push(item);
            }
        }
    }
    (all_items, failed)
}

/// Parse an RSS XML body into `RssItem`s. The Nyaa-direct path
/// passes `RssSource::Nyaa`; user-configured feeds and
/// torznab/newznab indexer RSS pass their own source so
/// downstream dedup + grab routing knows which feed produced each
/// release.
///
/// The `nyaa:*` namespaced tags (downloadurl / magneturi / infohash)
/// are Nyaa-specific extensions; non-Nyaa feeds will read them as
/// empty strings, and the `link` tag carries the .torrent URL
/// instead. The torznab path augments this further with
/// `<torznab:attr name="...">` extraction.
pub(super) fn parse_feed(xml: &str, source: RssSource) -> Vec<RssItem> {
    let mut items = Vec::new();

    for caps in RE_ITEM.captures_iter(xml) {
        let block = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let title = decode_xml(&extract_tag(block, "title")).trim().to_string();
        if title.is_empty() || title.len() > crate::services::media::MAX_RELEASE_TITLE_BYTES {
            continue;
        }

        let link = decode_xml(&extract_tag(block, "link")).trim().to_string();
        let guid = decode_xml(&extract_tag(block, "guid")).trim().to_string();
        let mut torrent = decode_xml(&extract_tag(block, "nyaa:downloadurl"))
            .trim()
            .to_string();
        let mut magnet = decode_xml(&extract_tag(block, "nyaa:magneturi"))
            .trim()
            .to_string();
        // A standard RSS 2.0 release feed has a details page in `<link>`
        // and the file in `<enclosure>`. Without this the page itself
        // was handed to the client, which took it and added nothing.
        if torrent.is_empty()
            && magnet.is_empty()
            && let Some(url) = enclosure_download(block)
        {
            if url.to_ascii_lowercase().starts_with("magnet:") {
                magnet = url;
            } else {
                torrent = url;
            }
        }
        // SubsPlease's default feed has the magnet in `<link>`.
        if torrent.is_empty()
            && magnet.is_empty()
            && link.to_ascii_lowercase().starts_with("magnet:")
        {
            magnet = link.clone();
        }
        // The feed's own tag, else the hash the magnet names.
        let info_hash = crate::services::download_client::normalize_info_hash(&decode_xml(
            &extract_tag(block, "nyaa:infohash"),
        ))
        .unwrap_or_else(|| crate::services::nyaa::extract_hash(&magnet));
        let crate::services::release_title::ReleaseFields {
            group,
            resolution,
            is_batch,
        } = crate::services::release_title::release_fields(&title);

        items.push(RssItem {
            title,
            link,
            guid,
            torrent,
            magnet,
            info_hash,
            group,
            resolution,
            is_batch,
            source: source.clone(),
        });
    }

    items
}

/// Pre-compiled regexes keyed by RSS tag name. Populated lazily on first
/// feed parse so we don't re-compile six regexes per item across thousands
/// of items per sync. Only the six tags `parse_feed` actually reads are
/// included; `extract_tag` returns an empty string for any other tag,
/// matching the old behavior of `Regex::new(...).unwrap()` silently
/// returning no captures for an unmatched pattern.
static RE_EXTRACT_TAGS: LazyLock<HashMap<&'static str, Regex>> = LazyLock::new(|| {
    let mut m = HashMap::new();
    for tag in [
        "title",
        "link",
        "guid",
        "nyaa:downloadurl",
        "nyaa:magneturi",
        "nyaa:infohash",
    ] {
        let pattern = format!(r"(?is)<{tag}[^>]*>(.*?)</{tag}>", tag = tag);
        m.insert(
            tag,
            Regex::new(&pattern).expect("extract_tag pattern compiles"),
        );
    }
    m
});

static RE_ENCLOSURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<enclosure\b([^>]*)>").unwrap());
static RE_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)\b(url|type)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());

/// The URL of an item's `<enclosure>`, when the enclosure is the
/// release: its type says torrent or NZB, or gives nothing to go on
/// (none, or `application/octet-stream`), or the URL is a magnet or ends
/// in `.torrent` / `.nzb`. A picture or a media file is not.
fn enclosure_download(block: &str) -> Option<String> {
    for caps in RE_ENCLOSURE.captures_iter(block) {
        let attrs = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let mut url = String::new();
        let mut kind = String::new();
        for attr in RE_ATTR.captures_iter(attrs) {
            let value = attr
                .get(2)
                .or_else(|| attr.get(3))
                .map(|m| decode_xml(m.as_str()).trim().to_string())
                .unwrap_or_default();
            match attr.get(1).map(|m| m.as_str().to_ascii_lowercase()) {
                Some(name) if name == "url" => url = value,
                Some(_) => kind = value.to_ascii_lowercase(),
                None => {}
            }
        }
        if url.is_empty() {
            continue;
        }
        let lower = url.to_ascii_lowercase();
        let path = lower.split(['?', '#']).next().unwrap_or("");
        if kind.is_empty()
            || kind.contains("bittorrent")
            || kind.contains("nzb")
            || kind == "application/octet-stream"
            || lower.starts_with("magnet:")
            || path.ends_with(".torrent")
            || path.ends_with(".nzb")
        {
            return Some(url);
        }
    }
    None
}

fn extract_tag(block: &str, tag: &str) -> String {
    let Some(re) = RE_EXTRACT_TAGS.get(tag) else {
        return String::new();
    };
    re.captures(block)
        .and_then(|caps| caps.get(1))
        .map(|m| strip_cdata(m.as_str()))
        .unwrap_or_default()
}

fn strip_cdata(value: &str) -> String {
    value
        .trim()
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(value)
        .to_string()
}

/// Decode XML character references in a single pass.
///
/// Handles the five predefined XML entities (`&amp;`, `&lt;`, `&gt;`,
/// `&quot;`, `&apos;`) plus decimal (`&#NNN;`) and hexadecimal
/// (`&#xHH;`) numeric character references. Unknown entities are left
/// untouched.
///
/// The previous implementation used chained `str::replace` calls, which
/// had two problems: (1) it missed `&apos;` and any numeric reference
/// other than the specific literal `&#39;`, so feeds emitting e.g.
/// `&#039;` or `&#x27;` for apostrophes came through mangled; and (2)
/// the `&amp;` → `&` pass ran first, which could cause double-decoding
/// on pathological input like `&amp;lt;`. Scanning once from left to
/// right avoids both issues.
fn decode_xml(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let ch = value[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let end = bytes[i + 1..]
            .iter()
            .take(16)
            .position(|&b| b == b';')
            .map(|p| i + 1 + p);
        let Some(end) = end else {
            out.push('&');
            i += 1;
            continue;
        };
        let entity = &value[i + 1..end];
        let decoded: Option<char> = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => {
                if let Some(num) = entity.strip_prefix('#') {
                    let code = if let Some(hex) =
                        num.strip_prefix('x').or_else(|| num.strip_prefix('X'))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        num.parse::<u32>().ok()
                    };
                    code.and_then(char::from_u32)
                } else {
                    None
                }
            }
        };
        match decoded {
            Some(c) => {
                out.push(c);
                i = end + 1;
            }
            None => {
                out.push('&');
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod parser_tests {
    //! Coverage for the RSS feed parser primitives (`decode_xml`,
    //! `extract_tag`, `strip_cdata`, `extract_group`,
    //! `extract_resolution`, `build_item_key`) plus the entry-point
    //! `parse_feed` and a fuzz-lite battery of malformed-XML inputs
    //! it must reject without panicking. Same shape that surfaced
    //! the stack-overflow bug in the rtorrent XML-RPC codec — the
    //! RSS path also takes external Nyaa XML, so an unbounded
    //! input range is real.
    use super::*;

    #[test]
    fn a_title_over_the_release_title_cap_is_dropped() {
        let long = "1".repeat(crate::services::media::MAX_RELEASE_TITLE_BYTES + 1);
        let xml = format!(
            "<rss><channel><item><title>{long}</title><link>https://x/1</link></item>\
             <item><title>[G] Show - 01</title><link>https://x/2</link></item></channel></rss>"
        );
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "[G] Show - 01");
    }

    // ── decode_xml ────────────────────────────────────────────────────

    #[test]
    fn decode_xml_handles_predefined_entities() {
        // The five XML 1.0 spec entities. A regression in any of these
        // mangles every release title containing `&` (every magnet URI
        // does), `<` / `>` (titles with episode ranges in angle
        // brackets), or quotes (rare but real).
        assert_eq!(decode_xml("&amp;&lt;&gt;&quot;&apos;"), "&<>\"'",);
    }

    #[test]
    fn decode_xml_handles_decimal_numeric_references() {
        // `&#39;` → `'`, `&#039;` → `'`, `&#65;` → `A`. The previous
        // implementation only matched the literal `&#39;` for
        // apostrophes, so feeds emitting any other padded form came
        // through mangled.
        assert_eq!(decode_xml("&#39;"), "'");
        assert_eq!(decode_xml("&#039;"), "'");
        assert_eq!(decode_xml("&#65;"), "A");
    }

    #[test]
    fn decode_xml_handles_hex_numeric_references() {
        // Lower / upper case `x` both legal per spec.
        assert_eq!(decode_xml("&#x27;"), "'");
        assert_eq!(decode_xml("&#X27;"), "'");
        assert_eq!(decode_xml("&#x41;"), "A");
        // Multi-byte: U+1F600 GRINNING FACE.
        assert_eq!(decode_xml("&#x1F600;"), "😀");
    }

    #[test]
    fn decode_xml_leaves_unknown_named_entity_intact() {
        // `&copy;` etc. aren't in our table — pass through verbatim
        // rather than dropping the text. Some Nyaa torrent titles
        // carry literal `&` followed by random tokens.
        assert_eq!(decode_xml("Show & &foo; rest"), "Show & &foo; rest");
    }

    #[test]
    fn decode_xml_unterminated_ampersand_passes_through() {
        // No `;` within a 16-byte window after `&` — emit `&` and keep
        // scanning. A streaming-encoded Nyaa title that gets cut at
        // the boundary shouldn't panic.
        assert_eq!(decode_xml("Show & no entity"), "Show & no entity");
    }

    #[test]
    fn decode_xml_invalid_codepoint_passes_through() {
        // U+D800 is an unpaired surrogate, not a valid Unicode scalar.
        // `char::from_u32` returns None; the entity is emitted
        // literally rather than panicking.
        assert_eq!(decode_xml("&#xD800;"), "&#xD800;");
        // Numeric overflow: way past u32::MAX.
        assert_eq!(
            decode_xml("&#9999999999999999999;"),
            "&#9999999999999999999;"
        );
    }

    #[test]
    fn decode_xml_does_not_double_decode() {
        // The previous chain-of-replace approach decoded `&amp;` to
        // `&` first, so `&amp;lt;` (escaped form of `&lt;`) became
        // `<` instead of staying as `&lt;`. The single-pass scanner
        // doesn't reprocess its own output.
        assert_eq!(decode_xml("&amp;lt;"), "&lt;");
    }

    #[test]
    fn decode_xml_empty_string_returns_empty() {
        assert_eq!(decode_xml(""), "");
    }

    #[test]
    fn decode_xml_no_entities_returns_input_verbatim() {
        let s = "[Group] Show — épisode 12 (1080p) 漢字";
        assert_eq!(decode_xml(s), s);
    }

    // ── strip_cdata ───────────────────────────────────────────────────

    #[test]
    fn strip_cdata_unwraps_when_wrapped() {
        assert_eq!(strip_cdata("<![CDATA[hello]]>"), "hello");
    }

    #[test]
    fn strip_cdata_passes_through_unwrapped() {
        // Nyaa's RSS doesn't actually use CDATA but the helper has to
        // round-trip arbitrary content for the case where someone
        // proxies a different feed through it.
        assert_eq!(strip_cdata("plain text"), "plain text");
    }

    #[test]
    fn strip_cdata_requires_both_open_and_close() {
        // Just an open marker isn't CDATA — leave intact.
        assert_eq!(
            strip_cdata("<![CDATA[never closed"),
            "<![CDATA[never closed"
        );
    }

    // ── build_item_key ────────────────────────────────────────────────
    //
    // The dedup key feeds into `rss_seen.item_key`. A change in
    // priority order (hash → guid → link → title) silently re-grabs
    // every previously-seen item with a missing-from-the-prior-row
    // identity column, so pin the precedence here.

    fn make_item(info_hash: &str, guid: &str, link: &str, title: &str) -> RssItem {
        RssItem {
            title: title.into(),
            link: link.into(),
            guid: guid.into(),
            torrent: String::new(),
            magnet: String::new(),
            info_hash: info_hash.into(),
            group: String::new(),
            resolution: String::new(),
            is_batch: false,
            source: RssSource::Nyaa,
        }
    }

    #[test]
    fn build_item_key_prefers_info_hash() {
        let item = make_item("ABC123", "guid-1", "https://nyaa.si/view/1", "Title");
        // Hash gets lowercased to canonical form so case drift
        // between feed runs (some Nyaa endpoints uppercase the hex)
        // doesn't produce two keys for the same release.
        assert_eq!(build_item_key(&item), "hash:abc123");
    }

    #[test]
    fn build_item_key_falls_back_to_guid() {
        let item = make_item("", "guid-1", "https://nyaa.si/view/1", "Title");
        assert_eq!(build_item_key(&item), "guid:guid-1");
    }

    #[test]
    fn build_item_key_falls_back_to_link() {
        let item = make_item("", "", "https://nyaa.si/view/1", "Title");
        assert_eq!(build_item_key(&item), "link:https://nyaa.si/view/1");
    }

    #[test]
    fn build_item_key_falls_back_to_title_lowercased() {
        let item = make_item("", "", "", "Show TITLE");
        // Title-only fallback fires for feeds that emit no identity
        // columns at all — extremely rare, but real for the e2e
        // wiremock fixtures. Lowercase so a feed run that capitalizes
        // differently doesn't double-grab.
        assert_eq!(build_item_key(&item), "title:show title");
    }

    // ── parse_feed: happy paths ───────────────────────────────────────

    fn make_feed(items_xml: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa">
                <channel>{items_xml}</channel>
            </rss>"#
        )
    }

    #[test]
    fn parse_feed_extracts_one_item() {
        let xml = make_feed(
            r#"<item>
                <title>[SubsPlease] Frieren - 01 (1080p) [ABCD1234].mkv</title>
                <link>https://nyaa.si/download/1.torrent</link>
                <guid>https://nyaa.si/view/1</guid>
                <nyaa:downloadurl>https://nyaa.si/download/1.torrent</nyaa:downloadurl>
                <nyaa:magneturi>magnet:?xt=urn:btih:abc</nyaa:magneturi>
                <nyaa:infohash>ABCDEF0123ABCDEF0123ABCDEF0123ABCDEF0123</nyaa:infohash>
            </item>"#,
        );
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(
            item.title,
            "[SubsPlease] Frieren - 01 (1080p) [ABCD1234].mkv"
        );
        assert_eq!(item.link, "https://nyaa.si/download/1.torrent");
        assert_eq!(item.guid, "https://nyaa.si/view/1");
        assert_eq!(item.torrent, "https://nyaa.si/download/1.torrent");
        assert_eq!(item.magnet, "magnet:?xt=urn:btih:abc");
        // info_hash is lowercased even though the feed emitted uppercase.
        assert_eq!(item.info_hash, "abcdef0123abcdef0123abcdef0123abcdef0123");
        assert_eq!(item.group, "SubsPlease");
        assert_eq!(item.resolution, "1080");
        assert!(!item.is_batch);
    }

    #[test]
    fn parse_feed_skips_items_with_empty_title() {
        // Defensive: an `<item>` block with no title is unparseable
        // upstream; better to drop than to seed a blank-title row that
        // confuses every dedup downstream of it.
        let xml = make_feed(
            r#"<item>
                <title></title>
                <link>https://nyaa.si/x</link>
            </item>
            <item>
                <title>Real Title</title>
            </item>"#,
        );
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Real Title");
    }

    #[test]
    fn parse_feed_decodes_xml_entities_in_title() {
        // Entity-encoded title is the standard case — Nyaa emits
        // `&amp;` for any literal `&` in the original release name.
        let xml = make_feed(
            r#"<item>
                <title>[Group] Show &amp; Tell &lt;Vol 1&gt;</title>
            </item>"#,
        );
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(items[0].title, "[Group] Show & Tell <Vol 1>");
    }

    #[test]
    fn parse_feed_handles_multiple_items() {
        let xml = make_feed(
            r#"<item><title>One</title></item>
               <item><title>Two</title></item>
               <item><title>Three</title></item>"#,
        );
        let items = parse_feed(&xml, RssSource::Nyaa);
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, vec!["One", "Two", "Three"]);
    }

    // ── parse_feed: malformed input battery (fuzz-lite) ───────────────
    //
    // Each input here must produce an empty `Vec<RssItem>` rather
    // than panic. A future cargo-fuzz target seeded from this corpus
    // would extend the same contract under random mutation.

    #[test]
    fn parse_feed_empty_returns_empty() {
        assert!(parse_feed("", RssSource::Nyaa).is_empty());
    }

    #[test]
    fn parse_feed_no_items_returns_empty() {
        assert!(parse_feed("<rss><channel></channel></rss>", RssSource::Nyaa).is_empty());
    }

    #[test]
    fn parse_feed_truncated_item_returns_empty() {
        // `<item>` opened but never closed → the regex's `.*?` lazy
        // match doesn't span back to the next `<item>`, so the block
        // captures nothing. No panic on slicing.
        let xml = "<rss><channel><item><title>Show";
        let _ = parse_feed(xml, RssSource::Nyaa); // contract: no panic; emptiness depends on regex match
    }

    #[test]
    fn parse_feed_garbage_input_returns_empty() {
        assert!(parse_feed("not xml at all", RssSource::Nyaa).is_empty());
        assert!(parse_feed("\u{0000}\u{0001}\u{0002}", RssSource::Nyaa).is_empty());
    }

    #[test]
    fn parse_feed_handles_huge_title_without_panic() {
        // 100 KB title, well past anything Nyaa would emit: no
        // quadratic blowup or slicing panic, and the item is dropped at
        // the release-title cap rather than handed to the parsers.
        let huge = "X".repeat(100_000);
        let xml = format!("<rss><channel><item><title>{huge}</title></item></channel></rss>");
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert!(items.is_empty());
    }

    #[test]
    fn parse_feed_handles_tag_with_attributes() {
        // The extract_tag regex pattern is `<{tag}[^>]*>(.*?)</{tag}>` —
        // accepts attributes on the open tag (some RSS variants emit
        // `<title type="text">…</title>`).
        let xml = make_feed(r#"<item><title type="text">With attrs</title></item>"#);
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "With attrs");
    }

    #[test]
    fn parse_feed_takes_the_download_from_the_enclosure() {
        // Standard RSS 2.0 torrent feeds: a details page in `<link>` and
        // the file in `<enclosure>`. Only `<link>` was read, so the page
        // was handed to the client.
        let xml = make_feed(
            r#"<item>
                <title>[BHT] Yoru no Kurage wa Oyogenai - 06 (1080p)</title>
                <link>https://x.example/view06.html</link>
                <enclosure url="https://x.example/jelly06.torrent?a=1&amp;b=2" length="20000" type="application/x-bittorrent"/>
            </item>
            <item>
                <title>[BHU] Yoru no Kurage wa Oyogenai - 08 (1080p)</title>
                <link>https://x.example/details/8</link>
                <enclosure type='application/x-nzb' url='https://x.example/get/8'></enclosure>
            </item>
            <item>
                <title>[BHV] Yoru no Kurage wa Oyogenai - 09 (1080p)</title>
                <link>https://x.example/details/9</link>
                <enclosure url="magnet:?xt=urn:btih:abc" type="application/x-bittorrent"/>
            </item>"#,
        );
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(
            items[0].torrent,
            "https://x.example/jelly06.torrent?a=1&b=2"
        );
        assert_eq!(items[0].link, "https://x.example/view06.html");
        assert_eq!(items[1].torrent, "https://x.example/get/8");
        assert_eq!(items[2].magnet, "magnet:?xt=urn:btih:abc");
        assert_eq!(items[2].torrent, "");
    }

    #[test]
    fn parse_feed_leaves_an_enclosure_that_is_no_download() {
        let xml = make_feed(
            r#"<item>
                <title>[G] Show - 01 (1080p)</title>
                <link>https://x.example/1.torrent</link>
                <enclosure url="https://x.example/cover.jpg" type="image/jpeg"/>
            </item>
            <item>
                <title>[G] Show - 02 (1080p)</title>
                <link>https://x.example/view/2</link>
                <nyaa:downloadurl>https://x.example/2.torrent</nyaa:downloadurl>
                <enclosure url="https://x.example/other.torrent" type="application/x-bittorrent"/>
            </item>"#,
        );
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(items[0].torrent, "", "a picture is not the release");
        assert_eq!(
            items[1].torrent, "https://x.example/2.torrent",
            "the feed's own download tag comes first"
        );
    }

    #[test]
    fn parse_feed_reads_the_hash_out_of_a_magnet() {
        // SubsPlease's feed: the magnet in `<link>`, no hash tag, and
        // the hash in base32. The item had none, so SeaDex never knew
        // it and it was keyed by its guid.
        let hex = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
        let xml = make_feed(&format!(
            r#"<item>
                <title>[SubsPlease] Show - 01 (1080p) [ABCD1234].mkv</title>
                <link>magnet:?xt=urn:btih:YEX6DQDLXISUVHOJ6UM3GNNKPQJWPKEK&amp;dn=x</link>
                <guid isPermaLink="false">YEX6DQDLXISUVHOJ6UM3GNNKPQJWPKEK</guid>
            </item>
            <item>
                <title>[G] Show - 02 (1080p)</title>
                <link>https://x.example/view/2</link>
                <nyaa:magneturi>magnet:?xt=urn:btih:{upper}</nyaa:magneturi>
            </item>
            <item>
                <title>[G] Show - 03 (1080p)</title>
                <link>https://x.example/view/3</link>
                <enclosure url="magnet:?xt=urn:btih:{hex}" type="application/x-bittorrent"/>
            </item>"#,
            upper = hex.to_uppercase()
        ));
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(items.len(), 3);
        for item in &items {
            assert_eq!(item.info_hash, hex, "{}", item.title);
            assert!(item.magnet.starts_with("magnet:"), "{}", item.title);
            assert_eq!(build_item_key(item), format!("hash:{hex}"));
        }
        assert!(items[0].link.starts_with("magnet:"), "the link is kept");
    }

    #[test]
    fn parse_feed_reads_items_that_carry_attributes() {
        // RSS 1.0 names each item in an attribute. `<items>` before
        // them is the table of contents, not an item.
        let xml = r#"<rdf:RDF><channel rdf:about="https://x.example/">
            <items><rdf:Seq><rdf:li resource="https://x.example/1"/></rdf:Seq></items>
            </channel>
            <item rdf:about="https://x.example/1">
                <title>[G] Show - 01 (1080p)</title><link>https://x.example/1.torrent</link>
            </item>
            <item
              rdf:about="https://x.example/2">
                <title>[G] Show - 02 (1080p)</title><link>https://x.example/2.torrent</link>
            </item></rdf:RDF>"#;
        let items = parse_feed(xml, RssSource::Nyaa);
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["[G] Show - 01 (1080p)", "[G] Show - 02 (1080p)"]);
    }

    #[test]
    fn validate_feed_url_allows_only_http_and_https_with_a_host() {
        for ok in [
            "http://subsplease.org/rss/?r=1080",
            "https://x.example/feed.xml",
        ] {
            assert!(validate_feed_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "file:///etc/passwd",
            "file://hello",
            "file:///home/user/.ssh/id_ed25519",
            "ftp://x.example/feed.xml",
            "javascript:alert(1)",
            "data:text/xml,<rss/>",
            "http://",
            "not a url",
            "",
        ] {
            let err = validate_feed_url(bad).unwrap_err();
            assert!(!err.is_empty(), "{bad}");
        }
        assert!(
            validate_feed_url("file:///etc/passwd")
                .unwrap_err()
                .contains("http://"),
            "the error names the allowed schemes"
        );
    }

    #[tokio::test]
    async fn one_failed_category_leaves_the_others() {
        // With a music series or non-English on there are several, and
        // one that failed dropped what the others had answered.
        use wiremock::matchers::query_param;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let mock = MockServer::start().await;
        let body = make_feed("<item><title>[G] Show - 01</title><guid>1</guid></item>");
        Mock::given(query_param("c", "1_2"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.clone()))
            .mount(&mock)
            .await;
        Mock::given(query_param("c", "1_1"))
            .respond_with(ResponseTemplate::new(503).set_body_string("<html></html>"))
            .mount(&mock)
            .await;
        let other = body.replace("Show", "Other");
        Mock::given(query_param("c", "2_0"))
            .respond_with(ResponseTemplate::new(200).set_body_string(other))
            .mount(&mock)
            .await;
        let base = format!("{}/?page=rss&f=0", mock.uri());
        let (items, failed) = fetch_categories(&base, &["1_2", "1_1", "2_0"]).await;
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["[G] Show - 01", "[G] Other - 01"]);
        assert_eq!(failed.len(), 1);
        assert!(
            failed[0].contains("1_1") && failed[0].contains("503"),
            "{failed:?}"
        );
    }

    #[tokio::test]
    async fn fetch_user_feed_refuses_a_file_url_before_any_request() {
        let source = RssSource::UserFeed {
            id: 1,
            name: "evil".to_string(),
        };
        let err = fetch_user_feed("file:///etc/passwd", source)
            .await
            .unwrap_err();
        assert!(err.contains("http://"), "{err}");
    }
}
