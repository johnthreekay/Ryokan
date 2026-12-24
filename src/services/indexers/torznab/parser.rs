//! Torznab/newznab response parser, pure on `&str`: search responses
//! (RSS 2.0 with `<torznab:attr>`), caps, and `<error>` bodies.

use regex_lite::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

use super::super::{CategoryCap, IndexerCaps, Release, SearchModeCap};
use crate::models::indexers::KIND_NEWZNAB;

/// A decoded `<error code="N" description="..."/>` body, which arrives
/// with HTTP 200.
#[derive(Debug, Clone, PartialEq)]
pub struct TorznabError {
    pub code: i32,
    pub description: String,
}

/// The `<error/>` in a body, if any. Runs on every response: keep it
/// cheap.
pub fn parse_error(xml: &str) -> Option<TorznabError> {
    static RE_ERROR: LazyLock<Regex> = LazyLock::new(|| {
        // Self-closing or paired. Captures: 1=code, 2=description.
        Regex::new(r#"(?is)<error\b[^>]*\bcode\s*=\s*"(\d+)"[^>]*\bdescription\s*=\s*"([^"]*)""#)
            .expect("torznab error pattern compiles")
    });
    let caps = RE_ERROR.captures(xml)?;
    let code = caps.get(1)?.as_str().parse::<i32>().ok()?;
    let description = decode_xml(caps.get(2)?.as_str());
    Some(TorznabError { code, description })
}

/// A search response's releases, each stamped with the indexer's id,
/// priority and name. `kind` is the row's, `torznab` or `newznab`: one
/// item can offer a torrent and an NZB, and the row says which is wanted.
/// `Ok(Err(_))` for an `<error/>` body; an empty list is not a failure.
pub fn parse_search_response(
    xml: &str,
    kind: &str,
    indexer_id: i64,
    indexer_priority: i32,
    indexer_name: &str,
) -> Result<Result<Vec<Release>, TorznabError>, String> {
    if let Some(err) = parse_error(xml) {
        return Ok(Err(err));
    }

    let mut releases = Vec::new();
    for block in item_blocks(xml).take(MAX_ITEMS) {
        let Some(release) =
            parse_item_block(block, kind, indexer_id, indexer_priority, indexer_name)
        else {
            continue;
        };
        // A mangled item is skipped, not the page. A title past the
        // release-title cap is no real release.
        if release.title.is_empty()
            || release.title.len() > crate::services::media::MAX_RELEASE_TITLE_BYTES
        {
            continue;
        }
        releases.push(release);
    }
    Ok(Ok(releases))
}

/// How many items a search response holds, the unusable ones included.
pub fn item_count(xml: &str) -> usize {
    item_blocks(xml).take(MAX_ITEMS).count()
}

/// Most items read from one response; the rest are ignored. Prowlarr
/// pages at 100 and Jackett's aggregate rarely passes a few hundred.
pub(crate) const MAX_ITEMS: usize = 1000;

/// `None` for a newznab item that offers only a torrent: there is no NZB
/// (yet) to send a usenet client.
fn parse_item_block(
    block: &str,
    kind: &str,
    indexer_id: i64,
    indexer_priority: i32,
    indexer_name: &str,
) -> Option<Release> {
    let usenet = kind == KIND_NEWZNAB;
    let title = decode_xml(&extract_tag(block, "title"));
    let guid = decode_xml(&extract_tag(block, "guid"));
    let link = decode_xml(&extract_tag(block, "link"));
    // The enclosure URL is the download; `<link>` is sometimes a
    // comments page.
    let enclosure = parse_enclosure(block, usenet);
    if usenet && enclosure.is_torrent() {
        return None;
    }
    // Under 1 MiB it is the .torrent file's own size, not the release's.
    let size_from_enclosure = Some(enclosure.length)
        .filter(|length| *length >= 1 << 20)
        .unwrap_or(0);

    // Names lowercased: some private trackers case them differently.
    let all_attrs = torznab_attr_pairs(block);
    let attrs = first_values(&all_attrs);
    let attr = |key: &str| attrs.get(&key.to_ascii_lowercase()).cloned();

    // `pubDate` is when the indexer listed it. The post's own date is the
    // same at every indexer.
    let posted = attr("usenetdate")
        .filter(|_| usenet)
        .map_or(0, |date| parse_rfc2822_to_unix(&date));
    let publish_date = if posted > 0 {
        posted
    } else {
        parse_rfc2822_to_unix(&decode_xml(&extract_tag(block, "pubDate")))
    };

    let size_bytes = attr("size")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(size_from_enclosure);
    let seeders = attr("seeders").and_then(|s| s.parse::<i32>().ok());
    let leechers = attr("leechers")
        .or_else(|| {
            attr("peers").and_then(|p| {
                // Some send only `peers` (seeders + leechers).
                let peers = p.parse::<i32>().ok()?;
                Some((peers - seeders.unwrap_or(0)).max(0).to_string())
            })
        })
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(0);
    // An indexer that mirrors torrents to usenet names the torrent on the
    // usenet item too. A newznab release carries none of it: the grab
    // paths send a magnet before the link, and a hash on the grab's row
    // stands for a torrent, never for the usenet client's job.
    let (magnet, info_hash) = if usenet {
        (String::new(), String::new())
    } else {
        let magnet = attr("magneturl").unwrap_or_default();
        // Only a real hash is kept (`normalize_info_hash`: some indexers
        // send `all`). Without the attribute the hash comes from the
        // item's magnet, wherever it is: a grab with no hash can't be
        // found in the client again, and dedup and the blocklist miss it.
        let info_hash = attr("infohash")
            .and_then(|s| crate::services::download_client::normalize_info_hash(&s))
            .or_else(|| {
                [magnet.as_str(), enclosure.url.as_str(), link.as_str()]
                    .into_iter()
                    .filter(|url| url.starts_with("magnet:"))
                    .map(crate::services::nyaa::extract_hash)
                    .find(|hash| !hash.is_empty())
            })
            .unwrap_or_default();
        (magnet, info_hash)
    };

    // Every `category`, not the first: an item may carry both 5070 and
    // a mis-tag like 5999.
    let categories = all_attrs
        .iter()
        .filter(|(name, _)| name == "category")
        .filter_map(|(_, value)| value.parse::<i32>().ok())
        .collect();
    let download_volume_factor = attr("downloadvolumefactor").and_then(|s| s.parse::<f32>().ok());
    let upload_volume_factor = attr("uploadvolumefactor").and_then(|s| s.parse::<f32>().ok());

    let extra = attrs
        .iter()
        .filter(|(k, _)| !WELL_KNOWN_ATTRS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let download_url = if !enclosure.url.is_empty() {
        enclosure.url
    } else {
        link.clone()
    };

    Some(Release {
        indexer_id,
        indexer_priority,
        indexer_name: indexer_name.to_string(),
        title,
        guid,
        link: download_url,
        magnet,
        usenet,
        publish_date,
        size_bytes,
        seeders,
        leechers,
        info_hash,
        categories,
        download_volume_factor,
        upload_volume_factor,
        extra,
    })
}

const WELL_KNOWN_ATTRS: &[&str] = &[
    "size",
    "seeders",
    "leechers",
    "peers",
    "infohash",
    "magneturl",
    "category",
    "downloadvolumefactor",
    "uploadvolumefactor",
];

const NZB_TYPE: &str = "application/x-nzb";
const TORRENT_TYPE: &str = "application/x-bittorrent";

#[derive(Default)]
struct EnclosureAttrs {
    url: String,
    length: u64,
    mime_type: String,
}

impl EnclosureAttrs {
    fn is_torrent(&self) -> bool {
        self.mime_type.starts_with(TORRENT_TYPE) || self.url.starts_with("magnet:")
    }
}

/// The item's download for a row of this kind. AnimeTosho's items carry
/// the `.torrent` first and the `.nzb` second, so the row's own type
/// wins. With none of that type it is the first one, except that a usenet
/// row takes a torrent only when there is nothing else.
fn parse_enclosure(block: &str, usenet: bool) -> EnclosureAttrs {
    let own_type = if usenet { NZB_TYPE } else { TORRENT_TYPE };
    let mut picked: Option<EnclosureAttrs> = None;
    let mut from = 0;
    while let Some(tag) = next_open_tag(block, &["enclosure"], from) {
        from = tag.end;
        let enclosure = EnclosureAttrs {
            url: extract_xml_attr(tag.attrs, "url"),
            length: extract_xml_attr(tag.attrs, "length")
                .parse::<u64>()
                .unwrap_or(0),
            mime_type: extract_xml_attr(tag.attrs, "type")
                .trim()
                .to_ascii_lowercase(),
        };
        if enclosure.mime_type.starts_with(own_type) {
            return enclosure;
        }
        if picked
            .as_ref()
            .is_none_or(|first| usenet && first.is_torrent())
        {
            picked = Some(enclosure);
        }
    }
    picked.unwrap_or_default()
}

/// Every `<torznab:attr name="X" value="Y"/>` (or `newznab:attr`) in
/// an item, in document order, names lowercased and both sides
/// decoded.
fn torznab_attr_pairs(block: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(tag) = next_open_tag(block, &["torznab:attr", "newznab:attr"], from) {
        from = tag.end;
        let name = extract_xml_attr(tag.attrs, "name").to_ascii_lowercase();
        if !name.is_empty() {
            out.push((name, extract_xml_attr(tag.attrs, "value")));
        }
    }
    out
}

/// The first value of each attribute. A repeating attribute
/// (`category`) is read from the full list instead.
fn first_values(pairs: &[(String, String)]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (name, value) in pairs {
        out.entry(name.clone()).or_insert_with(|| value.clone());
    }
    out
}

/// Every value of a repeating attr in `block` (`category` is the one
/// that repeats). Names outside `[A-Za-z0-9_-]` match nothing.
pub fn parse_repeating_attr(block: &str, name: &str) -> Vec<String> {
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Vec::new();
    }
    torznab_attr_pairs(block)
        .into_iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
        .collect()
}

/// Every category id on an item, repeats included.
pub fn extract_all_categories(block: &str) -> Vec<i32> {
    parse_repeating_attr(block, "category")
        .into_iter()
        .filter_map(|s| s.parse::<i32>().ok())
        .collect()
}

/// A caps response. Best effort: indexers vary, so a missing field is
/// `None` or empty, never an error.
pub fn parse_caps_response(xml: &str) -> Result<IndexerCaps, String> {
    if let Some(err) = parse_error(xml) {
        return Err(format!(
            "Indexer caps returned error code {}: {}",
            err.code, err.description
        ));
    }

    static RE_LIMITS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<limits\b([^>]*)>").expect("compiles"));
    let limits_block = RE_LIMITS
        .captures(xml)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())
        .unwrap_or("");
    let max_limit = extract_xml_attr(limits_block, "max").parse::<u32>().ok();
    let default_limit = extract_xml_attr(limits_block, "default")
        .parse::<u32>()
        .ok();

    Ok(IndexerCaps {
        categories: parse_caps_categories(xml),
        search_modes: parse_caps_search_modes(xml),
        max_limit,
        default_limit,
    })
}

