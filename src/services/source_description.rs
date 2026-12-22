//! Layer 2: Nyaa description parsing.
//!
//! Runs only when Layers 1 (filename) and 3 (group identity) are not
//! confident. Fetches `https://nyaa.si/view/{id}`, extracts the description
//! body and scans it for source metadata. Nyaa tarpits sustained scraping,
//! so live fetches are limited to one a second process-wide and results are
//! cached by `info_hash`.
//!
//! Confidence is capped at 0.85 so post-download ffprobe can still override
//! a misleading description:
//!
//! | Signal                                           | Confidence |
//! |--------------------------------------------------|------------|
//! | Explicit `Source:` / `Video Source:` line        | 0.85       |
//! | Known product name (Dragon Box, UHD BD, …)       | 0.80       |
//! | Free-text source keyword in description body    | 0.70       |
//!
//! Evidence is folded into a verdict by [`crate::services::source::aggregate`].

use std::sync::LazyLock;
use std::time::Duration;

use scraper::{Html, Selector};
use sqlx::SqlitePool;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::models::nyaa_description_cache;
use crate::services::source::{Origin, Source, SourceEvidence};

const ORIGIN: Origin = Origin::Description;

/// Minimum spacing between live Nyaa fetches.
const MIN_FETCH_INTERVAL: Duration = Duration::from_millis(1000);

/// Time of the last live description fetch. Held across the sleep in
/// [`rate_limit`], which serializes all fetches.
static LAST_FETCH: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

/// Client for description fetches. Redirects are followed only on the host
/// they started on, so a redirect can't carry the fetch off Nyaa.
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Ryokan/0.1")
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let same_host = attempt
                .previous()
                .first()
                .is_some_and(|first| first.host_str() == attempt.url().host_str());
            if same_host && attempt.previous().len() < 3 {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .expect("building the Nyaa description reqwest client should not fail")
});

/// A Nyaa listing page is ~50 KB.
const DESCRIPTION_BODY_CAP: usize = 2 << 20;

/// Classify a torrent by scraping its Nyaa description body.
///
/// `info_hash` is the cache key. `view_url` is the result's own link, read
/// only on a cache miss and only when [`nyaa_view_url`] maps it to a Nyaa
/// listing page. A cached empty string means the description was blank.
pub async fn classify_description(
    db: &SqlitePool,
    info_hash: &str,
    view_url: &str,
) -> Vec<SourceEvidence> {
    if info_hash.trim().is_empty() || view_url.trim().is_empty() {
        return Vec::new();
    }

    let cached = nyaa_description_cache::get(db, info_hash).await;
    let description_text = match cached {
        Some(text) => text,
        None => {
            let Some(page) = nyaa_view_url(view_url) else {
                // The host only: a torznab download link carries the
                // indexer's `apikey=`.
                tracing::debug!(
                    target: "ryokan::classify",
                    host = %link_host(view_url),
                    "not a Nyaa listing link; skipping description fetch"
                );
                return Vec::new();
            };
            let Some(fetched) =
                fetch_and_cache(db, info_hash, &page, crate::services::nyaa::cooling_down()).await
            else {
                return Vec::new();
            };
            fetched
        }
    };

    scan_description_for_signals(&description_text)
}

/// What a page read before says, with no request; empty when none was.
pub async fn cached_signals(db: &SqlitePool, info_hash: &str) -> Vec<SourceEvidence> {
    nyaa_description_cache::get(db, info_hash)
        .await
        .map(|text| scan_description_for_signals(&text))
        .unwrap_or_default()
}

/// Fetch the listing `page` and cache its description under `info_hash`.
/// `None`, with nothing cached, when Nyaa is cooling down after a throttle
/// (`cooling`, [`crate::services::nyaa::cooling_down`]) or the fetch failed,
/// so a throttle or error page is never cached as a blank description.
async fn fetch_and_cache(
    db: &SqlitePool,
    info_hash: &str,
    page: &str,
    cooling: Option<String>,
) -> Option<String> {
    if let Some(reason) = cooling {
        tracing::debug!(
            target: "ryokan::classify",
            reason = %reason,
            "skipping Nyaa description fetch"
        );
        return None;
    }
    match fetch_description(page).await {
        Ok(text) => {
            nyaa_description_cache::upsert(db, info_hash, &text).await;
            Some(text)
        }
        Err(err) => {
            // The page built from the link's id, not the link, whose query
            // string may carry a key.
            tracing::warn!(
                target: "ryokan::classify",
                url = %page,
                error = %err,
                "Nyaa description fetch failed"
            );
            None
        }
    }
}

