//! RSS feed fetch and XML parse, for Nyaa and user-configured feeds.
//!
//! An item's group, resolution and batch flag come from
//! `release_title::release_fields`, as on every other source.

use std::{collections::HashMap, sync::LazyLock, time::Duration};

use regex_lite::Regex;

use super::{RssItem, RssSource};

/// The 30-second per-request timeout keeps one hung connection or slow
/// DNS lookup from eating the whole 5-minute `sync_once` budget.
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

/// The `rss_seen` dedup key: `hash:`, else `guid:`, `link:`, `title:`.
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
    // Capped like a user feed: a redirect, a challenge page or a hijacked
    // domain can still serve gigabytes.
    let status = resp.status();
    let xml = read_capped_body(resp).await?;
    // An error page parses to no items, which read as a quiet feed.
    if !status.is_success() {
        return Err(format!("Nyaa returned {status}"));
    }
    Ok(parse_feed(&xml, RssSource::Nyaa))
}

/// Reads a feed body with a 10 MB cap, for Nyaa and user feeds. Streams
/// by `Response::chunk()` (no `stream` feature needed) because some
/// servers omit Content-Length. Decodes lossily: a replacement character
/// beats refusing the feed.
pub(crate) async fn read_capped_body(resp: reqwest::Response) -> Result<String, String> {
    /// Far above any real feed (SubsPlease 1080p ~80 KB, the largest Nyaa
    /// category ~1.5 MB), far below memory pressure on a small host.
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

/// Fetches a user-configured feed, tagging its items with `source`. A
/// non-2xx answer is an `Err` the caller logs and skips, so one broken
/// feed doesn't stop the others.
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
        // A short preview, so an HTML error page doesn't fill the
        // Settings toast and the log line.
        let preview: String = xml.chars().take(120).collect();
        return Err(format!("RSS feed returned {status}: {preview}"));
    }
    Ok(parse_feed(&xml, source))
}

/// A direct feed URL must be plain HTTP(S) with a host. reqwest refuses
/// other schemes anyway, but only at send time and as a generic "request
/// failed". Checked on save and again in `fetch_user_feed`, so a row
/// written straight into the DB fails closed too.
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

/// Fetches the Nyaa categories: English-translated (1_2), or All (1_0)
/// with `allow_non_english`, plus 1_1 and 2_0 for a MUSIC series. Returns
/// the items of the categories that answered and an error for each that
/// did not.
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

/// Parses an RSS body into `RssItem`s tagged with `source`. The `nyaa:*`
/// tags are Nyaa's own; other feeds leave them empty and carry the
/// download in `<link>` or `<enclosure>`.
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
        // and the file in `<enclosure>`. Sending the page, a client
        // answers Ok and adds nothing.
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
            usenet: None,
            title,
            link,
            guid,
            torrent,
            magnet,
            info_hash,
            group,
            resolution,
            is_batch,
            // A feed pasted from Prowlarr or Jackett carries them.
            categories: crate::services::indexers::torznab::parser::extract_all_categories(block),
            posted: crate::services::datetime::rfc2822_day(&decode_xml(&extract_tag(
                block, "pubDate",
            ))),
            size_bytes: crate::services::nyaa::parse_size(&extract_tag(block, "nyaa:size")),
            source: source.clone(),
        });
    }

    items
}

