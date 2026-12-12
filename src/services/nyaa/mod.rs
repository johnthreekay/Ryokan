use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::Semaphore;

const NYAA_BASE_DEFAULT: &str = "https://nyaa.si";

/// Nyaa scrape origin, with a `RYOKAN_NYAA_API_BASE` override the same
/// shape as `RYOKAN_ANILIST_API_BASE` / `JIKAN_API_BASE`. Re-read on
/// every call rather than cached so wiremock fixtures can flip it
/// per-fixture without process restart; the env-var lookup is
/// sub-microsecond and dwarfed by the network round-trip that follows.
///
/// Production should leave this unset. Test-only — keeps Nyaa as the
/// "protected hot path" CLAUDE.md flags by adding a seam at the URL
/// builder rather than refactoring Nyaa into a generic Indexer trait.
pub(super) fn nyaa_base() -> String {
    std::env::var("RYOKAN_NYAA_API_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| NYAA_BASE_DEFAULT.to_string())
}

/// Process-global `reqwest::Client` for Nyaa search requests. A fresh
/// `Client` per search throws away keep-alive connections and forces a
/// new TLS handshake every call — Nyaa gets hit many times a minute
/// between RSS sync, auto-search, upgrade sweeps, and interactive
/// search, and the per-request client was needless overhead. A 30-second
/// per-call timeout caps the damage from a single hung connection so
/// the outer RSS/upgrade-search timeouts aren't the only backstop.
/// Redirects are followed only within the host they started on, and
/// bodies are read through `http_body::read_capped`: SeaDex hands this
/// client view-page URLs, and Nyaa itself is a third party.
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Ryokan/0.1")
        .timeout(Duration::from_secs(30))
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
        .expect("building the Nyaa search reqwest client should not fail")
});

/// A Nyaa search results page is ~100 KB, a listing page ~50 KB.
const SEARCH_BODY_CAP: usize = 4 << 20;
const VIEW_BODY_CAP: usize = 2 << 20;

/// The Nyaa listing page (`<nyaa base>/view/<id>`) for `link`, or `None`
/// when `link` is not one. Accepts the page itself, `/torrent/<id>`, and
/// `/download/<id>.torrent` (the Nyaa RSS `<link>`). Links come from
/// search results, feeds, indexers and SeaDex, and fetching one that
/// merely contained `nyaa.si/view/` (`https://evil.example/?nyaa.si/view/1`)
/// let a third party point Ryokan at any address on its network. Only
/// the Nyaa origin (`RYOKAN_NYAA_API_BASE` in tests) passes.
pub(crate) fn view_page_url(link: &str) -> Option<String> {
    view_page_url_on(&nyaa_base(), link)
}

pub(crate) fn view_page_url_on(base: &str, link: &str) -> Option<String> {
    let base = reqwest::Url::parse(base).ok()?;
    let url = reqwest::Url::parse(link.trim()).ok()?;
    let same_origin = url.scheme() == base.scheme()
        && url.host_str() == base.host_str()
        && url.port_or_known_default() == base.port_or_known_default();
    if !same_origin {
        return None;
    }
    let path = url.path();
    let id = path
        .strip_prefix("/view/")
        .or_else(|| path.strip_prefix("/torrent/"))
        .or_else(|| {
            path.strip_prefix("/download/")
                .and_then(|rest| rest.strip_suffix(".torrent"))
        })?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("{}/view/{id}", base.as_str().trim_end_matches('/')))
}

/// Process-global concurrency cap for outbound Nyaa HTTP requests. Every
/// `search` / `fetch_view_page` call must acquire a permit before firing
/// its request, so the total in-flight count across the entire process
/// never exceeds `NYAA_MAX_CONCURRENCY` regardless of how many
/// auto-search / RSS-sync / upgrade-sweep callers are running
/// concurrently. Two permits is the sweet spot — one is no-gain vs.
/// today's sequential behavior, and anything ≥ 5 has tripped
/// Cloudflare on nyaa.si in past reports. Two roughly doubles
/// single-search throughput while staying well under every known
/// rate-limit anecdote.
///
/// The permit is acquired INSIDE `search` / `fetch_view_page` rather
/// than at the caller site so every outbound request goes through it,
/// including the description-body fetcher in `source_description` and
/// the SeaDex-view-URL fetcher. A caller-side semaphore would be easy
/// to forget on a new code path; here it's unmissable.
pub const NYAA_MAX_CONCURRENCY: usize = 2;
static NYAA_CONCURRENCY: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(NYAA_MAX_CONCURRENCY));

