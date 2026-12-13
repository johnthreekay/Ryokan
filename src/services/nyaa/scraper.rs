//! Nyaa HTML scraping + title classification.
//!
//! Everything that turns a page of HTML into typed `SearchResult`s:
//! DOM selectors, regex patterns for season/batch markers, the
//! `parse_results` + `parse_view_page` entry points, plus the batch-
//! detection + title-classification helpers that run on each row.
//! `parse_rss_listing` reads the RSS form of a results page into the
//! same `SearchResult`s.

use std::sync::LazyLock;

// `::scraper` disambiguates the crate from the containing module of the
// same name. Without the leading ::, `scraper::Html` resolves to
// `self::scraper` (this file) instead of the external crate.
use ::scraper::{Html, Selector};

use super::{NYAA_TRACKER_SET, PAGE_SIZE, SearchOptions, SearchResult, extract_hash, nyaa_base};
use crate::services::release_title;

static SEL_ROW: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("table.torrent-list tbody tr").expect("SEL_ROW parses"));
static SEL_TD: LazyLock<Selector> = LazyLock::new(|| Selector::parse("td").expect("SEL_TD parses"));
static SEL_A: LazyLock<Selector> = LazyLock::new(|| Selector::parse("a").expect("SEL_A parses"));
static SEL_NEXT: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("ul.pagination li.next:not(.disabled)").expect("SEL_NEXT parses")
});
static SEL_PAGE_INFO: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(".pagination-page-info").expect("SEL_PAGE_INFO parses"));

/// Pre-compiled selectors for the single-torrent view page
/// (`/view/<id>`). Used by [`fetch_view_result`] for the SeaDex-bypass
/// path that ingests curated torrents directly from their view URLs
/// instead of going through the text search.
static SEL_VIEW_TITLE: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("div.panel h3.panel-title").expect("SEL_VIEW_TITLE parses"));
static SEL_VIEW_ROW: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("div.panel-body div.row").expect("SEL_VIEW_ROW parses"));
// Target Nyaa's actual Bootstrap grid columns (`col-md-1`, `col-md-5`, etc.)
// rather than every `<div>` in the row. The broader `div` selector also
// descended into nested `<div>`s like embedded MediaInfo blocks, which
// made the label/value pair-up (`while i + 1 < cols.len()` in
// `parse_view_page`) drift and silently zero out seeder/leecher counts
// on view pages that had any extra inner markup.
static SEL_VIEW_COL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("div[class*='col-md-']").expect("SEL_VIEW_COL parses"));
static SEL_VIEW_MAGNET: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("a.card-footer-item[href^='magnet:']").expect("SEL_VIEW_MAGNET parses")
});
static SEL_VIEW_TORRENT: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("a.card-footer-item[href$='.torrent']").expect("SEL_VIEW_TORRENT parses")
});

/// One results page as Nyaa listed it.
pub(super) struct Listing {
    /// The rows in Nyaa's order, each scored.
    pub results: Vec<SearchResult>,
    pub has_next: bool,
    /// How many results the whole search has, from the page's
    /// "Displaying results 76-150 out of 1000 results." line. `None`
    /// when the page does not say (an empty result, a changed layout).
    pub total: Option<i32>,
}