/// Each `<category>` with its `<subcat>`s. A paired tag's body is
/// looked for only before the next open tag, so the scan is linear.
/// Don't go back to one `<category ...>(.*?)</category>` pattern: an
/// unclosed tag made every later match scan to the end (15 s for a
/// 218 KB body).
fn parse_caps_categories(xml: &str) -> Vec<CategoryCap> {
    static RE_CATEGORY_OPEN: LazyLock<Regex> = LazyLock::new(|| {
        // Captures: 1=attrs, 2=`/` for a self-closing tag.
        Regex::new(r#"(?is)<category\b([^>]*?)(/?)\s*>"#).expect("category pattern compiles")
    });
    static RE_SUBCAT: LazyLock<Regex> = LazyLock::new(|| {
        // Subcats are self-closing; a trailing `/` in the capture is
        // harmless.
        Regex::new(r#"(?is)<subcat\b([^>]*?)>"#).expect("subcat pattern compiles")
    });
    struct Open<'a> {
        start: usize,
        end: usize,
        attrs: &'a str,
        self_closing: bool,
    }
    let opens: Vec<Open> = RE_CATEGORY_OPEN
        .captures_iter(xml)
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            Some(Open {
                start: whole.start(),
                end: whole.end(),
                attrs: caps.get(1).map_or("", |m| m.as_str()),
                self_closing: caps.get(2).is_some_and(|m| !m.as_str().is_empty()),
            })
        })
        .collect();
    let mut out = Vec::new();
    for (i, open) in opens.iter().enumerate() {
        let Ok(id) = extract_xml_attr(open.attrs, "id").parse::<i32>() else {
            continue;
        };
        let body = if open.self_closing {
            ""
        } else {
            let window_end = opens.get(i + 1).map_or(xml.len(), |next| next.start);
            let window = &xml[open.end..window_end];
            next_close_tag(window, "category", 0).map_or(window, |at| &window[..at])
        };
        let name = decode_xml(&extract_xml_attr(open.attrs, "name"));
        let subcategories = RE_SUBCAT
            .captures_iter(body)
            .filter_map(|sc| {
                let sub_attrs = sc.get(1).map(|m| m.as_str()).unwrap_or("");
                let sub_id = extract_xml_attr(sub_attrs, "id").parse::<i32>().ok()?;
                let sub_name = decode_xml(&extract_xml_attr(sub_attrs, "name"));
                Some(CategoryCap {
                    id: sub_id,
                    name: sub_name,
                    subcategories: Vec::new(),
                })
            })
            .collect();
        out.push(CategoryCap {
            id,
            name,
            subcategories,
        });
    }
    out
}