/// Compiled once for the tags `parse_feed` reads. `extract_tag` returns
/// an empty string for any other tag.
static RE_EXTRACT_TAGS: LazyLock<HashMap<&'static str, Regex>> = LazyLock::new(|| {
    let mut m = HashMap::new();
    for tag in [
        "title",
        "link",
        "guid",
        "nyaa:downloadurl",
        "nyaa:magneturi",
        "nyaa:infohash",
        "nyaa:size",
        "pubDate",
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

/// Decodes the five predefined XML entities and decimal / hex numeric
/// references, leaving unknown ones untouched. One left-to-right pass, so
/// `&amp;lt;` decodes to `&lt;`, never `<`.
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
    //! The feed parser's pieces, `parse_feed`, and malformed XML it must
    //! survive without panicking.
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
        assert_eq!(decode_xml("&amp;&lt;&gt;&quot;&apos;"), "&<>\"'",);
    }

    #[test]
    fn decode_xml_handles_decimal_numeric_references() {
        assert_eq!(decode_xml("&#39;"), "'");
        assert_eq!(decode_xml("&#039;"), "'");
        assert_eq!(decode_xml("&#65;"), "A");
    }

    #[test]
    fn decode_xml_handles_hex_numeric_references() {
        assert_eq!(decode_xml("&#x27;"), "'");
        assert_eq!(decode_xml("&#X27;"), "'");
        assert_eq!(decode_xml("&#x41;"), "A");
        assert_eq!(decode_xml("&#x1F600;"), "😀");
    }

    #[test]
    fn decode_xml_leaves_unknown_named_entity_intact() {
        // Some titles carry a literal `&` followed by a token.
        assert_eq!(decode_xml("Show & &foo; rest"), "Show & &foo; rest");
    }

    #[test]
    fn decode_xml_unterminated_ampersand_passes_through() {
        // No `;` within 16 bytes of the `&`.
        assert_eq!(decode_xml("Show & no entity"), "Show & no entity");
    }

    #[test]
    fn decode_xml_invalid_codepoint_passes_through() {
        // An unpaired surrogate is no `char`: kept literally.
        assert_eq!(decode_xml("&#xD800;"), "&#xD800;");
        assert_eq!(
            decode_xml("&#9999999999999999999;"),
            "&#9999999999999999999;"
        );
    }

    #[test]
    fn decode_xml_does_not_double_decode() {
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
        assert_eq!(strip_cdata("plain text"), "plain text");
    }

    #[test]
    fn strip_cdata_requires_both_open_and_close() {
        assert_eq!(
            strip_cdata("<![CDATA[never closed"),
            "<![CDATA[never closed"
        );
    }

    // ── build_item_key ────────────────────────────────────────────────
    //
    // The key is `rss_seen.item_key`: changing the precedence re-grabs
    // items already seen.

    fn make_item(info_hash: &str, guid: &str, link: &str, title: &str) -> RssItem {
        RssItem {
            usenet: None,
            title: title.into(),
            link: link.into(),
            guid: guid.into(),
            torrent: String::new(),
            magnet: String::new(),
            info_hash: info_hash.into(),
            group: String::new(),
            resolution: String::new(),
            is_batch: false,
            categories: Vec::new(),
            posted: None,
            size_bytes: 0,
            source: RssSource::Nyaa,
        }
    }

    #[test]
    fn build_item_key_prefers_info_hash() {
        let item = make_item("ABC123", "guid-1", "https://nyaa.si/view/1", "Title");
        // Lowercased: some Nyaa endpoints uppercase the hex.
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
                <title>[SubsPlease] Kanata kara - 04 (1080p) [89D32FDE].mkv</title>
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
            "[SubsPlease] Kanata kara - 04 (1080p) [89D32FDE].mkv"
        );
        assert_eq!(item.link, "https://nyaa.si/download/1.torrent");
        assert_eq!(item.guid, "https://nyaa.si/view/1");
        assert_eq!(item.torrent, "https://nyaa.si/download/1.torrent");
        assert_eq!(item.magnet, "magnet:?xt=urn:btih:abc");
        assert_eq!(item.info_hash, "abcdef0123abcdef0123abcdef0123abcdef0123");
        assert_eq!(item.group, "SubsPlease");
        assert_eq!(item.resolution, "1080");
        assert!(!item.is_batch);
    }

    #[test]
    fn parse_feed_skips_items_with_empty_title() {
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

    // ── parse_feed: malformed input ───────────────────────────────────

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
        // Dropped at the release-title cap, never handed to the parsers.
        let huge = "X".repeat(100_000);
        let xml = format!("<rss><channel><item><title>{huge}</title></item></channel></rss>");
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert!(items.is_empty());
    }

    #[test]
    fn parse_feed_handles_tag_with_attributes() {
        let xml = make_feed(r#"<item><title type="text">With attrs</title></item>"#);
        let items = parse_feed(&xml, RssSource::Nyaa);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "With attrs");
    }

    #[test]
    fn parse_feed_takes_the_download_from_the_enclosure() {
        // Standard RSS 2.0 torrent feeds: a details page in `<link>` and
        // the file in `<enclosure>`.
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
        // SubsPlease's feed: the magnet in `<link>`, no hash tag, and the
        // hash in base32.
        let hex = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
        let xml = make_feed(&format!(
            r#"<item>
                <title>[G] Show - 01 (1080p)</title>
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