/// The Nyaa listing page to read for `link`; see
/// [`crate::services::nyaa::view_page_url`].
fn nyaa_view_url(link: &str) -> Option<String> {
    crate::services::nyaa::view_page_url(link)
}

/// The host of `link`, for a log line that must not carry the link
/// itself; empty when it isn't a URL.
fn link_host(link: &str) -> String {
    reqwest::Url::parse(link.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
fn nyaa_view_url_on(base: &str, link: &str) -> Option<String> {
    crate::services::nyaa::view_page_url_on(base, link)
}

/// Fetch `view_url` (rate limited) and return the text of its
/// `#torrent-description` block. A 404 or 410 (torrent gone) is an empty
/// description. Any other non-2xx answer, or a page with no description
/// block (a challenge page), is an error.
async fn fetch_description(view_url: &str) -> Result<String, String> {
    rate_limit().await;

    let resp = HTTP_CLIENT
        .get(view_url)
        .send()
        .await
        .map_err(|e| format!("request failed: {}", e))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
        return Ok(String::new());
    }
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let body = crate::services::http_body::read_capped(resp, DESCRIPTION_BODY_CAP).await?;

    extract_description_text(&String::from_utf8_lossy(&body))
        .ok_or_else(|| "no description block on the page".to_string())
}

/// Sleep until `MIN_FETCH_INTERVAL` has passed since the previous live
/// fetch. Holding the mutex across the sleep spaces a burst out one a second.
async fn rate_limit() {
    let mut guard = LAST_FETCH.lock().await;
    if let Some(last) = *guard {
        let elapsed = last.elapsed();
        if elapsed < MIN_FETCH_INTERVAL {
            tokio::time::sleep(MIN_FETCH_INTERVAL - elapsed).await;
        }
    }
    *guard = Some(Instant::now());
}

/// The plain text of a Nyaa view page's `<div id="torrent-description">`,
/// or `None` when the page has no such block.
fn extract_description_text(html: &str) -> Option<String> {
    let document = Html::parse_document(html);
    let selector = Selector::parse("#torrent-description").ok()?;
    let node = document.select(&selector).next()?;
    // Join text nodes with newlines so the line-oriented "Source:" matcher
    // sees each logical line on its own.
    let mut out = String::new();
    for chunk in node.text() {
        let trimmed = chunk.trim_end_matches('\n');
        if trimmed.is_empty() {
            continue;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    Some(out)
}

// ─────────────────────────────────────────────────────────────────────────
// Pure scanner
// ─────────────────────────────────────────────────────────────────────────

/// Scan plain-text description content for source evidence. Pure: fetching,
/// caching and rate limiting sit above it.
///
/// Rules, applied in order:
/// 1. Scan line-by-line for `Source:`/`Video Source:` labels and map the
///    captured value to a [`Source`] enum. Emits at 0.85.
/// 2. Scan the full body for known product names (Dragon Box, UHD BD,
///    SteelBook, …) that strongly imply a physical-media source. Emits at
///    0.80.
/// 3. Scan the full body for raw source keywords (BDRip, WEB-DL, …) as a
///    fallback. Emits at 0.70.
///
/// Conflicting signals are all emitted for the aggregator to resolve. Each
/// source appears at most once, from the strongest rule that found it.
pub fn scan_description_for_signals(text: &str) -> Vec<SourceEvidence> {
    let mut evidence: Vec<SourceEvidence> = Vec::new();
    if text.trim().is_empty() {
        return evidence;
    }

    let lower = text.to_ascii_lowercase();

    // Rule 1: structured Source: lines.
    for line in lower.lines() {
        let Some((label, value)) = split_label(line) else {
            continue;
        };
        // Any label ending in "source" ("video source", "audio source", ...).
        // Audio and video are not told apart: hybrids are rare and the
        // aggregator flags a conflict for review.
        if !label.ends_with("source") {
            continue;
        }
        if let Some(src) = map_source_phrase(value) {
            push_unique(
                &mut evidence,
                SourceEvidence::new(src, 0.85, ORIGIN, format!("{}: {}", label, value.trim())),
            );
        }
    }

    // Rule 2: product names / physical releases.
    for (needle, src, detail) in PRODUCT_NAMES {
        if contains_phrase(&lower, needle) {
            push_unique(
                &mut evidence,
                SourceEvidence::new(*src, 0.80, ORIGIN, (*detail).to_string()),
            );
        }
    }

    // Rule 3: free-text keywords, only for a source no stronger rule found.
    for (needle, src) in FREE_TEXT_KEYWORDS {
        if evidence.iter().any(|e| e.source == *src) {
            continue;
        }
        if contains_phrase(&lower, needle) {
            push_unique(
                &mut evidence,
                SourceEvidence::new(*src, 0.70, ORIGIN, format!("keyword: {}", needle)),
            );
        }
    }

    evidence
}

/// Split a line on its first colon into (trimmed label, value). `None` when
/// there's no colon or the label isn't label-like (so `https://...` is
/// not read as one).
fn split_label(line: &str) -> Option<(String, &str)> {
    let (label, value) = line.split_once(':')?;
    let label_trim = label.trim();
    if label_trim.is_empty() || label_trim.len() > 32 {
        return None;
    }
    if !label_trim
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-')
    {
        return None;
    }
    Some((label_trim.to_string(), value))
}

/// Map the value of a `Source:` line (`BDMV`, `Blu-ray Disc`, `Amazon
/// WEB-DL`, `Dragon Box DVD`, ...) to a [`Source`].
fn map_source_phrase(value: &str) -> Option<Source> {
    let clean = value.trim();
    if clean.is_empty() {
        return None;
    }
    // First match wins, so the most specific fingerprints come first.
    const PHRASES: &[(&str, Source)] = &[
        ("bdmv", Source::BluRay),
        ("bd25", Source::BluRay),
        ("bd50", Source::BluRay),
        ("bd66", Source::BluRay),
        ("bd100", Source::BluRay),
        ("uhd bd", Source::BluRay),
        ("uhd bluray", Source::BluRay),
        ("uhd blu-ray", Source::BluRay),
        ("blu-ray disc", Source::BluRay),
        ("bluray disc", Source::BluRay),
        ("bdrip", Source::BluRay),
        ("bdremux", Source::BluRay),
        ("bd remux", Source::BluRay),
        ("blu-ray", Source::BluRay),
        ("bluray", Source::BluRay),
        ("remux", Source::BluRay),
        (" bd ", Source::BluRay),
        ("dragon box", Source::Dvd),
        ("r2j dvd", Source::Dvd),
        ("r2 dvd", Source::Dvd),
        ("dvdrip", Source::Dvd),
        ("dvd-rip", Source::Dvd),
        ("ld-rip", Source::Dvd), // LaserDisc -> closest bucket is DVD-era physical
        ("laserdisc", Source::Dvd),
        ("dvd", Source::Dvd),
        ("web-dl", Source::Web),
        ("webdl", Source::Web),
        ("webrip", Source::Web),
        ("amazon", Source::Web),
        ("crunchyroll", Source::Web),
        ("funimation", Source::Web),
        ("netflix", Source::Web),
        ("disney+", Source::Web),
        ("hidive", Source::Web),
        ("web", Source::Web),
        ("hdtv", Source::Hdtv),
        ("pdtv", Source::Tv),
        ("sdtv", Source::Tv),
        ("tvrip", Source::Tv),
    ];
    // Pad the value so leading/trailing " bd " fingerprints can match.
    let padded = format!(" {} ", clean);
    for (needle, src) in PHRASES {
        if padded.contains(needle) {
            return Some(*src);
        }
    }
    None
}

/// Product and physical-media names that imply a source anywhere in the body.
const PRODUCT_NAMES: &[(&str, Source, &str)] = &[
    ("dragon box", Source::Dvd, "product: Dragon Box (DVD set)"),
    ("uhd bd", Source::BluRay, "product: UHD BD"),
    ("uhd blu-ray", Source::BluRay, "product: UHD Blu-ray"),
    ("uhd bluray", Source::BluRay, "product: UHD Blu-ray"),
    ("steelbook", Source::BluRay, "product: SteelBook (BD)"),
    ("bdmv", Source::BluRay, "product: BDMV structure"),
    ("bdbox", Source::BluRay, "product: BD-Box"),
    ("bd-box", Source::BluRay, "product: BD-Box"),
];

/// Free-text fallback keywords, consulted only for a source no stronger rule
/// found.
const FREE_TEXT_KEYWORDS: &[(&str, Source)] = &[
    ("bdrip", Source::BluRay),
    ("bd-rip", Source::BluRay),
    ("bdremux", Source::BluRay),
    ("blu-ray", Source::BluRay),
    ("bluray", Source::BluRay),
    ("web-dl", Source::Web),
    ("webdl", Source::Web),
    ("webrip", Source::Web),
    ("dvdrip", Source::Dvd),
    ("dvd-rip", Source::Dvd),
    ("hdtv", Source::Hdtv),
];

/// Substring search on lowercased text. No word boundaries: the needles are
/// long enough not to occur inside ordinary words.
fn contains_phrase(haystack: &str, needle: &str) -> bool {
    !needle.is_empty() && haystack.contains(needle)
}

/// Append unless a record with the same `(source, origin)` is already there.
fn push_unique(list: &mut Vec<SourceEvidence>, item: SourceEvidence) {
    if list
        .iter()
        .any(|e| e.source == item.source && e.origin == item.origin)
    {
        return;
    }
    list.push(item);
}

// ─────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn sources_of(text: &str) -> Vec<Source> {
        scan_description_for_signals(text)
            .into_iter()
            .map(|e| e.source)
            .collect()
    }

    #[test]
    fn empty_description_emits_no_evidence() {
        assert!(scan_description_for_signals("").is_empty());
        assert!(scan_description_for_signals("   \n \t ").is_empty());
    }

    #[test]
    fn structured_source_bdmv_classifies_as_bluray() {
        let text = "\
Source: BDMV
Video: 1080p HEVC 10-bit
Audio: FLAC 2.0
Subtitles: ASS/SSA
";
        let evidence = scan_description_for_signals(text);
        assert!(evidence.iter().any(|e| e.source == Source::BluRay));
        let bd = evidence
            .iter()
            .find(|e| e.source == Source::BluRay)
            .unwrap();
        assert!((bd.confidence - 0.85).abs() < 1e-4);
    }

    #[test]
    fn structured_video_source_web_dl_classifies_as_web() {
        let text = "\
Video Source: Amazon WEB-DL
Audio Source: Amazon WEB-DL
Video Codec: H.264
";
        let evidence = scan_description_for_signals(text);
        assert!(evidence.iter().any(|e| e.source == Source::Web));
        let web = evidence.iter().find(|e| e.source == Source::Web).unwrap();
        assert!((web.confidence - 0.85).abs() < 1e-4);
    }

    #[test]
    fn structured_source_bluray_disc() {
        let text = "Source: Blu-ray Disc\nEncoder: anon\n";
        assert!(sources_of(text).contains(&Source::BluRay));
    }

    #[test]
    fn structured_source_dragon_box_dvd() {
        let text = "Source: Dragon Box DVD\nVideo: MPEG-2\n";
        let evidence = scan_description_for_signals(text);
        assert!(evidence.iter().any(|e| e.source == Source::Dvd));
    }

    #[test]
    fn product_name_dragon_box_without_label() {
        let text = "Sourced from the Dragon Box release with upscale from 480p.";
        let evidence = scan_description_for_signals(text);
        let dvd = evidence
            .iter()
            .find(|e| e.source == Source::Dvd)
            .expect("expected Dragon Box to be detected");
        assert!((dvd.confidence - 0.80).abs() < 1e-4);
    }

    #[test]
    fn product_name_uhd_bluray() {
        let text = "Encoded from the UHD Blu-ray release.";
        assert!(sources_of(text).contains(&Source::BluRay));
    }

    #[test]
    fn free_text_bdrip_falls_through_to_keyword_rule() {
        let text = "This is a BDRip with HEVC encoding from the Japanese BD.";
        let evidence = scan_description_for_signals(text);
        let bd = evidence
            .iter()
            .find(|e| e.source == Source::BluRay)
            .unwrap();
        assert!((bd.confidence - 0.70).abs() < 1e-4);
    }

    #[test]
    fn structured_rule_beats_free_text_rule() {
        // One BluRay signal, at the structured line's confidence.
        let text = "\
Source: BDMV
Notes: not a bdrip
";
        let evidence = scan_description_for_signals(text);
        let bluray: Vec<&SourceEvidence> = evidence
            .iter()
            .filter(|e| e.source == Source::BluRay)
            .collect();
        assert_eq!(bluray.len(), 1, "expected a single BluRay signal");
        assert!((bluray[0].confidence - 0.85).abs() < 1e-4);
    }

    #[test]
    fn structured_audio_and_video_source_dedup_to_single_signal() {
        let text = "\
Video Source: Blu-ray Disc
Audio Source: Blu-ray Disc
";
        let evidence = scan_description_for_signals(text);
        let bluray: Vec<_> = evidence
            .iter()
            .filter(|e| e.source == Source::BluRay)
            .collect();
        assert_eq!(bluray.len(), 1);
    }

    #[test]
    fn structured_audio_video_source_disagreement_emits_conflict() {
        // Both are emitted for the aggregator to flag as a conflict.
        let text = "\
Video Source: Blu-ray Disc
Audio Source: Amazon WEB-DL
";
        let evidence = scan_description_for_signals(text);
        assert!(evidence.iter().any(|e| e.source == Source::BluRay));
        assert!(evidence.iter().any(|e| e.source == Source::Web));
    }

    #[test]
    fn dvdrip_keyword() {
        let text = "DVDRip encoded in XviD.";
        assert!(sources_of(text).contains(&Source::Dvd));
    }

    #[test]
    fn hdtv_keyword() {
        let text = "Captured from an HDTV broadcast at 720p.";
        assert!(sources_of(text).contains(&Source::Hdtv));
    }

    #[test]
    fn unrelated_colons_are_not_mistaken_for_metadata() {
        let text = "\
See https://example.com/anime/12345 for details.
Runtime: 23:52
Episodes: 12
";
        assert!(scan_description_for_signals(text).is_empty());
    }

    #[test]
    fn duplicate_keyword_hits_dedup() {
        let text = "A BDRip. Also a BDRip. Still a BDRip. BDRip BDRip BDRip.";
        let evidence = scan_description_for_signals(text);
        let bd_count = evidence
            .iter()
            .filter(|e| e.source == Source::BluRay)
            .count();
        assert_eq!(bd_count, 1);
    }

    #[test]
    fn description_without_any_source_info_produces_no_signal() {
        let text = "\
A mini-encode of the fan-favorite episode.
Staff credits preserved. Duration: 24 minutes.
";
        assert!(scan_description_for_signals(text).is_empty());
    }

    #[test]
    fn steelbook_detected_as_bluray_product() {
        let text = "Remastered edition from the 2023 SteelBook release.";
        assert!(sources_of(text).contains(&Source::BluRay));
    }

    #[test]
    fn source_netflix_classifies_as_web() {
        let text = "Source: Netflix\nVideo: 2160p H.265\n";
        assert!(sources_of(text).contains(&Source::Web));
    }

    #[test]
    fn structured_source_bd_remux() {
        let text = "Source: BD-Remux\n";
        assert!(sources_of(text).contains(&Source::BluRay));
    }

    #[test]
    fn extract_description_pulls_only_description_div() {
        let html = r#"
<html>
<head><title>Nyaa</title></head>
<body>
<div class="panel-body">chrome stuff that should not leak</div>
<div id="torrent-description">
Source: BDMV<br>
Video: 1080p HEVC
</div>
<footer>footer stuff</footer>
</body>
</html>
"#;
        let text = extract_description_text(html).expect("a description block");
        assert!(text.contains("BDMV"));
        assert!(!text.contains("chrome stuff"));
        assert!(!text.contains("footer"));
    }

    #[test]
    fn nyaa_view_url_keeps_listing_pages_and_maps_download_links() {
        let on = |link| nyaa_view_url_on("https://nyaa.si", link);
        assert_eq!(
            on("https://nyaa.si/view/1713886").as_deref(),
            Some("https://nyaa.si/view/1713886")
        );
        assert_eq!(
            on("https://NYAA.si/view/1713886#comments").as_deref(),
            Some("https://nyaa.si/view/1713886")
        );
        assert_eq!(
            on("https://nyaa.si/download/1713886.torrent").as_deref(),
            Some("https://nyaa.si/view/1713886")
        );
        // The test seam: a wiremock base keeps its own origin.
        assert_eq!(
            nyaa_view_url_on("http://127.0.0.1:4545", "http://127.0.0.1:4545/view/9").as_deref(),
            Some("http://127.0.0.1:4545/view/9")
        );
    }

    #[test]
    fn nyaa_view_url_refuses_every_other_link() {
        for link in [
            // A torznab download URL, which carries the indexer's key.
            "http://prowlarr:9696/1/download?apikey=secret&link=abc",
            // Internal and metadata addresses a feed could name.
            "http://127.0.0.1:8080/view/1",
            "http://169.254.169.254/latest/meta-data/",
            // Nyaa look-alikes and the wrong scheme or port.
            "https://nyaa.si.evil.example/view/1",
            "https://evil.example/nyaa.si/view/1",
            "http://nyaa.si/view/1",
            "https://nyaa.si:8443/view/1",
            // Nyaa, but not a listing page.
            "https://nyaa.si/view/1/edit",
            "https://nyaa.si/view/",
            "https://nyaa.si/?q=x",
            "https://nyaa.si/download/1.torrent.exe",
            // SeaDex leaves relative and non-URL strings here.
            "/torrents.php?id=1",
            "Chihiro",
            "",
        ] {
            assert_eq!(nyaa_view_url_on("https://nyaa.si", link), None, "{link}");
        }
    }

    #[tokio::test]
    async fn only_an_answer_about_the_torrent_is_cached() {
        // A 429, a 503 or a challenge page is not cached. Only the
        // description, or "gone" (404 / 410) as blank, is.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let answers = [
            (ResponseTemplate::new(429), None),
            (ResponseTemplate::new(503), None),
            (
                ResponseTemplate::new(200)
                    .set_body_string("<html><body>Checking your browser</body></html>"),
                None,
            ),
            (ResponseTemplate::new(404), Some("")),
            (
                ResponseTemplate::new(200).set_body_string(
                    r#"<html><body><div id="torrent-description">Source: BDMV</div></body></html>"#,
                ),
                Some("Source: BDMV\n"),
            ),
        ];
        let db = crate::test_support::in_memory_pool().await;
        for (n, (answer, expected)) in answers.into_iter().enumerate() {
            Mock::given(method("GET"))
                .and(path(format!("/view/{n}")))
                .respond_with(answer)
                .expect(1)
                .mount(&server)
                .await;
            let hash = format!("{n:040}");
            let page = format!("{}/view/{n}", server.uri());
            let got = fetch_and_cache(&db, &hash, &page, None).await;
            assert_eq!(got.as_deref(), expected, "answer {n}");
            assert_eq!(
                nyaa_description_cache::get(&db, &hash).await.as_deref(),
                expected,
                "answer {n}"
            );
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn nothing_is_fetched_or_cached_while_nyaa_cools_down() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"<div id="torrent-description">Source: BDMV</div>"#),
            )
            .expect(0)
            .mount(&server)
            .await;
        let db = crate::test_support::in_memory_pool().await;
        let hash = "c".repeat(40);
        let got = fetch_and_cache(
            &db,
            &hash,
            &format!("{}/view/1", server.uri()),
            Some("Nyaa cooling down after HTTP 429, searches resume in 60 s".to_string()),
        )
        .await;
        assert_eq!(got, None);
        assert_eq!(nyaa_description_cache::get(&db, &hash).await, None);
        server.verify().await;
    }

    #[test]
    fn a_refused_link_is_logged_by_host_alone() {
        assert_eq!(
            link_host("http://prowlarr:9696/1/download?apikey=secret&link=abc"),
            "prowlarr"
        );
        assert_eq!(link_host("Chihiro"), "");
    }
}