fn parse_caps_search_modes(xml: &str) -> Vec<SearchModeCap> {
    static RE_MODE: LazyLock<Regex> = LazyLock::new(|| {
        // Captures: 1=tag, 2=attrs.
        Regex::new(r#"(?is)<((?:search|tv-search|movie-search|music-search|book-search|audio-search))\b([^>]*?)>"#)
            .expect("search mode pattern compiles")
    });
    let mut out = Vec::new();
    for caps in RE_MODE.captures_iter(xml) {
        let tag = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let attrs = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let available = extract_xml_attr(attrs, "available").eq_ignore_ascii_case("yes");
        let supported_params = extract_xml_attr(attrs, "supportedParams");
        let supported_params: Vec<String> = if supported_params.is_empty() {
            Vec::new()
        } else {
            supported_params
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        out.push(SearchModeCap {
            mode: tag.to_string(),
            available,
            supported_params,
        });
    }
    out
}

// ── Tag scanner ──────────────────────────────────────────────────
//
// The item path finds tags by hand: jump from `<` to `<` (a memchr
// scan) and compare the name without ASCII case. Don't swap in regexes:
// regex-lite has no literal prefilter, and a pattern per tag ran the
// full matcher over every byte several times (~190 ms a 1,000-item
// page).

/// An open tag: the attribute text between the name and `>`, and the
/// offset just past `>`.
struct OpenTag<'a> {
    attrs: &'a str,
    end: usize,
}

/// The next `<name ...>` at or after `from` for any of `names`
/// (ASCII, compared without case; the name must be followed by `>`,
/// `/` or whitespace, so `<item>` never matches `<items>`).
fn next_open_tag<'a>(hay: &'a str, names: &[&str], from: usize) -> Option<OpenTag<'a>> {
    let bytes = hay.as_bytes();
    let mut at = from;
    while let Some(offset) = hay.get(at..)?.find('<') {
        let start = at + offset;
        for name in names {
            let name_end = start + 1 + name.len();
            if bytes
                .get(start + 1..name_end)
                .is_some_and(|n| n.eq_ignore_ascii_case(name.as_bytes()))
                && bytes
                    .get(name_end)
                    .is_some_and(|&b| b == b'>' || b == b'/' || b.is_ascii_whitespace())
            {
                let close = name_end + hay[name_end..].find('>')?;
                return Some(OpenTag {
                    attrs: &hay[name_end..close],
                    end: close + 1,
                });
            }
        }
        at = start + 1;
    }
    None
}