/// The "out of N results" figure in a results page's paging line.
fn total_results(document: &Html) -> Option<i32> {
    let info: String = document.select(&SEL_PAGE_INFO).next()?.text().collect();
    let after = info.split("out of").nth(1)?;
    let digits: String = after
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

pub(super) fn parse_listing(html: &str, opts: &SearchOptions) -> Listing {
    parse_listing_on(&nyaa_base(), html, opts)
}

/// [`parse_listing`] with the Nyaa origin the page's relative links
/// are read against.
fn parse_listing_on(base: &str, html: &str, opts: &SearchOptions) -> Listing {
    let document = Html::parse_document(html);

    let mut results = Vec::new();

    for row in document.select(&SEL_ROW) {
        let tds: Vec<_> = row.select(&SEL_TD).collect();
        if tds.len() < 8 {
            continue;
        }

        // Category td is index 0, name td is index 1.
        let name_td = tds[1];
        let links: Vec<_> = name_td.select(&SEL_A).collect();

        // Find the last non-comment link as the title link.
        let title_link = links.iter().rev().find(|a| {
            a.value()
                .attr("href")
                .map(|h| h.starts_with("/view/"))
                .unwrap_or(false)
        });

        let (title, link) = match title_link {
            Some(a) => {
                let title = a.text().collect::<String>().trim().to_string();
                let href = a.value().attr("href").unwrap_or("");
                let link = format!("{}{}", base, href);
                (title, link)
            }
            None => continue,
        };

        // Torrent and magnet links (td index 2).
        let link_td = tds[2];
        let link_anchors: Vec<_> = link_td.select(&SEL_A).collect();
        let torrent = link_anchors
            .iter()
            .find_map(|a| {
                let href = a.value().attr("href").unwrap_or("");
                if href.ends_with(".torrent") {
                    Some(format!("{}{}", base, href))
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let magnet = link_anchors
            .iter()
            .find_map(|a| {
                let href = a.value().attr("href").unwrap_or("");
                if href.starts_with("magnet:") {
                    Some(href.to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default();

        // Size (td index 3).
        let size = tds[3].text().collect::<String>().trim().to_string();
        let size_bytes = parse_size(&size);

        // Upload date (td index 4) — Nyaa renders "YYYY-MM-DD HH:MM"
        // in UTC. Some cells also carry a `data-timestamp` attribute
        // with the Unix epoch; we prefer the text since it's already
        // display-ready.
        let upload_date = tds[4].text().collect::<String>().trim().to_string();

        // Seeders, leechers, downloads (td indices 5, 6, 7).
        let seeders = parse_int(&tds[5].text().collect::<String>());
        let leechers = parse_int(&tds[6].text().collect::<String>());
        let downloads = parse_int(&tds[7].text().collect::<String>());

        // Trusted/remake detection from row class.
        let row_class = row.value().attr("class").unwrap_or("");
        let is_trusted = row_class.contains("success");

        results.push(listed_result(
            ListedRow {
                title,
                link,
                magnet,
                torrent,
                size,
                size_bytes,
                seeders,
                leechers,
                downloads,
                is_trusted,
                upload_date,
            },
            opts,
        ));
    }

    // Detect if there's a next page.
    let has_next = {
        let pagination_exists = document.select(&SEL_NEXT).next().is_some();
        // Fallback: if we got 75 results (full page), assume there might be more.
        pagination_exists || results.len() >= 75
    };

    Listing {
        results,
        has_next,
        total: total_results(&document),
    }
}

/// One release as a results page lists it, before it is classified and
/// scored. The HTML page and its RSS form both come to this.
struct ListedRow {
    title: String,
    link: String,
    magnet: String,
    torrent: String,
    size: String,
    size_bytes: i64,
    seeders: i32,
    leechers: i32,
    downloads: i32,
    is_trusted: bool,
    upload_date: String,
}

/// A listed release as a scored [`SearchResult`].
fn listed_result(row: ListedRow, opts: &SearchOptions) -> SearchResult {
    // Filename-layer classification (release-title fields + source-token scan).
    // Drops the old ad-hoc bracket/regex extract and mirrors what the
    // grab-side pipeline's Layer 1 produces, so the label the user
    // sees in interactive search equals the value persisted on grab.
    let classified = classify_search_result(&row.title);
    let info_hash = extract_hash(&row.magnet);

    let mut result = SearchResult {
        match_provenance: None,
        title: row.title,
        link: row.link,
        magnet: row.magnet,
        torrent: row.torrent,
        size: row.size,
        size_bytes: row.size_bytes,
        seeders: row.seeders,
        leechers: row.leechers,
        downloads: row.downloads,
        group: classified.group,
        resolution: classified.resolution,
        quality_label: classified.quality_label,
        source: classified.source,
        web_kind: classified.web_kind,
        is_remux: classified.is_remux,
        is_bdmv: classified.is_bdmv,
        is_batch: classified.is_batch,
        is_trusted: row.is_trusted,
        score: 0,
        info_hash,
        score_breakdown: Vec::new(),
        upload_date: row.upload_date,
        indexer_id: None,
        indexer_name: String::new(),
    };

    let (total, breakdown) =
        crate::services::scoring::score_result_with_breakdown(&result, opts, opts.prefer_subs);
    result.score = total;
    result.score_breakdown = breakdown;
    result
}

/// The RSS form of a results page (`?page=rss`) read as a [`Listing`].
/// Nyaa lists the same releases in the same order as the HTML page, with
/// every field a row shows: the title, the `/view/` page (`guid`), the
/// `.torrent` (`link`), the info hash, size, peers, downloads, the
/// trusted and remake flags and the upload time (`pubDate`). The magnet
/// is built as Nyaa builds the one on its page. The RSS form has no
/// paging line, so `total` is `None` and a full page counts as more.
pub(super) fn parse_rss_listing(xml: &str, opts: &SearchOptions) -> Listing {
    let mut results = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<item>") {
        let after = &rest[start + "<item>".len()..];
        let Some(end) = after.find("</item>") else {
            break;
        };
        let item = &after[..end];
        rest = &after[end + "</item>".len()..];

        let field = |tag: &str| rss_field(item, tag).unwrap_or_default();
        let title = field("title").trim().to_string();
        if title.is_empty() {
            continue;
        }
        // Nyaa prints the hash as lowercase hex; anything else is not a
        // hash, and gets no magnet (as a row with none in the HTML).
        let magnet = crate::services::download_client::normalize_info_hash(&field("nyaa:infoHash"))
            .map(|hash| nyaa_magnet(&hash, &title))
            .unwrap_or_default();
        let size = field("nyaa:size").trim().to_string();
        let size_bytes = parse_size(&size);
        // A remake row is red on the HTML page, trusted or not.
        let is_trusted =
            field("nyaa:trusted").trim() == "Yes" && field("nyaa:remake").trim() != "Yes";
        let upload_date =
            crate::services::datetime::rfc2822_minute(&field("pubDate")).unwrap_or_default();

        results.push(listed_result(
            ListedRow {
                link: field("guid").trim().to_string(),
                torrent: field("link").trim().to_string(),
                magnet,
                size,
                size_bytes,
                seeders: parse_int(&field("nyaa:seeders")),
                leechers: parse_int(&field("nyaa:leechers")),
                downloads: parse_int(&field("nyaa:downloads")),
                is_trusted,
                upload_date,
                title,
            },
            opts,
        ));
    }
    let has_next = results.len() >= PAGE_SIZE as usize;
    Listing {
        results,
        has_next,
        total: None,
    }
}

/// The magnet Nyaa's results page shows for a release: its info hash,
/// the title as `dn` and Nyaa's five trackers, every value percent-
/// encoded but for letters, digits and `-._~` (Python's `quote` with
/// nothing kept safe, which is what Nyaa writes).
fn nyaa_magnet(hash: &str, title: &str) -> String {
    let mut magnet = format!(
        "magnet:?xt=urn:btih:{hash}&dn={}",
        urlencoding::encode(title)
    );
    for tracker in NYAA_TRACKER_SET {
        magnet.push_str("&tr=");
        magnet.push_str(&urlencoding::encode(tracker));
    }
    magnet
}

/// The text of the first `<tag>` (attributes allowed) in an RSS item:
/// a CDATA section as written, anything else with its character
/// references decoded. `None` when the item has no such element.
fn rss_field(item: &str, tag: &str) -> Option<String> {
    let mut from = 0;
    let content_start = loop {
        let at = from + item[from..].find('<')?;
        let name_end = at + 1 + tag.len();
        if item.get(at + 1..name_end) == Some(tag)
            && matches!(
                item.as_bytes().get(name_end),
                Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')
            )
        {
            break name_end + item[name_end..].find('>')? + 1;
        }
        from = at + 1;
    };
    let close = format!("</{tag}>");
    let raw = &item[content_start..content_start + item[content_start..].find(&close)?];
    let trimmed = raw.trim();
    Some(
        match trimmed
            .strip_prefix("<![CDATA[")
            .and_then(|s| s.strip_suffix("]]>"))
        {
            Some(text) => text.to_string(),
            None => decode_xml_text(raw),
        },
    )
}

/// XML character references decoded in one pass: the five named
/// entities and decimal or hex numbers (`&#39;`, `&#x27;`). Anything
/// else after a `&` is kept as written.
fn decode_xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let decoded = after.find(';').filter(|&end| end <= 10).and_then(|end| {
            let entity = &after[..end];
            let c = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    let num = entity.strip_prefix('#')?;
                    let code = match num.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => num.parse().ok(),
                    };
                    code.and_then(char::from_u32)
                }
            };
            c.map(|c| (c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Classification-derived fields for a single Nyaa row. Bundles the
/// values that used to come from three separate ad-hoc extractors with
/// the richer label the template now renders directly, so `parse_results`
/// only touches one helper per row.
struct ClassifiedFields {
    group: String,
    resolution: String,
    quality_label: String,
    source: String,
    web_kind: String,
    is_remux: bool,
    is_bdmv: bool,
    is_batch: bool,
}

/// Run the filename classifier over a release title and reshape the
/// output for [`SearchResult`]. Mirrors the backend's
/// [`crate::services::source::ClassificationResult::label`] so the UI
/// label in interactive search matches the value a grab would persist.
///
/// The group-map (Layer 3) lookup is not done here — it's async and the
/// parser is sync. Interactive paths that want Layer 3 enrichment call
/// [`enrich_results_with_group_map`] after parsing.
fn classify_search_result(title: &str) -> ClassifiedFields {
    use crate::services::source::{ClassificationResult, DecisionRule, Source};
    use crate::services::source_filename::{classify_filename, classify_filename_parsed};

    // One reading of the title serves the classifier, the group and
    // resolution, and the batch flag.
    let parsed = release_title::parse(title);
    let fc = if title.contains('\0') {
        classify_filename(title)
    } else {
        classify_filename_parsed(title, &parsed)
    };

    // Reduce the filename-layer evidence down to a winning source the
    // same way the multi-layer aggregator would if this were the only
    // layer's output. We don't need confidence/needs_review — we only
    // want a source token for the label — so take the highest-confidence
    // piece of evidence and use its source directly.
    let mut winning_source = Source::Unknown;
    let mut best_conf = 0.0_f32;
    for e in &fc.evidence {
        if e.confidence > best_conf {
            winning_source = e.source;
            best_conf = e.confidence;
        }
    }

    let cls = ClassificationResult {
        source: winning_source,
        resolution: fc.resolution,
        is_remux: fc.is_remux,
        web_kind: fc.web_kind,
        is_bdmv: fc.is_bdmv,
        confidence: best_conf,
        needs_review: false,
        evidence: Vec::new(),
        decision_rule: DecisionRule::default(),
    };

    let quality_label = match cls.label().as_str() {
        "Unknown" => String::new(),
        other => other.to_string(),
    };

    // Group and bare-digit resolution ("1080", which existing templates
    // render as `{{ r.resolution }}p`) as every source reads them.
    let fields = release_title::release_fields_of(parsed);

    ClassifiedFields {
        group: fields.group,
        resolution: fields.resolution,
        quality_label,
        source: match winning_source {
            Source::Unknown => String::new(),
            other => other.as_str().to_string(),
        },
        web_kind: fc.web_kind.as_str().to_string(),
        is_remux: fc.is_remux,
        is_bdmv: fc.is_bdmv,
        is_batch: fields.is_batch,
    }
}

/// Strip exclusion-operator hyphens from a Nyaa search query. Nyaa
/// runs Sphinx full-text search, where a token starting with `-` is
/// interpreted as **NOT this token** — and Sphinx applies that even
/// inside double-quoted phrases (verified live 2026-04-20). AniList's
/// English titles routinely wrap subtitles in decorative hyphens —
/// `Solo Leveling Season 2 -Arise from the Shadow-`, `Re:Zero
/// -Starting Life in Another World-`, etc. — and shipping those raw
/// silently drops every release whose title contains the subtitled
/// word. The Solo Leveling S2 query that ought to surface the EMBER
/// batch (`q=Solo+Leveling+Season+2+-Arise+from+the+Shadow-+batch`)
/// returned zero hits because Sphinx excluded every result containing
/// "Arise".
pub(super) fn sanitize_query_for_nyaa(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    let mut at_token_start = true;
    for ch in query.chars() {
        if at_token_start && ch == '-' {
            // Drop. Stay in token-start state so a run of `--`
            // collapses to nothing.
            continue;
        }
        out.push(ch);
        at_token_start = ch.is_whitespace() || ch == '"';
    }
    out
}

fn parse_size(s: &str) -> i64 {
    let s = s.trim();
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 2 {
        return 0;
    }
    let num: f64 = parts[0].parse().unwrap_or(0.0);
    match parts[1].to_uppercase().as_str() {
        "B" | "BYTES" => num as i64,
        "KIB" | "KB" => (num * 1024.0) as i64,
        "MIB" | "MB" => (num * 1024.0 * 1024.0) as i64,
        "GIB" | "GB" => (num * 1024.0 * 1024.0 * 1024.0) as i64,
        "TIB" | "TB" => (num * 1024.0 * 1024.0 * 1024.0 * 1024.0) as i64,
        _ => 0,
    }
}

fn parse_int(s: &str) -> i32 {
    s.trim().parse().unwrap_or(0)
}

/// Fetch a single Nyaa view page by URL and return a populated
/// [`SearchResult`]. Used by the SeaDex bypass path in auto-search:
/// SeaDex tells us the curated torrent's info hash and view URL for a
/// given AniList ID, but the torrent's title may not contain any of
/// the query tokens (smol's Kizumonogatari pack is titled
/// `[smol] Monogatari (Season 9) ...` so searches for "Kizumonogatari
/// II: Nekketsu-hen" never surface it). Going direct to the view page
/// sidesteps the whole text-match problem.
pub(super) fn parse_view_page(
    html: &str,
    view_url: &str,
    opts: &SearchOptions,
) -> Option<SearchResult> {
    let document = Html::parse_document(html);

    // Title is the first `<h3 class="panel-title">` under the first
    // `.panel` — the second instance is the "File list" header.
    let title = document
        .select(&SEL_VIEW_TITLE)
        .next()?
        .text()
        .collect::<String>()
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }

    // Scrape the labelled key/value rows in the header panel. Nyaa lays
    // them out as `<div class="row"><div class="col-md-1">Label:</div>
    // <div class="col-md-5">value</div> …</div>`, with a second
    // (label, value) pair on the same row for Leechers/Completed/etc.
    let mut seeders = 0i32;
    let mut leechers = 0i32;
    let mut downloads = 0i32;
    let mut size = String::new();
    for row in document.select(&SEL_VIEW_ROW) {
        let cols: Vec<_> = row
            .select(&SEL_VIEW_COL)
            .map(|el| el.text().collect::<String>().trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        // We want pairs: each "Label:" should be followed by its value.
        let mut i = 0;
        while i + 1 < cols.len() {
            let label = cols[i].trim_end_matches(':').trim().to_ascii_lowercase();
            let value = cols[i + 1].trim().to_string();
            match label.as_str() {
                "seeders" => seeders = parse_int(&value),
                "leechers" => leechers = parse_int(&value),
                "completed" => downloads = parse_int(&value),
                "file size" => size = value,
                _ => {}
            }
            i += 2;
        }
    }

    let size_bytes = parse_size(&size);

    // Magnet: first `a.card-footer-item` with a `magnet:` href. Info
    // hash comes from the same magnet via `extract_hash`.
    let magnet = document
        .select(&SEL_VIEW_MAGNET)
        .next()
        .and_then(|a| a.value().attr("href"))
        .unwrap_or("")
        .to_string();
    let info_hash = extract_hash(&magnet);

    // Torrent file URL: sibling `.card-footer-item` ending in .torrent.
    // Paths on nyaa.si are relative, so prefix the configured base URL
    // when needed.
    let torrent = document
        .select(&SEL_VIEW_TORRENT)
        .next()
        .and_then(|a| a.value().attr("href"))
        .map(|href| {
            if href.starts_with("http") {
                href.to_string()
            } else {
                format!("{}{}", nyaa_base(), href)
            }
        })
        .unwrap_or_default();

    let classified = classify_search_result(&title);
    let is_batch = classified.is_batch;

    let mut result = SearchResult {
        match_provenance: None,
        title,
        link: view_url.to_string(),
        magnet,
        torrent,
        size,
        size_bytes,
        seeders,
        leechers,
        downloads,
        group: classified.group,
        resolution: classified.resolution,
        quality_label: classified.quality_label,
        source: classified.source,
        web_kind: classified.web_kind,
        is_remux: classified.is_remux,
        is_bdmv: classified.is_bdmv,
        is_batch,
        // We don't get the row-class `success` tag from a view page, so
        // the trusted flag stays false. Not a problem for the SeaDex
        // path because the SeaDex boost dominates any trusted bonus.
        is_trusted: false,
        score: 0,
        info_hash,
        score_breakdown: Vec::new(),
        // The view page doesn't render the listing-table date column.
        // Callers on this path (SeaDex-bypass) get an empty string.
        upload_date: String::new(),
        indexer_id: None,
        indexer_name: String::new(),
    };

    let (total, breakdown) =
        crate::services::scoring::score_result_with_breakdown(&result, opts, opts.prefer_subs);
    result.score = total;
    result.score_breakdown = breakdown;

    Some(result)
}

#[cfg(test)]
mod listing_tests {
    //! A results page keeps Nyaa's order and reads the total off its
    //! paging line.
    use super::*;

    fn row(id: u32, title: &str, seeders: u32) -> String {
        format!(
            r#"<tr class="default">
                <td><a href="/?c=1_2">Anime</a></td>
                <td colspan="2"><a href="/view/{id}" title="{title}">{title}</a></td>
                <td class="text-center"><a href="/download/{id}.torrent">t</a><a href="magnet:?xt=urn:btih:{id:040x}">m</a></td>
                <td class="text-center">1.4 GiB</td>
                <td class="text-center" data-timestamp="1700000000">2026-11-30 12:34</td>
                <td class="text-center">{seeders}</td>
                <td class="text-center">3</td>
                <td class="text-center">40</td>
            </tr>"#
        )
    }

    fn page(rows: &[String], info: &str, next: bool) -> String {
        format!(
            r#"<html><body><table class="torrent-list"><tbody>{}</tbody></table>
            {info}
            <ul class="pagination">{}</ul></body></html>"#,
            rows.join(""),
            if next {
                r#"<li class="next"><a href="/?p=3">&raquo;</a></li>"#
            } else {
                r#"<li class="next disabled"><a>&raquo;</a></li>"#
            }
        )
    }

    #[test]
    fn rows_stay_in_the_order_nyaa_listed_them() {
        // The second row would score higher (more seeders): a listing
        // is not re-sorted, so an order of Nyaa's survives the read.
        let html = page(
            &[
                row(1, "[A] Show - 01 (1080p)", 1),
                row(2, "[B] Show - 01 (1080p)", 500),
            ],
            "",
            false,
        );
        let listing = parse_listing(&html, &SearchOptions::default());
        let titles: Vec<_> = listing.results.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["[A] Show - 01 (1080p)", "[B] Show - 01 (1080p)"]);
        assert!(listing.results[1].score > listing.results[0].score);
        assert!(!listing.has_next);
    }

    #[test]
    fn the_total_comes_from_the_paging_line() {
        let info = r#"<div class="pagination-page-info">Displaying results 76-150 out of 1000 results.<br>Please refine your search.</div>"#;
        let listing = parse_listing(
            &page(&[row(1, "[A] Show - 01", 1)], info, true),
            &SearchOptions::default(),
        );
        assert_eq!(listing.total, Some(1000));
        assert!(listing.has_next);
        // A page that does not say has no total, and is not an error.
        let silent = parse_listing(
            &page(&[row(1, "[A] Show - 01", 1)], "", false),
            &SearchOptions::default(),
        );
        assert_eq!(silent.total, None);
        let odd = r#"<div class="pagination-page-info">Nothing to see.</div>"#;
        assert_eq!(
            parse_listing(&page(&[], odd, false), &SearchOptions::default()).total,
            None
        );
    }
}

#[cfg(test)]
mod rss_listing_tests {
    //! The RSS form of a results page reads as the page does.
    use super::*;

    /// Three rows of a live results page (`?f=0&c=1_0&q=Frieren`,
    /// 2026-12-13), leading whitespace trimmed: a title with `&`, `>`,
    /// Japanese and a zero-width space (`{ZWSP}` here), a trusted
    /// release (`success`) and a remake (`danger`).
    const LIVE_PAGE_ROWS: &str = r#"<tr class="default">
<td>
<a href="/?c=1_4" title="Anime - Raw">
<img src="/static/img/icons/nyaa/1_4.png" alt="Anime - Raw" class="category-icon">
</a>
</td>
<td colspan="2">
<a href="/view/2151319" title="[7³ACG &amp; ktnbytes{ZWSP}] Sousou no Frieren 葬送のフリーレン S1 [BDRip 1080p AV1 OPUS] + X265 &gt;">[7³ACG &amp; ktnbytes{ZWSP}] Sousou no Frieren 葬送のフリーレン S1 [BDRip 1080p AV1 OPUS] + X265 &gt;</a>
</td>
<td class="text-center">
<a href="/download/2151319.torrent"><i class="fa fa-fw fa-download"></i></a>
<a href="magnet:?xt=urn:btih:9a7b7d3a08d4889b44f0ed6d701468802b766f28&amp;dn=%5B7%C2%B3ACG%20%26%20ktnbytes%E2%80%8B%5D%20Sousou%20no%20Frieren%20%E8%91%AC%E9%80%81%E3%81%AE%E3%83%95%E3%83%AA%E3%83%BC%E3%83%AC%E3%83%B3%20S1%20%5BBDRip%201080p%20AV1%20OPUS%5D%20%2B%20X265%20%3E&amp;tr=http%3A%2F%2Fnyaa.tracker.wf%3A7777%2Fannounce&amp;tr=udp%3A%2F%2Fopen.stealth.si%3A80%2Fannounce&amp;tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&amp;tr=udp%3A%2F%2Fexodus.desync.com%3A6969%2Fannounce&amp;tr=udp%3A%2F%2Ftracker.torrent.eu.org%3A451%2Fannounce"><i class="fa fa-fw fa-magnet"></i></a>
</td>
<td class="text-center">25.8 GiB</td>
<td class="text-center" data-timestamp="1787664895">2026-08-25 13:34</td>
<td class="text-center">7</td>
<td class="text-center">1</td>
<td class="text-center">338</td>
</tr>
<tr class="success">
<td>
<a href="/?c=1_2" title="Anime - English-translated">
<img src="/static/img/icons/nyaa/1_2.png" alt="Anime - English-translated" class="category-icon">
</a>
</td>
<td colspan="2">
<a href="/view/2115493#comments" class="comments" title="1 comment">
<i class="fa fa-comments-o"></i>1</a>
<a href="/view/2115493" title="[SubsPlease] Sousou no Frieren S2 (01-10) (1080p) [Batch]">[SubsPlease] Sousou no Frieren S2 (01-10) (1080p) [Batch]</a>
</td>
<td class="text-center">
<a href="/download/2115493.torrent"><i class="fa fa-fw fa-download"></i></a>
<a href="magnet:?xt=urn:btih:bc25231f657d115e61e68d0e124d3ff5ec101f69&amp;dn=%5BSubsPlease%5D%20Sousou%20no%20Frieren%20S2%20%2801-10%29%20%281080p%29%20%5BBatch%5D&amp;tr=http%3A%2F%2Fnyaa.tracker.wf%3A7777%2Fannounce&amp;tr=udp%3A%2F%2Fopen.stealth.si%3A80%2Fannounce&amp;tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&amp;tr=udp%3A%2F%2Fexodus.desync.com%3A6969%2Fannounce&amp;tr=udp%3A%2F%2Ftracker.torrent.eu.org%3A451%2Fannounce"><i class="fa fa-fw fa-magnet"></i></a>
</td>
<td class="text-center">13.7 GiB</td>
<td class="text-center" data-timestamp="1780074337">2026-05-29 17:05</td>
<td class="text-center">197</td>
<td class="text-center">2</td>
<td class="text-center">10654</td>
</tr>
<tr class="danger">
<td>
<a href="/?c=1_2" title="Anime - English-translated">
<img src="/static/img/icons/nyaa/1_2.png" alt="Anime - English-translated" class="category-icon">
</a>
</td>
<td colspan="2">
<a href="/view/2111183#comments" class="comments" title="2 comments">
<i class="fa fa-comments-o"></i>2</a>
<a href="/view/2111183" title="[No0bSubs] Frieren - Beyond Journey&#39;s End S1+S2 01-38 + Specials + Soundtracks (1080p AV1 SUPER MULTI Audio)">[No0bSubs] Frieren - Beyond Journey&#39;s End S1+S2 01-38 + Specials + Soundtracks (1080p AV1 SUPER MULTI Audio)</a>
</td>
<td class="text-center">
<a href="/download/2111183.torrent"><i class="fa fa-fw fa-download"></i></a>
<a href="magnet:?xt=urn:btih:09982d5a58906d443b7d5f9981b30adf5479b5b3&amp;dn=%5BNo0bSubs%5D%20Frieren%20-%20Beyond%20Journey%27s%20End%20S1%2BS2%2001-38%20%2B%20Specials%20%2B%20Soundtracks%20%281080p%20AV1%20SUPER%20MULTI%20Audio%29&amp;tr=http%3A%2F%2Fnyaa.tracker.wf%3A7777%2Fannounce&amp;tr=udp%3A%2F%2Fopen.stealth.si%3A80%2Fannounce&amp;tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&amp;tr=udp%3A%2F%2Fexodus.desync.com%3A6969%2Fannounce&amp;tr=udp%3A%2F%2Ftracker.torrent.eu.org%3A451%2Fannounce"><i class="fa fa-fw fa-magnet"></i></a>
</td>
<td class="text-center">40.8 GiB</td>
<td class="text-center" data-timestamp="1779040863">2026-05-17 18:01</td>
<td class="text-center">31</td>
<td class="text-center">10</td>
<td class="text-center">1641</td>
</tr>"#;

    /// The same three items from the RSS form of that search, fetched
    /// in the same minute.
    const LIVE_RSS_ITEMS: &str = r#"<item>
<title>[7³ACG &amp; ktnbytes{ZWSP}] Sousou no Frieren 葬送のフリーレン S1 [BDRip 1080p AV1 OPUS] + X265 &gt;</title>
<link>https://nyaa.si/download/2151319.torrent</link>
<guid isPermaLink="true">https://nyaa.si/view/2151319</guid>
<pubDate>Tue, 25 Aug 2026 13:34:55 -0000</pubDate>
<nyaa:seeders>7</nyaa:seeders>
<nyaa:leechers>1</nyaa:leechers>
<nyaa:downloads>338</nyaa:downloads>
<nyaa:infoHash>9a7b7d3a08d4889b44f0ed6d701468802b766f28</nyaa:infoHash>
<nyaa:categoryId>1_4</nyaa:categoryId>
<nyaa:category>Anime - Raw</nyaa:category>
<nyaa:size>25.8 GiB</nyaa:size>
<nyaa:comments>0</nyaa:comments>
<nyaa:trusted>No</nyaa:trusted>
<nyaa:remake>No</nyaa:remake>
<description><![CDATA[<a href="https://nyaa.si/view/2151319">#2151319 | [7³ACG &amp; ktnbytes{ZWSP}] Sousou no Frieren 葬送のフリーレン S1 [BDRip 1080p AV1 OPUS] + X265 &gt;</a> | 25.8 GiB | Anime - Raw | 9a7b7d3a08d4889b44f0ed6d701468802b766f28]]></description>
</item>
<item>
<title>[SubsPlease] Sousou no Frieren S2 (01-10) (1080p) [Batch]</title>
<link>https://nyaa.si/download/2115493.torrent</link>
<guid isPermaLink="true">https://nyaa.si/view/2115493</guid>
<pubDate>Fri, 29 May 2026 17:05:37 -0000</pubDate>
<nyaa:seeders>197</nyaa:seeders>
<nyaa:leechers>2</nyaa:leechers>
<nyaa:downloads>10654</nyaa:downloads>
<nyaa:infoHash>bc25231f657d115e61e68d0e124d3ff5ec101f69</nyaa:infoHash>
<nyaa:categoryId>1_2</nyaa:categoryId>
<nyaa:category>Anime - English-translated</nyaa:category>
<nyaa:size>13.7 GiB</nyaa:size>
<nyaa:comments>1</nyaa:comments>
<nyaa:trusted>Yes</nyaa:trusted>
<nyaa:remake>No</nyaa:remake>
<description><![CDATA[<a href="https://nyaa.si/view/2115493">#2115493 | [SubsPlease] Sousou no Frieren S2 (01-10) (1080p) [Batch]</a> | 13.7 GiB | Anime - English-translated | bc25231f657d115e61e68d0e124d3ff5ec101f69]]></description>
</item>
<item>
<title>[No0bSubs] Frieren - Beyond Journey&#39;s End S1+S2 01-38 + Specials + Soundtracks (1080p AV1 SUPER MULTI Audio)</title>
<link>https://nyaa.si/download/2111183.torrent</link>
<guid isPermaLink="true">https://nyaa.si/view/2111183</guid>
<pubDate>Sun, 17 May 2026 18:01:03 -0000</pubDate>
<nyaa:seeders>31</nyaa:seeders>
<nyaa:leechers>10</nyaa:leechers>
<nyaa:downloads>1641</nyaa:downloads>
<nyaa:infoHash>09982d5a58906d443b7d5f9981b30adf5479b5b3</nyaa:infoHash>
<nyaa:categoryId>1_2</nyaa:categoryId>
<nyaa:category>Anime - English-translated</nyaa:category>
<nyaa:size>40.8 GiB</nyaa:size>
<nyaa:comments>2</nyaa:comments>
<nyaa:trusted>No</nyaa:trusted>
<nyaa:remake>Yes</nyaa:remake>
<description><![CDATA[<a href="https://nyaa.si/view/2111183">#2111183 | [No0bSubs] Frieren - Beyond Journey&#39;s End S1+S2 01-38 + Specials + Soundtracks (1080p AV1 SUPER MULTI Audio)</a> | 40.8 GiB | Anime - English-translated | 09982d5a58906d443b7d5f9981b30adf5479b5b3]]></description>
</item>"#;

    fn live(text: &str) -> String {
        text.replace("{ZWSP}", "\u{200B}")
    }

    fn channel(items: &str) -> String {
        format!(
            r#"<rss xmlns:atom="http://www.w3.org/2005/Atom" xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0">
<channel>
<title>Nyaa - &#34;Frieren&#34; - Torrent File RSS</title>
<description>RSS Feed for &#34;Frieren&#34;</description>
<link>https://nyaa.si/</link>
<atom:link href="https://nyaa.si/?page=rss" rel="self" type="application/rss+xml" />
{items}
</channel>
</rss>"#
        )
    }

    fn item(title: &str, trusted: &str, remake: &str) -> String {
        format!(
            r#"<item>
<title>{title}</title>
<link>https://nyaa.si/download/7.torrent</link>
<guid isPermaLink="true">https://nyaa.si/view/7</guid>
<pubDate>Wed, 05 Aug 2026 09:03:07 -0000</pubDate>
<nyaa:seeders>12</nyaa:seeders>
<nyaa:leechers>3</nyaa:leechers>
<nyaa:downloads>40</nyaa:downloads>
<nyaa:infoHash>0123456789abcdef0123456789abcdef01234567</nyaa:infoHash>
<nyaa:size>1.4 GiB</nyaa:size>
<nyaa:trusted>{trusted}</nyaa:trusted>
<nyaa:remake>{remake}</nyaa:remake>
<description><![CDATA[<a href="https://nyaa.si/view/7">#7 | x</a> | 1.4 GiB]]></description>
</item>"#
        )
    }

    #[test]
    fn a_release_reads_the_same_from_the_page_and_its_rss() {
        let opts = SearchOptions::default();
        let page = format!(
            r#"<html><body><table class="table table-bordered table-hover table-striped torrent-list"><tbody>{}</tbody></table></body></html>"#,
            live(LIVE_PAGE_ROWS)
        );
        let from_page = parse_listing_on("https://nyaa.si", &page, &opts).results;
        let from_rss = parse_rss_listing(&channel(&live(LIVE_RSS_ITEMS)), &opts).results;
        assert_eq!(from_page.len(), 3);
        assert_eq!(from_rss.len(), 3);
        // Every field, the magnet Nyaa wrote on its page included.
        for (page, rss) in from_page.iter().zip(&from_rss) {
            assert_eq!(
                serde_json::to_value(page).unwrap(),
                serde_json::to_value(rss).unwrap()
            );
        }

        let first = &from_rss[0];
        assert_eq!(
            first.title,
            "[7³ACG & ktnbytes\u{200B}] Sousou no Frieren 葬送のフリーレン S1 [BDRip 1080p AV1 OPUS] + X265 >"
        );
        assert_eq!(first.link, "https://nyaa.si/view/2151319");
        assert_eq!(first.torrent, "https://nyaa.si/download/2151319.torrent");
        assert!(
            first.magnet.starts_with(
                "magnet:?xt=urn:btih:9a7b7d3a08d4889b44f0ed6d701468802b766f28\
                 &dn=%5B7%C2%B3ACG%20%26%20ktnbytes%E2%80%8B%5D%20Sousou"
            ),
            "{}",
            first.magnet
        );
        assert!(first.magnet.ends_with(
            "%20%2B%20X265%20%3E&tr=http%3A%2F%2Fnyaa.tracker.wf%3A7777%2Fannounce\
             &tr=udp%3A%2F%2Fopen.stealth.si%3A80%2Fannounce\
             &tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce\
             &tr=udp%3A%2F%2Fexodus.desync.com%3A6969%2Fannounce\
             &tr=udp%3A%2F%2Ftracker.torrent.eu.org%3A451%2Fannounce"
        ));
        assert_eq!(first.info_hash, "9a7b7d3a08d4889b44f0ed6d701468802b766f28");
        assert_eq!(first.upload_date, "2026-08-25 13:34");
        assert_eq!(first.size, "25.8 GiB");
        assert_eq!(first.size_bytes, parse_size("25.8 GiB"));
        assert_eq!(
            (first.seeders, first.leechers, first.downloads),
            (7, 1, 338)
        );
        let trusted: Vec<bool> = from_rss.iter().map(|r| r.is_trusted).collect();
        assert_eq!(trusted, [false, true, false]);
    }

    #[test]
    fn a_cdata_title_is_read_as_written() {
        let rss = channel(&item(
            "<![CDATA[[Group] Show & Tell <Vol 1> &amp; more]]>",
            "No",
            "No",
        ));
        let results = parse_rss_listing(&rss, &SearchOptions::default()).results;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "[Group] Show & Tell <Vol 1> &amp; more");
        assert!(results[0].magnet.contains(
            "&dn=%5BGroup%5D%20Show%20%26%20Tell%20%3CVol%201%3E%20%26amp%3B%20more&tr="
        ));
    }

    #[test]
    fn character_references_in_a_title_are_decoded() {
        let rss = channel(&item(
            "[G] A &amp; B &lt;C&gt; &quot;D&quot; &apos;E&#39; &#x27;F&#34; &#12354; &nbsp; & 5 &#; &#xZZ;",
            "No",
            "No",
        ));
        let results = parse_rss_listing(&rss, &SearchOptions::default()).results;
        assert_eq!(
            results[0].title,
            "[G] A & B <C> \"D\" 'E' 'F\" \u{3042} &nbsp; & 5 &#; &#xZZ;"
        );
    }

    #[test]
    fn an_empty_channel_is_an_empty_listing() {
        // Nyaa's answer to a search with no result: the channel's own
        // title is not a release.
        let listing = parse_rss_listing(&channel(""), &SearchOptions::default());
        assert!(listing.results.is_empty());
        assert!(!listing.has_next);
        assert_eq!(listing.total, None);
        for odd in [
            "",
            "not xml",
            "<rss><channel><item><title>Cut short",
            "<item></item>",
        ] {
            assert!(
                parse_rss_listing(odd, &SearchOptions::default())
                    .results
                    .is_empty(),
                "{odd:?}"
            );
        }
    }

    #[test]
    fn trusted_is_yes_and_not_a_remake() {
        let rss = channel(
            &[
                item("[A] Show - 01", "Yes", "No"),
                item("[B] Show - 01", "No", "No"),
                // The HTML page marks a remake red, trusted or not.
                item("[C] Show - 01", "Yes", "Yes"),
            ]
            .concat(),
        );
        let listing = parse_rss_listing(&rss, &SearchOptions::default());
        let trusted: Vec<(&str, bool)> = listing
            .results
            .iter()
            .map(|r| (r.title.as_str(), r.is_trusted))
            .collect();
        assert_eq!(
            trusted,
            [
                ("[A] Show - 01", true),
                ("[B] Show - 01", false),
                ("[C] Show - 01", false)
            ]
        );
        let a = &listing.results[0];
        assert_eq!(a.upload_date, "2026-08-05 09:03");
        assert_eq!((a.seeders, a.leechers, a.downloads), (12, 3, 40));
        assert_eq!(a.info_hash, "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(a.link, "https://nyaa.si/view/7");
        assert_eq!(a.torrent, "https://nyaa.si/download/7.torrent");
    }

    #[test]
    fn a_full_page_counts_as_more() {
        let full = channel(
            &(0..PAGE_SIZE)
                .map(|_| item("[A] Show - 01", "No", "No"))
                .collect::<String>(),
        );
        assert!(parse_rss_listing(&full, &SearchOptions::default()).has_next);
        let short = channel(
            &(1..PAGE_SIZE)
                .map(|_| item("[A] Show - 01", "No", "No"))
                .collect::<String>(),
        );
        assert!(!parse_rss_listing(&short, &SearchOptions::default()).has_next);
    }
}

#[cfg(test)]
mod tests {
    use super::super::enrich_results_with_group_map;
    use super::*;

    // ── sanitize_query_for_nyaa ──────────────────────────────────────────
    //
    // Boundary: a hyphen is stripped only when it sits at the start of a
    // token (start of string, immediately after whitespace, or
    // immediately after a `"`). Hyphens *inside* a token stay — they're
    // part of the word. Trailing hyphens (`Shadow-`) are also part of
    // the token and stay.

    #[test]
    fn sanitize_strips_decorative_subtitle_hyphens() {
        // The bug case: AniList's English title for Solo Leveling S2.
        let q = "Solo Leveling Season 2 -Arise from the Shadow- batch";
        assert_eq!(
            sanitize_query_for_nyaa(q),
            "Solo Leveling Season 2 Arise from the Shadow- batch"
        );
    }

    #[test]
    fn sanitize_handles_re_zero_subtitle_form() {
        // Same shape, different series — make sure the fix isn't an
        // ad-hoc Solo Leveling patch.
        let q = "Re:Zero -Starting Life in Another World-";
        assert_eq!(
            sanitize_query_for_nyaa(q),
            "Re:Zero Starting Life in Another World-"
        );
    }

    #[test]
    fn sanitize_preserves_internal_hyphens_in_release_groups() {
        // Erai-raws, X-Files, Web-DL, One-Punch — all tokens with an
        // internal hyphen should round-trip untouched. Sphinx only treats
        // a *leading* `-` as the NOT operator.
        let q = "Erai-raws Yu-Gi-Oh One-Punch Man Web-DL";
        assert_eq!(
            sanitize_query_for_nyaa(q),
            "Erai-raws Yu-Gi-Oh One-Punch Man Web-DL"
        );
    }

    #[test]
    fn sanitize_preserves_trailing_hyphens() {
        // Trailing `-` is part of the token — Sphinx doesn't treat it as
        // an operator. Decorative trailing dashes from titles like
        // `Shadow-` stay intact.
        let q = "Foo Shadow- batch";
        assert_eq!(sanitize_query_for_nyaa(q), "Foo Shadow- batch");
    }

    #[test]
    fn sanitize_collapses_runs_of_leading_hyphens() {
        // Defensive: `--foo` (Sphinx exclude double-NOT) collapses
        // entirely so we don't trip on Unicode dash variants getting
        // duplicated.
        let q = "Show --foo bar";
        assert_eq!(sanitize_query_for_nyaa(q), "Show foo bar");
    }

    #[test]
    fn sanitize_drops_token_start_hyphen_inside_quotes() {
        // The aliased exact-match form `"Solo Leveling -Arise..."` —
        // Sphinx still treats the `-` as exclusion even inside a
        // double-quoted phrase (verified live), so we strip it the
        // same way as outside quotes. Opening quote stays attached
        // because it isn't a `-`.
        let q = "\"Solo Leveling -Arise-\"";
        assert_eq!(sanitize_query_for_nyaa(q), "\"Solo Leveling Arise-\"");
    }

    #[test]
    fn sanitize_drops_query_starting_with_hyphen() {
        // Edge case: a leading `-` at the very start of the query.
        let q = "-foo bar";
        assert_eq!(sanitize_query_for_nyaa(q), "foo bar");
    }

    #[test]
    fn sanitize_leaves_episode_dash_separator_searchable() {
        // The `Show - 12` shape that `build_queries_from_aliases`
        // emits for per-episode queries collapses the standalone `-`
        // to whitespace — Nyaa tokenizes on whitespace so the search
        // semantics are unchanged.
        let q = "Show - 12";
        assert_eq!(sanitize_query_for_nyaa(q), "Show  12");
    }

    /// Minimal fixture mirroring the real Nyaa view page structure we
    /// saw for the smol Kizumonogatari megapack (`/view/1713886`). This
    /// keeps `parse_view_page` tied to the actual DOM shape rather than
    /// the assumptions the parser makes in isolation. If Nyaa ever
    /// renumbers the column layout, this test fails loudly.
    const SMOL_VIEW_FIXTURE: &str = r#"
<html><body>
<div class="panel panel-default">
  <div class="panel-heading">
    <h3 class="panel-title">
      [smol] Monogatari (Season 9) (BD 1080p 1920x816 HEVC Opus) | Kizumonogatari | Monogatari Series | Kizumonogatari: Tekketsu-hen | Kizumonogatari: Nekketsu-hen | Kizumonogatari: Reiketsu-hen
    </h3>
  </div>
  <div class="panel-body">
    <div class="row">
      <div class="col-md-1">Category:</div>
      <div class="col-md-5"><a href="/?c=1_0">Anime</a> - <a href="/?c=1_2">English-translated</a></div>
      <div class="col-md-1">Date:</div>
      <div class="col-md-5" data-timestamp="1694025140">2023-09-06 18:32 UTC</div>
    </div>
    <div class="row">
      <div class="col-md-1">Submitter:</div>
      <div class="col-md-5"><a class="text-default" href="/user/smol">smol</a></div>
      <div class="col-md-1">Seeders:</div>
      <div class="col-md-5"><span style="color: green;">51</span></div>
    </div>
    <div class="row">
      <div class="col-md-1">Information:</div>
      <div class="col-md-5"><a href="https://anidb.net/anime/8357">https://anidb.net/anime/8357</a></div>
      <div class="col-md-1">Leechers:</div>
      <div class="col-md-5"><span style="color: red;">0</span></div>
    </div>
    <div class="row">
      <div class="col-md-1">File size:</div>
      <div class="col-md-5">23.8 GiB</div>
      <div class="col-md-1">Completed:</div>
      <div class="col-md-5">2286</div>
    </div>
    <div class="row">
      <div class="col-md-offset-6 col-md-1">Info hash:</div>
      <div class="col-md-5"><kbd>0f8ee3286d768fb53ae593f10155a5077e38e893</kbd></div>
    </div>
  </div>
  <div class="panel-footer clearfix">
    <a href="/download/1713886.torrent" class="card-footer-item">Download Torrent</a>
    or
    <a href="magnet:?xt=urn:btih:0f8ee3286d768fb53ae593f10155a5077e38e893&amp;dn=smol+pack" class="card-footer-item">Magnet</a>
  </div>
</div>
</body></html>
"#;

    #[test]
    fn parse_view_page_extracts_smol_pack_metadata() {
        let opts = SearchOptions::default();
        let result = parse_view_page(SMOL_VIEW_FIXTURE, "https://nyaa.si/view/1713886", &opts)
            .expect("parser should succeed on a well-formed view page");

        assert!(
            result.title.contains("smol") && result.title.contains("Kizumonogatari"),
            "title should be scraped from the header panel, got {:?}",
            result.title
        );
        assert_eq!(result.seeders, 51);
        assert_eq!(result.leechers, 0);
        assert_eq!(result.downloads, 2286);
        assert_eq!(result.size, "23.8 GiB");
        assert!(
            result.size_bytes > 20 * 1024 * 1024 * 1024,
            "size_bytes should parse to GiB range"
        );
        assert_eq!(
            result.info_hash, "0f8ee3286d768fb53ae593f10155a5077e38e893",
            "info_hash should be extracted from the magnet link"
        );
        assert!(
            result.magnet.starts_with("magnet:?"),
            "magnet link should be captured, got {:?}",
            result.magnet
        );
        assert_eq!(result.torrent, "https://nyaa.si/download/1713886.torrent");
        assert_eq!(result.link, "https://nyaa.si/view/1713886");
        // `release_title`'s `is_batch` reads the season pack in the title.
        assert!(
            result.is_batch,
            "smol pack titled with Season N should be flagged as batch"
        );
        assert_eq!(result.resolution, "1080");
        assert_eq!(result.group, "smol");
    }

    #[test]
    fn extract_hash_lowercases_hex() {
        let magnet = "magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01&dn=thing";
        assert_eq!(
            extract_hash(magnet),
            "abcdef0123456789abcdef0123456789abcdef01"
        );
    }

    #[test]
    fn extract_hash_accepts_uppercase_prefix() {
        // Real-world magnets occasionally use `urn:BTIH:`; prior impl
        // returned "" for this and broke downstream lookups.
        let magnet = "magnet:?xt=urn:BTIH:ABCDEF0123456789ABCDEF0123456789ABCDEF01";
        assert_eq!(
            extract_hash(magnet),
            "abcdef0123456789abcdef0123456789abcdef01"
        );
    }

    /// Test-only base32 encoder used for round-trip verification of
    /// `extract_hash`'s canonicalization. RFC 4648 alphabet, no padding
    /// (20 bytes → 32 chars exactly, no padding needed).
    fn base32_encode_for_test(bytes: &[u8]) -> String {
        const ALPHA: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        let mut out = String::new();
        let mut buf: u32 = 0;
        let mut bits: u32 = 0;
        for &b in bytes {
            buf = (buf << 8) | b as u32;
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                out.push(ALPHA[((buf >> bits) & 0x1f) as usize] as char);
            }
        }
        if bits > 0 {
            out.push(ALPHA[((buf << (5 - bits)) & 0x1f) as usize] as char);
        }
        out
    }

    #[test]
    fn extract_hash_canonicalizes_base32_to_hex() {
        // Base32-encoded magnets must produce the same dedup key as
        // their hex-encoded siblings. Non-qBit clients (Deluge,
        // Transmission) normalize to hex internally — storing base32
        // would break dedupe silently. #63.
        let hex_hash = "abcdef0123456789abcdef0123456789abcdef01";
        let bytes = hex::decode(hex_hash).expect("known-good hex");
        let base32 = base32_encode_for_test(&bytes);
        assert_eq!(base32.len(), 32, "20 bytes → 32 base32 chars");
        let magnet = format!("magnet:?xt=urn:btih:{base32}&dn=thing");
        assert_eq!(extract_hash(&magnet), hex_hash);
    }

    #[test]
    fn extract_hash_base32_accepts_lowercase() {
        // RFC 4648 base32 is case-insensitive; some magnet generators
        // emit lowercase. Decoder must accept both shapes.
        let hex_hash = "abcdef0123456789abcdef0123456789abcdef01";
        let bytes = hex::decode(hex_hash).expect("known-good hex");
        let base32_lower = base32_encode_for_test(&bytes).to_ascii_lowercase();
        let magnet = format!("magnet:?xt=urn:btih:{base32_lower}&dn=thing");
        assert_eq!(extract_hash(&magnet), hex_hash);
    }

    #[test]
    fn extract_hash_base32_hex_round_trip_agree() {
        // The hex and base32 forms of the same info-hash must produce
        // identical `extract_hash` output — this is the invariant that
        // makes dedupe work across magnet encodings.
        let hex_hash = "0f8ee3286d768fb53ae593f10155a5077e38e893";
        let bytes = hex::decode(hex_hash).expect("known-good hex");
        let base32 = base32_encode_for_test(&bytes);
        let hex_magnet = format!("magnet:?xt=urn:btih:{hex_hash}&dn=thing");
        let base32_magnet = format!("magnet:?xt=urn:btih:{base32}&dn=thing");
        let uc_hex_magnet = format!(
            "magnet:?xt=urn:btih:{}&dn=thing",
            hex_hash.to_ascii_uppercase()
        );
        assert_eq!(extract_hash(&hex_magnet), hex_hash);
        assert_eq!(extract_hash(&base32_magnet), hex_hash);
        assert_eq!(extract_hash(&uc_hex_magnet), hex_hash);
    }

    #[test]
    fn extract_hash_malformed_base32_is_not_a_hash() {
        // 32-char payload that fails RFC 4648 decoding (contains '1',
        // which is not in the base32 alphabet). Not a hash, so "".
        let magnet = "magnet:?xt=urn:btih:11111111111111111111111111111111&dn=thing";
        assert_eq!(extract_hash(magnet), "");
        // Strings qBittorrent would read as "every torrent" or a list,
        // and 40 characters that aren't hex, are not hashes either.
        for bad in [
            "https://x.example/t.torrent?btih:all",
            "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd|ffeeddccbbaa00112233445566778899aabbccdd",
            "magnet:?xt=urn:btih:zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            assert_eq!(extract_hash(bad), "", "{bad}");
        }
    }

    #[test]
    fn extract_hash_no_prefix_returns_empty() {
        assert_eq!(extract_hash("https://example.com/t.torrent"), "");
        assert_eq!(extract_hash(""), "");
    }

    // ── #24 — filename-layer classification on SearchResult ──────────────

    #[test]
    fn classify_search_result_subsplease_1080p_webdl_from_filename_tokens() {
        // SubsPlease's own filename is silent on source — just "1080p",
        // no WEB/WEBDL token. Layer 1 (filename) should still surface
        // 1080p + empty source; the group-map enricher fills in Web.
        let c = classify_search_result("[SubsPlease] Frieren - 01 (1080p) [A1B2C3D4].mkv");
        assert_eq!(c.group, "SubsPlease");
        assert_eq!(c.resolution, "1080");
        // Without Layer 3 (group map), source is unknown here.
        assert!(c.source.is_empty() || c.source == "Web");
    }

    #[test]
    fn classify_search_result_bdmv_label_matches_grab_path() {
        // BDMV releases must produce `BD-1080p RAW` — the same label the
        // grab-side ClassificationResult::label() emits, so UI and DB agree.
        let c =
            classify_search_result("[smol] Monogatari S1 (BDMV 1080p x264 FLAC) [f00ba211].mkv");
        assert_eq!(c.resolution, "1080");
        assert_eq!(c.source, "BluRay");
        assert!(c.is_bdmv);
        assert_eq!(c.quality_label, "BD-1080p RAW");
    }

    #[test]
    fn classify_search_result_remux_gets_suffix() {
        let c = classify_search_result("[Tenrai-Sensei] Frieren - 01 (BD Remux 1080p).mkv");
        assert_eq!(c.source, "BluRay");
        assert!(c.is_remux);
        assert_eq!(c.quality_label, "BD-1080p Remux");
    }

    #[test]
    fn classify_search_result_web_dl_produces_full_label() {
        let c = classify_search_result("Show Name - 01 (1080p) [WEB-DL].mkv");
        assert_eq!(c.resolution, "1080");
        assert_eq!(c.source, "Web");
        // web_kind still tracks WebDl internally so CF value-3 specs
        // match releases with explicit WEB-DL tokens. The user-facing
        // label collapses WebDl and bare-WEB into "WEB" (issue #48).
        assert_eq!(c.web_kind, "WEB-DL");
        assert_eq!(c.quality_label, "WEB-1080p");
    }

    #[test]
    fn classify_search_result_empty_label_when_nothing_parses() {
        // No source, no resolution → empty label so the UI shows a dash
        // instead of a stray "Unknown" string.
        let c = classify_search_result("garbage title with no tokens");
        assert!(c.resolution.is_empty());
        assert!(c.source.is_empty());
        assert!(c.quality_label.is_empty());
    }

    #[tokio::test]
    async fn enrich_with_group_map_fills_source_for_known_group() {
        use crate::models::group_source_map;
        use crate::services::source::Source;

        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&pool).await.unwrap();
        // Seeded map already ships SubsPlease=Web; rely on that rather
        // than re-inserting here so the test also exercises the
        // real seed data round-trip.
        assert_eq!(
            group_source_map::get(&pool, "SubsPlease")
                .await
                .unwrap()
                .map(|e| e.source),
            Some(Source::Web),
        );

        let mut results = vec![SearchResult {
            match_provenance: None,
            title: "[SubsPlease] Show - 01 (1080p) [abc].mkv".to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 0,
            leechers: 0,
            downloads: 0,
            group: "SubsPlease".to_string(),
            resolution: "1080".to_string(),
            quality_label: "1080p".to_string(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: false,
            is_trusted: false,
            score: 0,
            info_hash: String::new(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        }];

        enrich_results_with_group_map(&pool, &mut results).await;

        assert_eq!(results[0].source, "Web");
        // Issue #48: the SubsPlease WebDl seed was dropped — the
        // distinction between "WEBDL" and "WEB" labels was more
        // confusing than useful and nothing in the file list said
        // the release was a stream remux vs a re-encode. The group
        // map still pins Source::Web; the label unifies to WEB.
        assert_eq!(results[0].quality_label, "WEB-1080p");
    }

    #[tokio::test]
    async fn enrich_with_group_map_does_not_overwrite_filename_source() {
        // Filename said BluRay explicitly; even if the group map would
        // claim Web, the filename's specificity wins.
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&pool).await.unwrap();

        let mut results = vec![SearchResult {
            match_provenance: None,
            title: "[SubsPlease] Show - 01 (BD 1080p) [abc].mkv".to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 0,
            leechers: 0,
            downloads: 0,
            group: "SubsPlease".to_string(),
            resolution: "1080".to_string(),
            quality_label: "BD-1080p".to_string(),
            source: "BluRay".to_string(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: false,
            is_trusted: false,
            score: 0,
            info_hash: String::new(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        }];

        enrich_results_with_group_map(&pool, &mut results).await;

        assert_eq!(results[0].source, "BluRay");
        assert_eq!(results[0].quality_label, "BD-1080p");
    }
}