/// Buffer size for callers running queries through
/// `futures_util::stream::buffer_unordered`. Set to 4× the semaphore's
/// permit count so that whenever a permit frees, a future is already
/// polling and ready to grab it — pure pipelining, no effect on peak
/// outbound concurrency because the semaphore is the hard cap.
pub const NYAA_BUFFER: usize = NYAA_MAX_CONCURRENCY * 4;

mod scraper;

use scraper::{parse_listing, parse_view_page, sanitize_query_for_nyaa};

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SearchResult {
    pub title: String,
    pub link: String,
    pub magnet: String,
    pub torrent: String,
    pub size: String,
    pub size_bytes: i64,
    pub seeders: i32,
    pub leechers: i32,
    pub downloads: i32,
    /// Release group (`release_title::release_fields`). Kept as `String` for backward-
    /// compat with the old ad-hoc bracket parse; empty string means "no
    /// group detected."
    pub group: String,
    /// Resolution as a bare digit string ("1080", "720", …) or empty. Kept
    /// for UI callers that render just the resolution tag; richer callers
    /// should use `quality_label` which encodes source+resolution+sub-tier.
    pub resolution: String,
    /// Pre-computed Sonarr-parity label (`WEB-1080p`, `BD-1080p Remux`,
    /// etc.) produced from the same [`crate::services::source::ClassificationResult::label`]
    /// logic as the grab-side pipeline, so the value the user sees in
    /// interactive search equals the value persisted once grabbed.
    /// Empty when neither source nor resolution was determined.
    pub quality_label: String,
    /// Source enum as a string (`"Web"`, `"BluRay"`, …) or empty when
    /// unknown. Mirrors `Source::as_str()` exactly.
    pub source: String,
    /// Web sub-variant (`"WEB-DL"`, `"WEBRip"`, or empty for Unknown).
    /// Only meaningful when `source == "Web"`.
    pub web_kind: String,
    pub is_remux: bool,
    pub is_bdmv: bool,
    pub is_batch: bool,
    pub is_trusted: bool,
    pub score: i32,
    pub info_hash: String,
    /// v1.3.0 — per-component breakdown of the base score (what rules
    /// fired, with what delta and a human-readable detail). Populated
    /// by the search scraper alongside `score` so the UI can render a
    /// "why this score" expansion on search results. Note this covers
    /// only the base scoring rules; Custom Format contributions are
    /// tracked separately at the auto-search site.
    #[serde(default)]
    pub score_breakdown: Vec<crate::services::scoring::ScoreComponent>,
    /// v1.3.0 — upload date as Nyaa renders it in the table ("YYYY-
    /// MM-DD HH:MM" UTC). Empty string when the column couldn't be
    /// parsed (e.g. for releases fetched via the view page rather
    /// than the listing). Surfaced to the UI so the search-results
    /// table matches Nyaa's own listing shape.
    #[serde(default)]
    pub upload_date: String,
    /// Issue #28 — FK to `indexers.id` of the indexer that
    /// surfaced this release. `None` for Nyaa-direct results (the
    /// existing behavior; Nyaa stays out-of-band per plan
    /// decision #1). `Some(id)` for results from a torznab/newznab
    /// indexer fan-out, set in [`crate::services::indexers::Release::into_search_result`].
    /// Propagates to `grabbed_torrents.indexer_id` at grab time so
    /// the upgrade sweep can apply per-indexer rules retroactively.
    /// Default-skipped on serialize so existing JSON consumers don't
    /// break and Nyaa-only flows don't add noise to API responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexer_id: Option<i64>,
    /// Display name of the indexer that surfaced this release. Empty
    /// for Nyaa-direct results — the interactive-search UI renders
    /// "Nyaa" as the fallback so the column is never blank. Sourced
    /// from `Release.indexer_name` for torznab/newznab fan-out
    /// results. Kept distinct from `indexer_id` because the UI needs
    /// the name without an extra round-trip to /api/indexers, and
    /// because the name survives indexer-row deletion (the FK
    /// becomes dangling but the historical name stays meaningful in
    /// grab-history records that join on the search payload).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub indexer_name: String,
    /// How this release's title matched the series (which alias,
    /// verbatim or fuzzy, which search phase). Stamped by the auto-search
    /// collectors when the candidate passes the title gate; `None` for
    /// manual-search results and for JSON written before the field
    /// existed. Scoring turns it into the "Title match confidence" line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_provenance: Option<crate::services::auto_search::MatchProvenance>,
}