/// Offset of the next `</name` at or after `from` (followed by `>` or
/// whitespace), without ASCII case.
fn next_close_tag(hay: &str, name: &str, from: usize) -> Option<usize> {
    let bytes = hay.as_bytes();
    let mut at = from;
    while let Some(offset) = hay.get(at..)?.find("</") {
        let start = at + offset;
        let name_end = start + 2 + name.len();
        if bytes
            .get(start + 2..name_end)
            .is_some_and(|n| n.eq_ignore_ascii_case(name.as_bytes()))
            && bytes
                .get(name_end)
                .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace())
        {
            return Some(start);
        }
        at = start + 2;
    }
    None
}

/// The body of every `<item>...</item>`, in order. An item with no
/// closing tag ends the list.
fn item_blocks(xml: &str) -> impl Iterator<Item = &str> {
    let mut from = 0;
    std::iter::from_fn(move || {
        let open = next_open_tag(xml, &["item"], from)?;
        let close = next_close_tag(xml, "item", open.end)?;
        from = close;
        Some(&xml[open.end..close])
    })
}

/// The text of the first `<tag>...</tag>` in `block`, CDATA stripped.
/// A self-closing or unclosed tag reads as empty.
fn extract_tag(block: &str, tag: &str) -> String {
    let Some(open) = next_open_tag(block, &[tag], 0) else {
        return String::new();
    };
    if open.attrs.ends_with('/') {
        return String::new();
    }
    next_close_tag(block, tag, open.end)
        .map(|close| strip_cdata(&block[open.end..close]))
        .unwrap_or_default()
}

/// Pull a double-quoted attribute value from a tag's attribute list
/// (`attrs` is the text between the tag name and `>`). Names compare
/// without case, and each `name="value"` pair is read in turn, so a
/// name can't match inside another (`foo-name="..."`) or inside a
/// value.
fn extract_xml_attr(attrs: &str, name: &str) -> String {
    let mut rest = attrs;
    loop {
        let Some(eq) = rest.find('=') else {
            return String::new();
        };
        let key = rest[..eq]
            .trim_end()
            .rsplit(|c: char| c.is_ascii_whitespace())
            .next()
            .unwrap_or("");
        let after = rest[eq + 1..].trim_start();
        let Some(quoted) = after.strip_prefix('"') else {
            rest = after;
            continue;
        };
        let Some(close) = quoted.find('"') else {
            return String::new();
        };
        if key.eq_ignore_ascii_case(name) {
            return decode_xml(&quoted[..close]);
        }
        rest = &quoted[close + 1..];
    }
}

fn strip_cdata(value: &str) -> String {
    value
        .trim()
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(value)
        .trim()
        .to_string()
}

/// The five predefined XML entities and numeric references. A twin of
/// `rss::feed`'s private `decode_xml`. An unknown or bad entity is kept
/// literally.
fn decode_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        // No `;` within 10 chars: a literal `&`.
        let mut entity = String::new();
        let mut found = false;
        for _ in 0..10 {
            match chars.next() {
                Some(';') => {
                    found = true;
                    break;
                }
                Some(ch) => entity.push(ch),
                None => break,
            }
        }
        if !found {
            out.push('&');
            out.push_str(&entity);
            continue;
        }
        match entity.as_str() {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with('#') => {
                let body = &num[1..];
                let parsed = if let Some(hex) = body.strip_prefix(['x', 'X']) {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    body.parse::<u32>().ok()
                };
                if let Some(code) = parsed
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                } else {
                    out.push('&');
                    out.push_str(&entity);
                    out.push(';');
                }
            }
            _ => {
                out.push('&');
                out.push_str(&entity);
                out.push(';');
            }
        }
    }
    out
}