impl SearchResult {
    /// `link` for an `href`; see [`crate::services::html::safe_href`].
    pub fn safe_link(&self) -> &str {
        crate::services::html::safe_href(&self.link)
    }

    /// `upload_date` trimmed to just the date portion ("YYYY-MM-DD").
    /// Nyaa publishes timestamps as `YYYY-MM-DD HH:MM` UTC; the search
    /// page renders only the date in the cell with the full UTC
    /// datetime on hover (`partials/search/rows.html`, which renders
    /// every page of results; no script touches the cell).
    /// Falls back to the full string when shorter than 10 chars
    /// (defensive — a malformed cell still shows something readable).
    pub fn upload_date_short(&self) -> &str {
        if self.upload_date.len() >= 10 && self.upload_date.is_char_boundary(10) {
            &self.upload_date[..10]
        } else {
            &self.upload_date
        }
    }

    /// The source as a short tag for a results row: "BD", "WEB", "DVD",
    /// "TV", with a remux or a disc image said so. Empty when the name
    /// does not give the source away.
    pub fn source_tag(&self) -> &'static str {
        match self.source.as_str() {
            "BluRay" if self.is_bdmv => "BDMV",
            "BluRay" if self.is_remux => "BD Remux",
            "BluRay" => "BD",
            "Web" => "WEB",
            "DVD" => "DVD",
            "HDTV" => "HDTV",
            "TV" => "TV",
            _ => "",
        }
    }
}

#[derive(Clone)]
pub struct SearchOptions {
    pub query: String,
    pub category: String,
    pub filter: String,
    pub user: String,
    pub preferred_groups: Vec<String>,
    pub preferred_resolution: String,
    pub prefer_subs: bool,
    /// Score a newer release revision (`v2`, PROPER, REPACK) above the
    /// plain release. Off under the `do_not_prefer` proper policy.
    pub prefer_revisions: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            category: "1_0".to_string(), // Anime - All
            filter: "0".to_string(),
            user: String::new(),
            preferred_groups: Vec::new(),
            preferred_resolution: "1080".to_string(),
            prefer_subs: true,
            prefer_revisions: true,
        }
    }
}

/// Result of a paginated search.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SearchResponse {
    pub results: Vec<SearchResult>,
    pub page: i32,
    pub has_next: bool,
    /// How many results the whole search has, when Nyaa's page says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i32>,
}

/// Nyaa lists 75 results to a page.
pub const PAGE_SIZE: i32 = 75;

/// A column Nyaa can sort a search by. It sorts the whole result set
/// before cutting it into pages, so this decides which releases a
/// page holds, which sorting the rows of one page cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListingSort {
    /// The upload date: Nyaa's own default, newest first.
    #[default]
    Date,
    Seeders,
    Leechers,
    Downloads,
    Size,
}

impl ListingSort {
    /// Nyaa's `s=` value. The date is `id`: ids go up with time.
    fn param(self) -> &'static str {
        match self {
            ListingSort::Date => "id",
            ListingSort::Seeders => "seeders",
            ListingSort::Leechers => "leechers",
            ListingSort::Downloads => "downloads",
            ListingSort::Size => "size",
        }
    }
}

/// The order of one search's results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ListingOrder {
    pub sort: ListingSort,
    /// Smallest or oldest first. Nyaa's default is the other way.
    pub ascending: bool,
    /// Sort the page's rows by Ryokan's score once they are read. Off,
    /// they stay in the order Nyaa listed them.
    pub by_score: bool,
}

impl ListingOrder {
    /// What [`search`] uses: Nyaa's newest results, best score first.
    pub const BEST_SCORE: ListingOrder = ListingOrder {
        sort: ListingSort::Date,
        ascending: false,
        by_score: true,
    };
}