/// An RFC 2822 datetime ("Fri, 24 Apr 2026 18:32:01 +0000") as Unix
/// seconds; 0 when it doesn't parse.
fn parse_rfc2822_to_unix(s: &str) -> i64 {
    if s.is_empty() {
        return 0;
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 5 {
        return 0;
    }
    // ["Fri,", "24", "Apr", "2026", "18:32:01", "+0000"?]. Day and year
    // are range-checked first: out of range, the day math below
    // overflows.
    let day: u32 = match parts[1].parse() {
        Ok(n @ 1..=31) => n,
        _ => return 0,
    };
    let month = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return 0,
    };
    let year: i32 = match parts[3].parse() {
        Ok(n @ 1..=9999) => n,
        _ => return 0,
    };
    let time_parts: Vec<&str> = parts[4].split(':').collect();
    if time_parts.len() != 3 {
        return 0;
    }
    let hour: u32 = time_parts[0].parse().unwrap_or(0);
    let minute: u32 = time_parts[1].parse().unwrap_or(0);
    let second: u32 = time_parts[2].parse().unwrap_or(0);

    // Howard Hinnant's days_from_civil.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u32;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era as i64 * 146097 + doe as i64 - 719468;
    let unix = days_since_epoch * 86400 + hour as i64 * 3600 + minute as i64 * 60 + second as i64;

    // A numeric ±HHMM offset; a named zone reads as UTC.
    if parts.len() >= 6 {
        let tz = parts[5];
        if let Some(sign) = tz.chars().next()
            && (sign == '+' || sign == '-')
            && tz.len() >= 5
        {
            // `get`, not `[1..3]`: a multi-byte character (`+0é00`)
            // would put the slice inside it and panic.
            let hh: i64 = tz.get(1..3).and_then(|v| v.parse().ok()).unwrap_or(0);
            let mm: i64 = tz.get(3..5).and_then(|v| v.parse().ok()).unwrap_or(0);
            let offset = (hh * 3600 + mm * 60) * if sign == '+' { -1 } else { 1 };
            return unix + offset;
        }
    }
    unix
}

#[cfg(test)]
mod info_hash_tests {
    use super::*;
    use crate::models::indexers::KIND_TORZNAB;

    fn item_with_hash(hash: &str) -> String {
        format!(
            r#"<item><title>Show - 01</title><link>https://idx.example/dl/1</link>
            <torznab:attr name="infohash" value="{hash}"/></item>"#
        )
    }

    #[test]
    fn an_infohash_that_is_not_a_hash_is_dropped() {
        for bad in ["all", "ABC", "aabbccddeeff00112233445566778899aabbccdd|x"] {
            let release =
                parse_item_block(&item_with_hash(bad), KIND_TORZNAB, 1, 0, "idx").unwrap();
            assert_eq!(release.info_hash, "", "{bad}");
        }
        let release = parse_item_block(
            &item_with_hash("AABBCCDDEEFF00112233445566778899AABBCCDD"),
            KIND_TORZNAB,
            1,
            0,
            "idx",
        )
        .unwrap();
        assert_eq!(
            release.info_hash,
            "aabbccddeeff00112233445566778899aabbccdd"
        );
    }

    #[test]
    fn a_non_ascii_timezone_does_not_panic() {
        let base = parse_rfc2822_to_unix("Fri, 24 Apr 2026 18:32:01 +0000");
        assert_eq!(
            parse_rfc2822_to_unix("Fri, 24 Apr 2026 18:32:01 +0é00"),
            base
        );
    }

    #[test]
    fn hostile_dates_read_as_unknown_instead_of_overflowing() {
        for raw in [
            "Sun, 0 Mar 2026 00:00:00 +0000",
            "Sun, 32 Apr 2026 00:00:00 +0000",
            "Sun, 4294967295 Apr 2026 00:00:00 +0000",
            "Sun, 1 Jan -2147483648 00:00:00 +0000",
            "Sun, 1 Jan 2147483647 00:00:00 +0000",
            "Sun, 1 Jan 0 00:00:00 +0000",
        ] {
            assert_eq!(parse_rfc2822_to_unix(raw), 0, "{raw}");
        }
        assert_eq!(
            parse_rfc2822_to_unix("Fri, 24 Apr 2026 18:32:01 +0000"),
            1_777_055_521
        );
        assert_eq!(
            parse_rfc2822_to_unix("Sun, 1 Mar 2026 00:00:00 +0000"),
            1_772_323_200
        );
    }
}