/// The most recent failed [`search`] and when it failed. The search
/// collectors run dozens of queries per target and keep only the hits
/// (`Err(_) => continue`), so a caller left with nothing asks
/// [`search_failure_since`] whether that was "no release" or "Nyaa did
/// not answer". Never cleared: a reader compares the time.
static LAST_SEARCH_FAILURE: LazyLock<std::sync::Mutex<Option<(std::time::Instant, String)>>> =
    LazyLock::new(|| std::sync::Mutex::new(None));

/// The error of a Nyaa search that failed at or after `since`, when
/// there was one. Process-wide, so a search another request started in
/// the same moments counts too; a caller reads it only to explain an
/// empty result, and with Nyaa failing next door "could not be
/// searched" is the truer account of an empty list.
pub fn search_failure_since(since: std::time::Instant) -> Option<String> {
    LAST_SEARCH_FAILURE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(at, _)| *at >= since)
        .map(|(_, error)| error.clone())
}

/// Search Nyaa by scraping the HTML results page: the newest results,
/// best score first.
pub async fn search(opts: &SearchOptions, page: i32) -> Result<SearchResponse, String> {
    search_ordered(opts, page, ListingOrder::BEST_SCORE).await
}

/// [`search`] with the order chosen: the Search page's Sort list.
pub async fn search_ordered(
    opts: &SearchOptions,
    page: i32,
    order: ListingOrder,
) -> Result<SearchResponse, String> {
    let outcome = search_inner(opts, page, order).await;
    if let Err(error) = &outcome {
        *LAST_SEARCH_FAILURE.lock().unwrap() = Some((std::time::Instant::now(), error.clone()));
    }
    outcome
}

/// The search a query amounts to at Nyaa: sanitized as [`search`] sends
/// it, whitespace collapsed and lower-cased (Nyaa's search ignores case).
/// Two queries with the same key ask Nyaa the same question, so the
/// collectors send only one of them (`Show - 05` and `Show 05`).
pub fn query_key(query: &str) -> String {
    sanitize_query_for_nyaa(query)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Whether Nyaa is sent `query` exactly as written: no `-` to drop and
/// no run of spaces. Of two queries with one [`query_key`], this is the
/// one to send, so the address reads the way it was built.
pub fn sent_as_written(query: &str) -> bool {
    sanitize_query_for_nyaa(query) == query
        && query.split_whitespace().collect::<Vec<_>>().join(" ") == query
}

/// The address of one results page. Nyaa's own order (newest first)
/// is asked for by leaving `s` and `o` out, so every search that does
/// not choose an order sends the address it always has.
fn search_url(base: &str, opts: &SearchOptions, page: i32, order: ListingOrder) -> String {
    let query = urlencoding::encode(&sanitize_query_for_nyaa(&opts.query)).into_owned();
    let path = if opts.user.is_empty() {
        "/".to_string()
    } else {
        format!("/user/{}", urlencoding::encode(&opts.user))
    };
    let mut url = format!(
        "{base}{path}?f={}&c={}&q={query}&p={page}",
        opts.filter, opts.category
    );
    if order.sort != ListingSort::Date || order.ascending {
        url.push_str(&format!(
            "&s={}&o={}",
            order.sort.param(),
            if order.ascending { "asc" } else { "desc" }
        ));
    }
    url
}

async fn search_inner(
    opts: &SearchOptions,
    page: i32,
    order: ListingOrder,
) -> Result<SearchResponse, String> {
    let url = search_url(&nyaa_base(), opts, page, order);

    let _permit = NYAA_CONCURRENCY
        .acquire()
        .await
        .expect("nyaa semaphore should never be closed");
    let resp = HTTP_CLIENT
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Nyaa request failed: {}", e.without_url()))?;
    // An error page (5xx, a 429, a block page) holds no result rows.
    // Parsed like a results page it read as "nothing found", which is
    // what every caller then told the user.
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("Nyaa request failed: HTTP {status}"));
    }
    let body = crate::services::http_body::read_capped(resp, SEARCH_BODY_CAP).await?;
    let html = String::from_utf8_lossy(&body);

    let mut listing = parse_listing(&html, opts);
    if order.by_score {
        listing.results.sort_by_key(|r| std::cmp::Reverse(r.score));
    }
    Ok(SearchResponse {
        results: listing.results,
        page,
        has_next: listing.has_next,
        total: listing.total,
    })
}

/// Enrich already-parsed search results with Layer 3 (group identity
/// table) signals. Walks each result whose filename classifier didn't
/// produce a source, looks up the group in `group_source_map`, and fills
/// in `source` / `quality_label` when the group is known.
///
/// No-op for results that already have a filename-derived source — the
/// filename is more specific than the group map (e.g. a SubsPlease
/// release explicitly tagged "BluRay" remains BluRay, even though the
/// group map says SubsPlease == Web).
pub async fn enrich_results_with_group_map(db: &sqlx::SqlitePool, results: &mut [SearchResult]) {
    use crate::services::source::{Resolution, Source};
    use crate::services::source_groups::classify_group;

    // Small per-batch cache so we only hit the DB once per unique group
    // across a typical 75-row result page.
    let mut seen: std::collections::HashMap<
        String,
        Option<(Source, crate::services::source::WebKind)>,
    > = std::collections::HashMap::new();

    for r in results.iter_mut() {
        if !r.source.is_empty() || r.group.is_empty() {
            continue;
        }
        let group_key = r.group.to_ascii_lowercase();
        let group_hint = if let Some(cached) = seen.get(&group_key) {
            *cached
        } else {
            let looked_up = classify_group(db, &r.group)
                .await
                .map(|cls| (cls.evidence.source, cls.web_kind));
            seen.insert(group_key, looked_up);
            looked_up
        };

        if let Some((src, web_kind)) = group_hint {
            r.source = src.as_str().to_string();
            // Rebuild quality_label now that source is known. Resolution
            // string is bare digits ("1080"); translate back into the
            // Resolution enum for label formatting.
            let res_enum = if r.resolution.is_empty() {
                Resolution::Unknown
            } else {
                Resolution::from_str(&format!("{}p", r.resolution))
            };
            // Web releases unify the WebDl and bare-WEB sub-tiers into
            // a single "WEB" label (issue #48) — matches
            // `ClassificationResult::label()`. WebRip stays distinct
            // because it's the lower-quality sub-tier power users want
            // to spot.
            let source_label = match src {
                Source::Web => match web_kind {
                    crate::services::source::WebKind::WebRip => "WEBRip".to_string(),
                    crate::services::source::WebKind::Unknown
                    | crate::services::source::WebKind::WebDl => "WEB".to_string(),
                },
                Source::BluRay => "BD".to_string(),
                other => other.as_str().to_string(),
            };
            r.quality_label = match (source_label.as_str(), res_enum) {
                ("", Resolution::Unknown) => String::new(),
                (s, Resolution::Unknown) => s.to_string(),
                ("", r) => r.as_str().to_string(),
                (s, r) => format!("{}-{}", s, r.as_str()),
            };
        }
    }
}

/// Extract the 40-char lowercase-hex info-hash from a magnet URI.
/// Returns an empty string when the magnet doesn't carry a `btih:`
/// URN. Handles both the 40-char hex form and the 32-char
/// base32-encoded form — the latter gets canonicalized to hex so
/// every downstream comparison (SeaDex hash set membership,
/// `grabbed_torrents.info_hash` uniqueness) can assume a single
/// representation. BTIH URN matching is case-insensitive.
pub(crate) fn extract_hash(magnet: &str) -> String {
    // BTIH URN is case-insensitive (`urn:btih:` and `urn:BTIH:` both
    // occur in the wild) — match on the lowercased copy.
    //
    // 40-char hex hashes: lowercase them, done.
    //
    // 32-char base32 hashes (RFC 4648 alphabet A-Z + 2-7,
    // case-insensitive per the RFC): decode to the 20 raw bytes of
    // the info-hash and re-emit as lowercase hex. We canonicalize at
    // the source so `grabbed_torrents.hash` — Ryokan's dedup key — is
    // one shape regardless of the magnet's encoding. Non-qBit clients
    // (Deluge, Transmission) normalize hashes to lowercase hex
    // internally; leaving a base32 string in the DB would mean our
    // stored hash didn't match the client's reported hash, silently
    // breaking dedup the first time a base32 magnet landed under a
    // non-qBit client. See #63.
    let lower = magnet.to_ascii_lowercase();
    let Some(pos) = lower.find("btih:") else {
        return String::new();
    };
    let payload = &magnet[pos + 5..];
    let end = payload.find('&').unwrap_or(payload.len());
    let hash = &payload[..end];

    // Anything that isn't a real hash comes back "" ("no hash"). This
    // used to lowercase and return whatever followed `btih:`, so a feed
    // link like `...?btih:all` stored the hash `all`, which qBittorrent
    // reads as every torrent (see `download_client::normalize_info_hash`).
    match hash.len() {
        32 => base32_decode_infohash(hash)
            .map(hex::encode)
            .unwrap_or_default(),
        _ => crate::services::download_client::normalize_info_hash(hash).unwrap_or_default(),
    }
}

/// Decode a 32-char RFC 4648 base32 info-hash to 20 raw bytes.
/// Case-insensitive (accepts both `ABCDEF…` and `abcdef…`). Returns
/// None for any input that isn't exactly 32 chars of A-Z/a-z/2-7.
pub(crate) fn base32_decode_infohash(s: &str) -> Option<[u8; 20]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 20];
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut i = 0;
    for c in s.bytes() {
        let v: u32 = match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a') as u32,
            b'2'..=b'7' => (c - b'2') as u32 + 26,
            _ => return None,
        };
        buf = (buf << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out[i] = ((buf >> bits) & 0xff) as u8;
            i += 1;
        }
    }
    // 32 chars × 5 bits = 160 bits = 20 bytes exactly, no residual.
    debug_assert_eq!(bits, 0);
    debug_assert_eq!(i, 20);
    Some(out)
}

pub async fn fetch_view_result(
    view_url: &str,
    opts: &SearchOptions,
) -> Result<SearchResult, String> {
    let _permit = NYAA_CONCURRENCY
        .acquire()
        .await
        .expect("nyaa semaphore should never be closed");
    let page = view_page_url(view_url).ok_or("not a Nyaa listing page")?;
    let resp = HTTP_CLIENT
        .get(&page)
        .send()
        .await
        .map_err(|e| format!("Nyaa view fetch failed: {}", e.without_url()))?;
    let body = crate::services::http_body::read_capped(resp, VIEW_BODY_CAP).await?;
    let html = String::from_utf8_lossy(&body);

    parse_view_page(&html, view_url, opts).ok_or_else(|| "Nyaa view page parse failed".to_string())
}

#[cfg(test)]
mod order_tests {
    //! The address a search asks Nyaa for.
    use super::*;

    fn opts(query: &str, user: &str) -> SearchOptions {
        SearchOptions {
            query: query.to_string(),
            user: user.to_string(),
            ..SearchOptions::default()
        }
    }

    #[test]
    fn nyaa_s_own_order_sends_the_address_it_always_has() {
        // No `s` and no `o`: every automatic search, and the Search
        // page's Best score and Upload date.
        for order in [ListingOrder::BEST_SCORE, ListingOrder::default()] {
            assert_eq!(
                search_url("https://nyaa.si", &opts("frieren", ""), 2, order),
                "https://nyaa.si/?f=0&c=1_0&q=frieren&p=2"
            );
        }
    }

    #[test]
    fn a_chosen_order_names_its_column_and_direction() {
        let url = |sort, ascending| {
            search_url(
                "https://nyaa.si",
                &opts("frieren", ""),
                1,
                ListingOrder {
                    sort,
                    ascending,
                    by_score: false,
                },
            )
        };
        assert!(url(ListingSort::Seeders, false).ends_with("&p=1&s=seeders&o=desc"));
        assert!(url(ListingSort::Size, true).ends_with("&p=1&s=size&o=asc"));
        assert!(url(ListingSort::Downloads, false).ends_with("&s=downloads&o=desc"));
        assert!(url(ListingSort::Leechers, false).ends_with("&s=leechers&o=desc"));
        // Oldest first is an order too: the date, turned around.
        assert!(url(ListingSort::Date, true).ends_with("&p=1&s=id&o=asc"));
    }

    #[test]
    fn an_uploader_s_releases_are_searched_on_their_page() {
        assert_eq!(
            search_url(
                "https://nyaa.si",
                &opts("frieren", "Subs Please"),
                1,
                ListingOrder {
                    sort: ListingSort::Seeders,
                    ascending: false,
                    by_score: false,
                },
            ),
            "https://nyaa.si/user/Subs%20Please?f=0&c=1_0&q=frieren&p=1&s=seeders&o=desc"
        );
    }
}
