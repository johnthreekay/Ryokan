//! Wiremock coverage for `services::auto_search::find_all_for_target`.
//! The audit's largest single mutant cluster (~85 missed) lives in this
//! function's branching logic — alias matching, sibling rejection,
//! season filtering, SeaDex bypass, and the multi-phase query sweep.
//! All of that runs through `nyaa::search` (the HTML page, which a
//! person's searches read) or `nyaa::search_rss` (the RSS form, which the
//! automatic ones read) against `RYOKAN_NYAA_API_BASE`, the env-var seam
//! added in commit `c836649`.
//!
//! Each test stands up a minimal Nyaa-shaped wiremock and asserts the
//! resulting `Vec<SearchResult>` matches the expected shape. Mirrors the
//! `metadata_sync_e2e.rs` ENV_LOCK pattern so within-binary tests don't
//! race on the process-wide env var; cross-binary isolation is handled
//! by nextest's process-per-test default.

use ryokan::AppState;
use ryokan::models::config::Config;
use ryokan::services::anilist::AnimeDetail;
use ryokan::services::auto_search::{SearchTarget, find_all_for_target};
use ryokan::services::nyaa::Asked;
use ryokan::test_support::{build_test_app_state, in_memory_pool};
use std::sync::LazyLock;
use tokio::sync::Mutex;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serialize within-binary tests on the RYOKAN_NYAA_API_BASE write so
/// tokio's parallel scheduler can't race two tests on the same env var.
/// Other test binaries get their own process under nextest, so cross-
/// binary leakage is impossible.
static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

// ─── Nyaa fixture builders ───────────────────────────────────────

/// Produce the RSS form of a Nyaa search (`?page=rss`) wrapping the
/// given items, in Nyaa's shape: the channel has a title of its own,
/// which is not a release. Fewer than 75 items → has_next stays false.
fn nyaa_results_page(items_xml: &str) -> String {
    format!(
        r#"<rss xmlns:atom="http://www.w3.org/2005/Atom" xmlns:nyaa="https://nyaa.si/xmlns/nyaa" version="2.0">
<channel>
<title>Nyaa - Torrent File RSS</title>
<description>RSS Feed</description>
<link>https://nyaa.si/</link>
{items_xml}
</channel>
</rss>"#
    )
}

/// One Nyaa RSS item with the fields the parser reads: the title, the
/// `.torrent` (`link`), the `/view/` page (`guid`), the upload time,
/// peers, downloads, the info hash, size and the trusted and remake
/// flags.
///
/// `info_hash` is the 40-char hex string Nyaa prints; the parser builds
/// the magnet from it, and its hash is the candidate's dedup key.
fn nyaa_row(info_hash: &str, view_id: u64, title: &str, size: &str, seeders: i32) -> String {
    let title = title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<item>
  <title>{title}</title>
  <link>https://nyaa.si/download/{view_id}.torrent</link>
  <guid isPermaLink="true">https://nyaa.si/view/{view_id}</guid>
  <pubDate>Mon, 01 Apr 2024 12:00:00 -0000</pubDate>
  <nyaa:seeders>{seeders}</nyaa:seeders>
  <nyaa:leechers>0</nyaa:leechers>
  <nyaa:downloads>100</nyaa:downloads>
  <nyaa:infoHash>{info_hash}</nyaa:infoHash>
  <nyaa:categoryId>1_2</nyaa:categoryId>
  <nyaa:size>{size}</nyaa:size>
  <nyaa:trusted>No</nyaa:trusted>
  <nyaa:remake>No</nyaa:remake>
</item>
"#
    )
}

/// The HTML results page listing the items of `rss` (a page from
/// `nyaa_results_page`): the table the scraper reads, eight `<td>` cells
/// a row (category, name, links, size, date, seeders, leechers,
/// downloads). A person's searches read this page, the automatic ones
/// the RSS form.
fn html_results_page(rss: &str) -> String {
    let field = |item: &str, open: &str, close: &str| -> String {
        item.split_once(open)
            .and_then(|(_, rest)| rest.split_once(close))
            .map(|(value, _)| value.to_string())
            .unwrap_or_default()
    };
    let rows: String = rss
        .split("<item>")
        .skip(1)
        .map(|item| {
            let title = field(item, "<title>", "</title>");
            let view_id = field(item, "/view/", "</guid>");
            let hash = field(item, "<nyaa:infoHash>", "</nyaa:infoHash>");
            let size = field(item, "<nyaa:size>", "</nyaa:size>");
            let seeders = field(item, "<nyaa:seeders>", "</nyaa:seeders>");
            let leechers = field(item, "<nyaa:leechers>", "</nyaa:leechers>");
            let downloads = field(item, "<nyaa:downloads>", "</nyaa:downloads>");
            format!(
                r#"    <tr>
      <td><a href="/c/1_2"></a></td>
      <td><a href="/view/{view_id}">{title}</a></td>
      <td>
        <a href="/download/{view_id}.torrent"></a>
        <a href="magnet:?xt=urn:btih:{hash}&amp;dn={title}"></a>
      </td>
      <td>{size}</td>
      <td>2024-04-01 12:00</td>
      <td>{seeders}</td>
      <td>{leechers}</td>
      <td>{downloads}</td>
    </tr>
"#
            )
        })
        .collect();
    format!(
        r#"<!DOCTYPE html>
<html><body>
<table class="torrent-list">
  <tbody>
{rows}  </tbody>
</table>
</body></html>"#
    )
}

/// Whether `request` asks for the RSS form of a search (`?page=rss`).
fn asks_for_rss(request: &wiremock::Request) -> bool {
    request
        .url
        .query_pairs()
        .any(|(key, value)| key == "page" && value == "rss")
}

/// Nyaa's answer listing the items of an RSS page, in the form the
/// search asked for: the RSS form for the automatic searches, the HTML
/// page for a person's.
struct Listing(String);

impl wiremock::Respond for Listing {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_string(if asks_for_rss(request) {
            self.0.clone()
        } else {
            html_results_page(&self.0)
        })
    }
}

// ─── AppState / fixture builders ─────────────────────────────────

fn detail_for(id: i64, romaji: &str) -> AnimeDetail {
    AnimeDetail {
        is_adult: false,
        id,
        id_mal: None,
        title_romaji: romaji.into(),
        title_english: romaji.into(),
        title_native: romaji.into(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: "Finished".into(),
        episodes: Some(12),
        duration: Some(24),
        season: String::new(),
        season_year: Some(2024),
        end_year: Some(2024),
        description: String::new(),
        genres: vec![],
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: vec![],
        streaming_episodes: vec![],
        relations: vec![],
    }
}

fn default_config() -> Config {
    Config {
        preferred_resolution: "1080".into(),
        preferred_source: "web".into(),
        cutoff_resolution: "720".into(),
        cutoff_source: "web".into(),
        allow_non_english: false,
        finished_series_quality: "same_as_airing".into(),
        title_language: "english".into(),
        ..Config::default()
    }
}

/// Build the AppState scaffolding `find_all_for_target` reads from.
/// No download client (the function doesn't dispatch grabs); empty
/// indexers (Nyaa is the only source under test); empty CFs.
async fn build_state() -> AppState {
    let db = in_memory_pool().await;
    build_test_app_state(db, None)
}

/// Set the Nyaa env-var seam to point at the wiremock server. Call
/// inside a `let _gate = ENV_LOCK.lock().await;` block so concurrent
/// tests don't race.
fn set_nyaa_base(uri: &str) {
    unsafe {
        std::env::set_var("RYOKAN_NYAA_API_BASE", uri);
    }
}

fn unset_nyaa_base() {
    unsafe {
        std::env::remove_var("RYOKAN_NYAA_API_BASE");
    }
}

/// The metadata providers' bases, pointed at the wiremock server too: a
/// search that adds a series starts its hydration, which would
/// otherwise ask AniList itself. Under `ENV_LOCK`, like the Nyaa base.
const PROVIDER_BASES: [&str; 3] = [
    "RYOKAN_ANILIST_API_BASE",
    "JIKAN_API_BASE",
    "RYOKAN_KITSU_API_BASE",
];

fn set_provider_bases(uri: &str) {
    for name in PROVIDER_BASES {
        unsafe {
            std::env::set_var(name, uri);
        }
    }
}

fn unset_provider_bases() {
    for name in PROVIDER_BASES {
        unsafe {
            std::env::remove_var(name);
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────

#[tokio::test]
async fn a_nyaa_error_page_is_a_failed_search_not_an_empty_one() {
    // Dogfood a3 #1 / a9. `nyaa::search` never looked at the status:
    // a 5xx or 429 page has no result rows, so it parsed as an empty
    // result and every caller reported "nothing found".
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_string("<html><body>Internal Server Error</body></html>"),
        )
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let opts = ryokan::services::nyaa::SearchOptions {
        query: "test show".into(),
        category: "1_2".into(),
        ..Default::default()
    };
    let err = ryokan::services::nyaa::search_rss(&opts, Asked::Automatically)
        .await
        .expect_err("an error page is an error");
    assert!(
        err.starts_with("Nyaa request failed: HTTP 500"),
        "the error keeps its prefix and names the status: {err}"
    );

    // The collectors keep only the hits, so the list is still empty;
    // the failure is on record for whoever has to explain that.
    let state = build_state().await;
    let detail = detail_for(1099, "Outage Show");
    let cfg = default_config();
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let started = std::time::Instant::now();
    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Episode(1),
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    assert!(results.is_empty());
    let noted = ryokan::services::nyaa::search_failure_since(started)
        .expect("the failed queries are on record");
    assert!(noted.contains("HTTP 500"), "{noted}");

    // Nyaa answers again (with nothing): an empty list is now just an
    // empty list.
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page("")))
        .mount(&server)
        .await;
    let started = std::time::Instant::now();
    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Episode(1),
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    assert!(results.is_empty());
    assert_eq!(ryokan::services::nyaa::search_failure_since(started), None);

    unset_nyaa_base();
}

/// A page of two releases, for the compressed-response tests.
fn two_release_page() -> String {
    nyaa_results_page(&format!(
        "{}{}",
        nyaa_row(
            "1111111111111111111111111111111111111111",
            101,
            "[SubsPlease] Wire Show - 05 (1080p) [ABCD1234].mkv",
            "1.4 GiB",
            50,
        ),
        nyaa_row(
            "2222222222222222222222222222222222222222",
            102,
            "[Group] Wire Show (01-12) [BD 1080p x265] [Batch]",
            "8.2 GiB",
            9,
        ),
    ))
}

/// What a search found, in the fields a caller reads, one line a release.
fn release_summary(results: &[ryokan::services::nyaa::SearchResult]) -> Vec<String> {
    results
        .iter()
        .map(|r| {
            format!(
                "{:?}",
                (
                    &r.title,
                    &r.info_hash,
                    &r.group,
                    &r.quality_label,
                    r.is_batch,
                    r.score,
                    r.size_bytes,
                    &r.torrent,
                )
            )
        })
        .collect()
}

#[tokio::test]
async fn a_gzip_encoded_results_page_reads_the_same_as_a_plain_one() {
    use std::io::Write;
    let _gate = ENV_LOCK.lock().await;
    let page = two_release_page();
    let opts = ryokan::services::nyaa::SearchOptions {
        query: "wire show".into(),
        category: "1_2".into(),
        ..Default::default()
    };

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(page.clone()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let plain = ryokan::services::nyaa::search_rss(&opts, Asked::Automatically)
        .await
        .expect("plain page");

    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(page.as_bytes()).unwrap();
    let compressed = enc.finish().unwrap();
    assert!(compressed.len() < page.len());
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Encoding", "gzip")
                .insert_header("Content-Type", "application/xml")
                .set_body_bytes(compressed),
        )
        .mount(&server)
        .await;
    let gzipped = ryokan::services::nyaa::search_rss(&opts, Asked::Automatically)
        .await
        .expect("gzip page");

    assert_eq!(plain.results.len(), 2);
    assert_eq!(
        release_summary(&gzipped.results),
        release_summary(&plain.results)
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn a_nyaa_search_asks_for_gzip() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(two_release_page()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let opts = ryokan::services::nyaa::SearchOptions {
        query: "wire show".into(),
        ..Default::default()
    };
    ryokan::services::nyaa::search_rss(&opts, Asked::Automatically)
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let accept = requests[0]
        .headers
        .get("accept-encoding")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        accept.split(',').any(|e| e.trim() == "gzip"),
        "Accept-Encoding: {accept:?}"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn an_interactive_search_during_a_nyaa_outage_is_reported_and_not_cached() {
    // The same outage at the handler, with Nyaa as the only source:
    // the modal is told Nyaa could not be searched, an API caller gets
    // the upstream error, and the empty list stays out of the 5-minute
    // cache. The indexer half of this (and a source that fails beside
    // one that answers) is in the handler tests, where no Nyaa seam is
    // needed.
    use axum::extract::{Path, Query, State};
    use ryokan::handlers::library::search::interactive_search_episode;
    use ryokan::services::interactive_search_cache::{self, Key};

    async fn body_text(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        String::from_utf8(bytes.to_vec()).expect("utf-8 body")
    }

    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let series_id = ryokan::test_support::seed_series(&state.db, 1098, "Nyaa Outage Show").await;
    ryokan::models::metadata_cache::upsert(
        &state.db,
        series_id,
        1098,
        None,
        &detail_for(1098, "Nyaa Outage Show"),
    )
    .await
    .unwrap();

    let response = interactive_search_episode(
        State(state.clone()),
        axum_htmx::HxRequest(true),
        Query(Default::default()),
        Path((series_id, 1)),
    )
    .await
    .expect("the modal gets a page fragment");
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let html = body_text(response).await;
    assert!(html.contains("Nyaa could not be searched."), "{html}");
    assert!(
        html.contains(
            "Nyaa request failed: HTTP 500 Internal Server Error. \
             This is not an empty result: close this and search again in a moment."
        ),
        "{html}"
    );
    assert!(!html.contains("No results found"), "{html}");
    assert!(
        interactive_search_cache::get(&state.interactive_search_cache, Key::Episode(series_id, 1))
            .is_none(),
        "an outage's empty list is not cached"
    );

    let (status, body) = interactive_search_episode(
        State(state.clone()),
        axum_htmx::HxRequest(false),
        Query(Default::default()),
        Path((series_id, 1)),
    )
    .await
    .expect_err("an API caller gets an error status");
    assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
    assert_eq!(body, "Nyaa request failed: HTTP 500 Internal Server Error");

    // Nyaa answers again, with nothing: the plain empty state, cached.
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page("")))
        .mount(&server)
        .await;
    let response = interactive_search_episode(
        State(state.clone()),
        axum_htmx::HxRequest(true),
        Query(Default::default()),
        Path((series_id, 1)),
    )
    .await
    .expect("the modal gets a page fragment");
    let html = body_text(response).await;
    assert!(html.contains("No results found."), "{html}");
    assert!(!html.contains("could not be searched"), "{html}");
    assert!(
        interactive_search_cache::get(&state.interactive_search_cache, Key::Episode(series_id, 1))
            .is_some()
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_returns_matching_release_from_nyaa() {
    // Smallest happy-path case: one Nyaa row with a title that shares
    // a token with the AL detail's title, episode number matches the
    // search target. The function should return that row in the
    // candidate list with score > 0.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "0123456789abcdef0123456789abcdef01234567",
        12345,
        "[Group] Test Show - 01 (1080p) [WEB].mkv",
        "1.4 GiB",
        50,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let detail = detail_for(1001, "Test Show");
    let cfg = default_config();
    let target = SearchTarget::Episode(1);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;

    assert!(
        !results.is_empty(),
        "matching Nyaa row must surface in the results: got {results:?}"
    );
    assert!(
        results.iter().any(|r| r.title.contains("Test Show")),
        "result must include our seeded title"
    );
    let r = &results[0];
    assert_eq!(r.seeders, 50);
    assert_eq!(r.size, "1.4 GiB");
    let provenance = r
        .match_provenance
        .as_ref()
        .expect("collector stamps provenance on every gated candidate");
    assert_eq!(
        provenance.kind,
        ryokan::services::auto_search::MatchKind::Verbatim
    );
    assert_eq!(
        provenance.phase,
        ryokan::services::auto_search::MatchPhase::Primary
    );
    assert_eq!(provenance.alias, "Test Show");
    let confidence = r
        .score_breakdown
        .iter()
        .find(|c| c.label == "Title match confidence")
        .expect("breakdown always lists the confidence line");
    assert_eq!(confidence.delta, 0);
    assert!(
        r.info_hash.starts_with("0123456789abcdef"),
        "info_hash must round-trip from the magnet"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_returns_empty_when_nyaa_returns_no_rows() {
    // Pin the empty-results path: Nyaa returns a well-formed page with
    // zero rows. find_all_for_target must return an empty Vec without
    // panicking on the empty SeaDex / extended-aliases / group-queries
    // fallback fan-out.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let html = nyaa_results_page(""); // no rows
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let detail = detail_for(1002, "Empty Result Show");
    let cfg = default_config();
    let target = SearchTarget::Episode(5);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    assert!(
        results.is_empty(),
        "no Nyaa rows must produce no candidates: got {results:?}"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_filters_unrelated_titles_via_alias_match() {
    // Pin the alias-match gate inside `apply_interactive_filter_and_push`.
    // Two Nyaa rows: one matches the AL detail's tokens, one doesn't.
    // Only the matching one survives the filter.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let mut rows = String::new();
    rows.push_str(&nyaa_row(
        "1111111111111111111111111111111111111111",
        100,
        "[Group] Test Show - 03 (1080p).mkv",
        "1.2 GiB",
        80,
    ));
    rows.push_str(&nyaa_row(
        "2222222222222222222222222222222222222222",
        101,
        "[Group] Completely Different Anime - 03 (1080p).mkv",
        "1.0 GiB",
        80,
    ));
    let html = nyaa_results_page(&rows);
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let detail = detail_for(1003, "Test Show");
    let cfg = default_config();
    let target = SearchTarget::Episode(3);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;

    // The exact filter behavior depends on the alias-match threshold,
    // but at minimum the matching row must be present and the unrelated
    // one must not crowd out the matching one in the score ordering.
    assert!(
        results.iter().any(|r| r.title.contains("Test Show")),
        "matching title must surface"
    );
    assert!(
        !results
            .iter()
            .any(|r| r.title.contains("Completely Different")),
        "unrelated title must be filtered out: got {results:?}"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_drops_episode_mismatches_for_single_episode_targets() {
    // SearchTarget::Episode(N) means we want episode N specifically;
    // releases for other episodes (parsed from the title) get dropped
    // unless they're batches. Pin that filter.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let mut rows = String::new();
    rows.push_str(&nyaa_row(
        "3333333333333333333333333333333333333333",
        200,
        "[Group] Test Show - 03 (1080p).mkv",
        "1.0 GiB",
        50,
    ));
    rows.push_str(&nyaa_row(
        "4444444444444444444444444444444444444444",
        201,
        "[Group] Test Show - 99 (1080p).mkv",
        "1.0 GiB",
        50,
    ));
    let html = nyaa_results_page(&rows);
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let detail = detail_for(1004, "Test Show");
    let cfg = default_config();
    let target = SearchTarget::Episode(3);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;

    assert!(
        results.iter().any(|r| r.title.contains(" - 03 ")),
        "ep 03 release must match the target"
    );
    assert!(
        !results.iter().any(|r| r.title.contains(" - 99 ")),
        "ep 99 release must be dropped: got {results:?}"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_runs_group_query_pass_when_preferred_groups_configured() {
    // Pin the group-queries branch at line 206:
    //   `if !preferred_groups.is_empty() && series_ctx.restrict_user.is_empty()`
    //
    // The first query pass uses canonical title aliases. When
    // `preferred_groups` is set AND no uploader restriction is active,
    // a SECOND pass runs prefixing each query with the group name
    // ("SubsPlease Test Show 01" etc.). Mutating the `&&` to `||` or
    // dropping the negation on either side would change which pass
    // fires. Pin by counting Nyaa requests: at minimum two (canonical
    // queries + group-prefixed queries).
    //
    // Easier to assert the request COUNT than the query contents,
    // since Ryokan's query-shape variants are tested separately.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&nyaa_row(
            "6666666666666666666666666666666666666666",
            400,
            "[SubsPlease] Test Show - 02 (1080p) [WEB].mkv",
            "1.0 GiB",
            40,
        ))))
        // .expect(1..) means "at least one call." Without group queries,
        // the canonical pass alone would generate ~4 queries (build_
        // queries_from_aliases per alias × 4 query-shape variants).
        // With group queries, that count increases. We just want > 1
        // distinct hits to confirm the group pass also fires.
        .expect(2..)
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let detail = detail_for(1006, "Test Show");
    let mut cfg = default_config();
    cfg.preferred_groups = "SubsPlease".into();
    let target = SearchTarget::Episode(2);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let _results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;

    // The .expect(2..) on the mount above is the assertion; it fails
    // at server-drop if the call count is below the threshold.

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_skips_group_pass_when_restrict_user_active() {
    // Symmetric pin for the second clause of line 206's `&&`. When
    // `restrict_user` is non-empty, the group-prefixed query pass
    // skips entirely (the comment in the function explains why:
    // `?u=<name>` already scopes to one uploader, so a group prefix
    // is a no-op narrow).
    //
    // Distinct from the previous test by setting restrict_to_uploader
    // and asserting the request count stays at the canonical-pass
    // baseline. Without the gate, the group pass would run on top
    // of the canonical pass and the count would jump.
    //
    // Hard to assert "no second pass fired" with a strict count
    // because canonical-pass fan-out is itself variable. Instead,
    // assert the user-scoped path was hit: every query goes to
    // `/user/<name>` rather than `/`.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    // Fail any request to bare `/` — every request must go through
    // the /user/Trusted scope.
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .expect(0)
        .mount(&server)
        .await;
    // Also fail any request whose query string has the group prefix.
    // build_group_queries produces "<Group> <alias> - <ep>" and
    // "<Group> <alias> <ep>". With original code these never fire
    // because the gate at line 206 short-circuits when restrict_user
    // is set. Mutating `&&` to `||` would let the group pass fire
    // anyway → these query params would land. .expect(0) catches it.
    Mock::given(method("GET"))
        .and(query_param("q", "Trusted Test Show 04"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(query_param("q", "Trusted Test Show - 04"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/user/Trusted"))
        .respond_with(Listing(nyaa_results_page(&nyaa_row(
            "7777777777777777777777777777777777777777",
            500,
            "[Trusted] Test Show - 04 (1080p).mkv",
            "1.0 GiB",
            30,
        ))))
        .expect(1..)
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let detail = detail_for(1007, "Test Show");
    let mut cfg = default_config();
    cfg.preferred_groups = "Trusted".into();
    cfg.default_restrict_to_uploader = "Trusted".into();
    let target = SearchTarget::Episode(4);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let _results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;

    unset_nyaa_base();
}

/// Seed the franchise-alias data path that `find_all_for_target`'s
/// absolute-offset gate at line 229 walks. Three pieces of state:
///
///   1. `series.cumulative_prior_episodes = N` so resolve_search_overrides
///      produces `absolute_offset = N`.
///   2. A `provider_relations_cache` PREQUEL row from the series's
///      anilist_id back to a synthetic root.
///   3. A `provider_metadata_cache` row for that root carrying
///      title_romaji in its detail_json.
///
/// `resolve_franchise_aliases` joins the two cache tables and returns
/// the root's title slot, which then drives the franchise-pass query
/// fan-out.
async fn seed_franchise_chain(
    db: &sqlx::SqlitePool,
    series_anilist_id: i64,
    series_title: &str,
    root_provider_id: i64,
    root_title_romaji: &str,
    cumulative_prior: i32,
) -> i64 {
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name, status, format, \
         cumulative_prior_episodes) \
         VALUES (?, ?, ?, '', 'FINISHED', 'TV', ?)",
    )
    .bind(series_anilist_id)
    .bind(series_title)
    .bind(series_title)
    .bind(cumulative_prior)
    .execute(db)
    .await
    .unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = ?")
        .bind(series_anilist_id)
        .fetch_one(db)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO provider_relations_cache \
         (provider_id, related_provider_id, related_mal_id, title_romaji, title_english, \
          title_native, cover_url, format, status, episodes, relation_type, season_year, \
          media_type) \
         VALUES (?, ?, NULL, ?, '', '', '', 'TV', 'FINISHED', 24, 'PREQUEL', 2020, 'ANIME')",
    )
    .bind(series_anilist_id)
    .bind(root_provider_id)
    .bind(root_title_romaji)
    .execute(db)
    .await
    .unwrap();

    let detail_json = serde_json::json!({
        "title_romaji": root_title_romaji,
        "title_english": "",
        "title_native": "",
        "cover_url": "",
        "format": "TV",
        "status": "FINISHED",
    })
    .to_string();
    sqlx::query(
        "INSERT INTO provider_metadata_cache (provider_id, mal_id, detail_json) \
         VALUES (?, NULL, ?)",
    )
    .bind(root_provider_id)
    .bind(detail_json)
    .execute(db)
    .await
    .unwrap();

    series_id
}

#[tokio::test]
async fn find_all_for_target_runs_franchise_pass_when_absolute_offset_set() {
    // Pin the franchise-alias / absolute-offset query pass at lines
    // 227-259. With `absolute_offset = 47` and franchise_aliases =
    // ["Test Franchise"], the third pass runs queries against
    // `<franchise_root> <ep+offset>` ("Test Franchise 56" for ep=9
    // and offset=47). Catches several distinct mutants:
    //
    //   * Line 229 `> with ==` / `<` on `absolute_offset > 0`: gate
    //     fails, no franchise queries, .expect(1..) on the franchise
    //     query fails.
    //   * Line 230 `delete !` on `!franchise_aliases.is_empty()`:
    //     same observable failure.
    //   * Line 244 `delete field aliases` (struct-spread mutation):
    //     franchise_ctx.aliases falls back to canonical via spread,
    //     so the franchise queries use `Test Show` aliases instead
    //     of `Test Franchise`. The .expect(0) on
    //     `q="Test Show 56"` catches it.
    //   * Line 246 `delete field target`: franchise_ctx.target falls
    //     back to canonical `Episode(9)`, so queries get "9" not
    //     "56". The .expect(0) on `q="Test Franchise 9"` catches it.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    // Franchise pass fires with the franchise root title + absolute
    // target (9 + 47 = 56). build_queries_from_aliases produces
    // "<alias> <ep:02>" and "<alias> - <ep:02>" non-collapsed.
    Mock::given(method("GET"))
        .and(query_param("q", "Test Franchise 56"))
        .respond_with(Listing(nyaa_results_page("")))
        .expect(1..)
        .mount(&server)
        .await;
    // Mutations 244 and 246 would route the franchise pass through
    // wrong aliases or wrong target. Both shapes must NOT fire.
    Mock::given(method("GET"))
        .and(query_param("q", "Test Show 56"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(query_param("q", "Test Franchise 9"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .expect(0)
        .mount(&server)
        .await;
    // Catch-all for canonical-pass queries against `Test Show`. The
    // canonical pass fires with the relative target (9), so queries
    // include "Test Show 09" / "Test Show - 09" / etc. Return empty
    // bodies; we don't care about their content for this test.
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page("")))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let db = in_memory_pool().await;
    let _series_id = seed_franchise_chain(
        &db,
        1008,
        "Test Show",
        9000, // synthetic root provider_id, won't collide with seeded series
        "Test Franchise",
        47,
    )
    .await;
    let state = ryokan::test_support::build_test_app_state(db, None);
    let detail = detail_for(1008, "Test Show");
    let cfg = default_config();
    let target = SearchTarget::Episode(9);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let _results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;

    // Expectations on the wiremock mocks fire at server-drop. If the
    // franchise pass didn't run with the right aliases + target, one
    // of the .expect(N) constraints will panic.

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_dedups_same_info_hash_across_query_passes() {
    // The query sweep fans out across multiple title aliases. If two
    // queries surface the SAME info_hash, the dedup map under
    // `apply_interactive_filter_and_push` must collapse them to one
    // entry per (source_tag, info_hash) pair. Set up a wiremock that
    // returns the same row regardless of query — at least two queries
    // will hit it (canonical + variant) but the result list must not
    // double-count.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "5555555555555555555555555555555555555555",
        300,
        "[Group] Test Show - 07 (1080p).mkv",
        "1.0 GiB",
        50,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("c", "1_2"))
        .respond_with(Listing(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let detail = detail_for(1005, "Test Show");
    let cfg = default_config();
    let target = SearchTarget::Episode(7);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;

    let matching: Vec<_> = results
        .iter()
        .filter(|r| r.info_hash.starts_with("5555555555555555"))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "duplicate info_hash across queries must collapse to one candidate: {matching:?}"
    );

    unset_nyaa_base();
}

/// Answers after `delay` and notes when each request arrived.
struct Timed {
    arrivals: std::sync::Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
    body: String,
    delay: std::time::Duration,
}

impl wiremock::Respond for Timed {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        self.arrivals
            .lock()
            .unwrap()
            .push(std::time::Instant::now());
        ResponseTemplate::new(200)
            .set_body_string(self.body.clone())
            .set_delay(self.delay)
    }
}

#[tokio::test]
async fn nyaa_and_the_indexers_are_searched_at_the_same_time() {
    // Each half of a query phase used to wait for the other: the
    // indexers were asked only once every Nyaa answer was in. Nyaa
    // answers after `NYAA_DELAY` here, so an indexer request that
    // arrives sooner than that after the first Nyaa request was sent
    // while Nyaa was still answering. Both the interactive collector
    // (`find_all_for_target`) and the automatic one
    // (`find_best_for_target`) are checked, and both sources' releases
    // still come back.
    use ryokan::services::auto_search::find_best_for_target;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    const NYAA_DELAY: Duration = Duration::from_millis(500);

    let _gate = ENV_LOCK.lock().await;
    let nyaa = MockServer::start().await;
    let nyaa_arrivals = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let rss = nyaa_results_page(&nyaa_row(
        "6666666666666666666666666666666666666666",
        600,
        "[Group] Overlap Show - 07 (1080p).mkv",
        "1.0 GiB",
        50,
    ));
    // The interactive search reads the HTML page, the automatic one the
    // RSS form.
    for (rss_form, body) in [(false, html_results_page(&rss)), (true, rss)] {
        Mock::given(method("GET"))
            .and(path("/"))
            .and(move |request: &wiremock::Request| asks_for_rss(request) == rss_form)
            .respond_with(Timed {
                arrivals: nyaa_arrivals.clone(),
                body,
                delay: NYAA_DELAY,
            })
            .mount(&nyaa)
            .await;
    }
    set_nyaa_base(&nyaa.uri());

    let torznab = MockServer::start().await;
    let torznab_arrivals = Arc::new(Mutex::new(Vec::<Instant>::new()));
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(Timed {
            arrivals: torznab_arrivals.clone(),
            body: r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>[Other] Overlap Show - 07 (1080p).mkv</title>
  <guid>g-overlap</guid>
  <enclosure url="http://server/dl/overlap" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="40"/>
  <torznab:attr name="leechers" value="0"/>
  <torznab:attr name="infohash" value="7777777777777777777777777777777777777777"/>
  <torznab:attr name="category" value="5070"/>
</item>
</channel>
</rss>"#
                .to_string(),
            delay: Duration::from_millis(10),
        })
        .mount(&torznab)
        .await;

    let state = build_state().await;
    let row = ryokan::models::indexers::Indexer {
        id: 9101,
        name: "overlap-indexer".to_string(),
        kind: ryokan::models::indexers::KIND_TORZNAB.to_string(),
        url: format!("{}/api", torznab.uri()),
        api_key: "k".to_string(),
        priority: 25,
        enabled: true,
        is_private_tracker: false,
        seed_ratio: None,
        seed_time_minutes: None,
        min_seeders: 0,
        request_timeout_secs: Some(5),
        download_client_id: None,
        rss_enabled: false,
        rss_last_polled_at: None,
        rss_last_poll_error: String::new(),
        rss_last_item_count: 0,
        categories: String::new(),
        caps_json: String::new(),
        caps_refreshed_at: None,
        created_at: 0,
        updated_at: 0,
    };
    let indexer = ryokan::services::indexers::torznab::TorznabIndexer::from_row_arc(&row)
        .expect("indexer must build");
    *state.indexers.write().await = Arc::new(vec![indexer]);

    let detail = detail_for(1106, "Overlap Show");
    let cfg = default_config();
    let target = SearchTarget::Episode(7);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let first_gap = |nyaa: &Mutex<Vec<Instant>>, torznab: &Mutex<Vec<Instant>>| {
        let nyaa_first = *nyaa.lock().unwrap().first().expect("Nyaa was asked");
        let torznab_first = *torznab
            .lock()
            .unwrap()
            .first()
            .expect("the indexer was asked");
        torznab_first.saturating_duration_since(nyaa_first)
    };

    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    let gap = first_gap(&nyaa_arrivals, &torznab_arrivals);
    assert!(
        gap < NYAA_DELAY,
        "interactive: the indexer was asked {gap:?} after Nyaa, so it waited for Nyaa's answers"
    );
    assert!(
        results.iter().any(|r| r.info_hash.starts_with("6666")),
        "{results:?}"
    );
    assert!(
        results.iter().any(|r| r.info_hash.starts_with("7777")),
        "{results:?}"
    );

    nyaa_arrivals.lock().unwrap().clear();
    torznab_arrivals.lock().unwrap().clear();
    let best = find_best_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        false,
        &cfs,
        &state.indexers,
        None,
        Asked::Automatically,
    )
    .await;
    let gap = first_gap(&nyaa_arrivals, &torznab_arrivals);
    assert!(
        gap < NYAA_DELAY,
        "automatic: the indexer was asked {gap:?} after Nyaa, so it waited for Nyaa's answers"
    );
    assert!(best.is_some(), "a release still wins");

    unset_nyaa_base();
}

// ─── Handler-level coverage ──────────────────────────────────────
//
// Everything above tests the `find_all_for_target` service entry
// point. The HTTP handler `auto_search_episode` sits one layer up:
// it resolves the series context, builds the SearchTarget,
// dispatches via `run_auto_search_targets_with_upgrades` (which
// calls find_best_for_target then dispatches the winning result
// to a configured `DownloadClient`), and persists a grab row. The
// full-stack happy path requires (a) cache-seeded metadata so the
// resolver doesn't hit AL, (b) Nyaa wiremock returning a matching
// release, (c) a recording DownloadClient in the pool's torrent
// default slot. Pre-this-test handlers/library/search/auto_search.rs
// was 5% covered.

use async_trait::async_trait;
use ryokan::DownloadClientPool;
use ryokan::handlers::library::search::{AutoSearchQuery, auto_search_episode, auto_search_series};
use ryokan::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
};
use std::sync::Mutex as StdMutex;

/// Recording mock that captures `add_torrent_returning_id` calls
/// and reports them via `add_calls()`. Other trait methods no-op.
struct AutoSearchRecordingClient {
    add_calls: StdMutex<Vec<(String, String)>>, // (url, info_hash)
    /// Info hashes whose add is answered with an error.
    refused: StdMutex<std::collections::HashMap<String, String>>,
}

impl AutoSearchRecordingClient {
    fn new() -> Self {
        Self {
            add_calls: StdMutex::new(Vec::new()),
            refused: StdMutex::default(),
        }
    }
    fn add_calls(&self) -> Vec<(String, String)> {
        self.add_calls.lock().unwrap().clone()
    }
    fn refuse(&self, info_hash: &str, error: &str) {
        self.refused
            .lock()
            .unwrap()
            .insert(info_hash.to_string(), error.to_string());
    }
}

#[async_trait]
impl DownloadClient for AutoSearchRecordingClient {
    async fn test(&self) -> Result<String, String> {
        Ok("mock".into())
    }
    async fn add_torrent(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        if let Some(error) = self.refused.lock().unwrap().get(info_hash) {
            return Err(error.clone());
        }
        self.add_calls
            .lock()
            .unwrap()
            .push((url.to_string(), info_hash.to_string()));
        Ok(AddOutcome::Added)
    }
    async fn add_torrent_with_file_filter(
        &self,
        _url: &str,
        _hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        Ok(SelectiveOutcome::FullDownload)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(vec![])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(vec![])
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
        Ok(())
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        _files: &[usize],
        _wanted: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
}

/// Install a `DownloadClientPool` carrying one default-torrent
/// recording client at id 1. Returns the Arc so the test can read
/// `add_calls()` after the handler runs.
async fn install_recording_default_torrent_client(
    state: &AppState,
) -> std::sync::Arc<AutoSearchRecordingClient> {
    let client = std::sync::Arc::new(AutoSearchRecordingClient::new());
    let mut clients: std::collections::HashMap<i64, std::sync::Arc<dyn DownloadClient>> =
        std::collections::HashMap::new();
    clients.insert(1, client.clone() as std::sync::Arc<dyn DownloadClient>);
    let pool = DownloadClientPool {
        clients,
        default_torrent_id: Some(1),
        default_usenet_id: None,
    };
    *state.download_clients.write().await = std::sync::Arc::new(pool);
    client
}

/// Cache-seeded series + AnimeDetail for `request_id = anilist_id`.
/// resolve_series_context will short-circuit on the metadata cache
/// and never hit AL.
async fn seed_series_with_cache(state: &AppState, anilist_id: i64, title: &str) -> i64 {
    let series_id = ryokan::test_support::seed_series(&state.db, anilist_id, title).await;
    let detail = detail_for(anilist_id, title);
    // The row says what its entry says, as a refreshed row does. A
    // series search gives every episode with no monitor row the one its
    // mode says, and with no status the default mode cannot tell that
    // nothing of a finished series is still ahead.
    sqlx::query("UPDATE series SET status = ? WHERE id = ?")
        .bind(&detail.status)
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    ryokan::models::metadata_cache::upsert(&state.db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    series_id
}

#[tokio::test]
async fn auto_search_episode_handler_grabs_matching_release_end_to_end() {
    // Full happy path: cache-seeded series, Nyaa wiremock returning
    // a single matching release, recording torrent default in the
    // pool. Handler resolves context, find_best_for_target picks
    // the only candidate, dispatch routes through Nyaa's
    // client_for_nyaa fallback to the torrent default, the
    // grabbed_torrents row + episode_quality_tags row land, and
    // the AutoSearchReport.grabbed list carries one entry. Pins
    // the entire HTTP entry point on auto_search.rs which had no
    // direct end-to-end coverage before this test.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "fedcba9876543210fedcba9876543210fedcba98",
        99001,
        "[Group] Auto Search Show - 03 (1080p) [WEB].mkv",
        "1.4 GiB",
        80,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9001;
    let state = build_state().await;
    let _series_id = seed_series_with_cache(&state, anilist_id, "Auto Search Show").await;
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 3_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert_eq!(
        report.grabbed.len(),
        1,
        "exactly one grab expected from a single matching Nyaa row; report={report:?}"
    );
    assert!(
        report.grabbed[0].release_title.contains("Auto Search Show"),
        "grabbed entry must reference the seeded title"
    );

    // Recording client saw exactly one add call.
    let calls = client.add_calls();
    assert_eq!(calls.len(), 1, "exactly one add_torrent call expected");
    // qBit-shape add: url is the magnet, hash is the precomputed v1
    // infohash from the magnet xt parse.
    assert!(calls[0].0.starts_with("magnet:?xt="));
    assert!(calls[0].1.starts_with("fedcba9876543210"));

    // grabbed_torrents row landed for the right series + episode.
    let row: (i64, String, String) = sqlx::query_as(
        "SELECT series_id, episode_numbers, hash FROM grabbed_torrents WHERE torrent_name LIKE ?",
    )
    .bind("%Auto Search Show%")
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(row.1, "[3]");
    assert!(row.2.starts_with("fedcba9876543210"));

    // Per-episode quality tag written.
    let tag_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ? AND episode_number = ?",
    )
    .bind(row.0)
    .bind(3_i32)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(tag_count, 1);

    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_handler_returns_empty_grabbed_when_nyaa_has_no_results() {
    // No matching rows in Nyaa -> find_best_for_target returns None
    // -> the per-target arm pushes a "skipped" entry and returns an
    // AutoSearchReport with grabbed.len() == 0. Pins the no-results
    // path so a refactor that fabricated synthetic results on miss
    // wouldn't ship.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9002;
    let state = build_state().await;
    let _series_id = seed_series_with_cache(&state, anilist_id, "Empty Show").await;
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 1_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search returns Ok with empty grabbed");
    assert!(
        report.grabbed.is_empty(),
        "no Nyaa hits → empty grabbed list; got {report:?}"
    );
    assert!(
        client.add_calls().is_empty(),
        "no add_torrent calls when there are no candidates"
    );

    let grab_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(grab_count, 0, "no DB-side grab row when no match found");

    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_handler_returns_400_when_no_download_client_configured() {
    // The up-front guard at run_auto_search_targets_with_upgrades:274
    // returns 400 with "Download client not configured" when
    // default_download_client() is None — fail fast rather than
    // wasting a Nyaa round trip on a setup the user can't act on.
    // The error surfaces from the spawned task back through the
    // handler's awaiter. No Nyaa wiremock needed.
    let _gate = ENV_LOCK.lock().await;
    // Even though no Nyaa traffic is expected, guarantee no leaked
    // env var from a prior failing test.
    unset_nyaa_base();

    let anilist_id: i64 = 9003;
    let state = build_state().await;
    let _series_id = seed_series_with_cache(&state, anilist_id, "No Client Show").await;
    // Deliberately do NOT install a download client pool — the
    // default state has an empty pool.

    let result = auto_search_episode(
        axum::extract::State(state),
        axum::extract::Path((anilist_id, 1_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    match result {
        Err((status, body)) => {
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
            assert!(
                body.contains("Download client not configured"),
                "must surface the up-front guard's error message; got {body}"
            );
        }
        Ok(_) => panic!("missing-client must surface as 400, not Ok"),
    }
}

#[tokio::test]
async fn auto_search_episode_handler_prefers_verbatim_over_fuzzy_and_records_provenance() {
    let _gate = ENV_LOCK.lock().await;

    // Row A matches the title verbatim with few seeders; row B has the
    // same words in a different order (fuzzy at ratio 1.0) and ten
    // times the seeders. Without the confidence penalty B wins on the
    // seeder tier; with it A wins.
    let server = MockServer::start().await;
    let html = nyaa_results_page(&format!(
        "{}{}",
        nyaa_row(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            99101,
            "[Group] Auto Search Show Deluxe - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            20,
        ),
        nyaa_row(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            99102,
            "[Group] Deluxe Auto Search Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            200,
        )
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9002;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Auto Search Show Deluxe").await;
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 3_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert_eq!(report.grabbed.len(), 1, "report={report:?}");

    let calls = client.add_calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].1.starts_with("aaaaaaaa"),
        "the verbatim candidate must win despite fewer seeders; grabbed hash {}",
        calls[0].1
    );

    let row: (String, String, String, f64) = sqlx::query_as(
        "SELECT match_kind, match_phase, matched_alias, match_ratio FROM episode_grab_history WHERE series_id = ? AND episode_number = 3",
    )
    .bind(series_id)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(row.0, "verbatim");
    assert_eq!(row.1, "primary");
    assert_eq!(row.2, "Auto Search Show Deluxe");
    assert_eq!(row.3, 1.0);

    let detail: String = sqlx::query_scalar(
        "SELECT detail FROM logs WHERE message LIKE 'Grabbed: %' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(
        detail
            .contains("match=verbatim phase=primary alias=\"Auto Search Show Deluxe\" ratio=1.00"),
        "{detail}"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_handler_skips_fuzzy_only_candidate_and_says_why() {
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "cccccccccccccccccccccccccccccccccccccccc",
        99103,
        "[Group] Deluxe Auto Search Show - 03 (1080p) [WEB].mkv",
        "1.4 GiB",
        200,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9003;
    let state = build_state().await;
    let _series_id = seed_series_with_cache(&state, anilist_id, "Auto Search Show Deluxe").await;
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 3_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    // The same words in a different order is a fuzzy match, and the
    // automatic path no longer takes those: nothing is grabbed, and the
    // report says what it saw and what to do about it.
    assert!(
        report.grabbed.is_empty(),
        "a fuzzy-only pool must not grab automatically; report={report:?}"
    );
    assert!(client.add_calls().is_empty());
    let note = report
        .skipped
        .iter()
        .find(|s| s.contains("named the series exactly"))
        .unwrap_or_else(|| panic!("report should explain the skip; report={report:?}"));
    assert!(note.contains("Deluxe Auto Search Show"), "{note}");
    assert!(note.contains("alternate title"), "{note}");

    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_handler_skips_a_release_that_names_more_than_the_series() {
    let _gate = ENV_LOCK.lock().await;

    // "Auto Search Show Deluxe New World" contains the title verbatim
    // and is a different entry (a sequel named by subtitle). The
    // automatic path must not take it, and the report must say so.
    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        99105,
        "[Group] Auto Search Show Deluxe New World - 03 (1080p) [WEB].mkv",
        "1.4 GiB",
        200,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9005;
    let state = build_state().await;
    let _series_id = seed_series_with_cache(&state, anilist_id, "Auto Search Show Deluxe").await;
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 3_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert!(
        report.grabbed.is_empty(),
        "a release naming more than the series must not grab; report={report:?}"
    );
    assert!(client.add_calls().is_empty());
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.contains("named the series exactly") && s.contains("New World")),
        "report={report:?}"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_handler_grabs_once_an_alternate_title_names_the_release() {
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "dddddddddddddddddddddddddddddddddddddddd",
        99104,
        "[Group] Deluxe Auto Search Show - 03 (1080p) [WEB].mkv",
        "1.4 GiB",
        200,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9004;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Auto Search Show Deluxe").await;
    ryokan::models::series::update_search_overrides(
        &state.db,
        series_id,
        "",
        "",
        "Deluxe Auto Search Show",
    )
    .await
    .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 3_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert_eq!(
        report.grabbed.len(),
        1,
        "the alternate title makes the match verbatim; report={report:?}"
    );
    assert_eq!(client.add_calls().len(), 1);

    let row: (String, String) = sqlx::query_as(
        "SELECT match_kind, matched_alias FROM episode_grab_history WHERE series_id = ? AND episode_number = 3",
    )
    .bind(series_id)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(row.0, "verbatim");
    assert_eq!(row.1, "Deluxe Auto Search Show");

    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_skips_blocklisted_hash_and_grabs_next_candidate() {
    let _gate = ENV_LOCK.lock().await;

    // Row A would win on seeders, but its hash is on the blocklist (a
    // misgrab the sweep removed, or a grab the user failed). Row B is the
    // next best and must be the one grabbed.
    let server = MockServer::start().await;
    let html = nyaa_results_page(&format!(
        "{}{}",
        nyaa_row(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            99201,
            "[Group] Blocklist Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            500,
        ),
        nyaa_row(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            99202,
            "[Other] Blocklist Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            5,
        )
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9004;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Blocklist Show").await;
    ryokan::test_support::seed_grabbed_torrent(
        &state.db,
        series_id,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "[Group] Blocklist Show - 03 (1080p) [WEB].mkv",
        &[3],
    )
    .await;
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed', failure_reason = 'misgrab' WHERE hash = ?",
    )
    .bind("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    .execute(&state.db)
    .await
    .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 3_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert_eq!(report.grabbed.len(), 1, "report={report:?}");
    let calls = client.add_calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].1.starts_with("bbbbbbbb"),
        "the blocklisted hash must be skipped; grabbed {}",
        calls[0].1
    );
    let url: String =
        sqlx::query_scalar("SELECT source_url FROM grabbed_torrents WHERE hash LIKE 'bbbbbbbb%'")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert!(
        url.starts_with("magnet:?xt="),
        "source_url recorded for Restore: {url}"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_makes_no_add_call_when_only_candidate_is_blocklisted_by_title() {
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "cccccccccccccccccccccccccccccccccccccccc",
        99203,
        "[Group] Blocklist Show - 04 (1080p) [WEB].mkv",
        "1.4 GiB",
        50,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9005;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Blocklist Show").await;
    // A failed row with no hash: blocklisted by title for this series only.
    sqlx::query(
        "INSERT INTO grabbed_torrents (hash, torrent_name, series_id, episode_numbers, state, failure_reason) \
         VALUES ('', ?, ?, '[4]', 'failed', 'misgrab')",
    )
    .bind("[Group] Blocklist Show - 04 (1080p) [WEB].mkv")
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 4_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert!(report.grabbed.is_empty(), "report={report:?}");
    assert!(
        client.add_calls().is_empty(),
        "no add call for a blocklisted title"
    );

    unset_nyaa_base();
}

// ─── Misgrab re-search ───────────────────────────────────────────

/// Poll the recording client until it has seen an add call or the
/// budget runs out. The re-search runs as a detached task after the
/// sweep returns, so the test has to wait for it.
async fn wait_for_add_calls(
    client: &AutoSearchRecordingClient,
    want: usize,
) -> Vec<(String, String)> {
    for _ in 0..200 {
        let calls = client.add_calls();
        if calls.len() >= want {
            return calls;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    client.add_calls()
}

/// Every log row, for assertion messages.
async fn dump_logs(db: &sqlx::SqlitePool) -> String {
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT level, message, detail FROM logs ORDER BY id")
            .fetch_all(db)
            .await
            .unwrap_or_default();
    rows.iter()
        .map(|(l, m, d)| format!("[{l}] {m} | {d}"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn wait_for_log_like(db: &sqlx::SqlitePool, pattern: &str) -> i64 {
    for _ in 0..200 {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE ?")
            .bind(pattern)
            .fetch_one(db)
            .await
            .unwrap();
        if n > 0 {
            return n;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    0
}

/// A grab the verdict already condemned but the sweep has not acted on.
async fn seed_unhandled_misgrab(
    state: &AppState,
    series_id: i64,
    hash: &str,
    title: &str,
    episodes: &[i32],
    is_batch: bool,
) -> i64 {
    let id =
        ryokan::test_support::seed_grabbed_torrent(&state.db, series_id, hash, title, episodes)
            .await;
    sqlx::query("UPDATE grabbed_torrents SET is_batch = ? WHERE id = ?")
        .bind(is_batch as i64)
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
    ryokan::models::grabbed_torrents::stamp_verification(&state.db, id, "misgrab", "{}")
        .await
        .unwrap();
    id
}

const WRONG_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const RIGHT_HASH: &str = "cccccccccccccccccccccccccccccccccccccccc";

fn research_results_page() -> String {
    nyaa_results_page(&format!(
        "{}{}",
        nyaa_row(
            WRONG_HASH,
            99301,
            "[Wrong] Research Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            500,
        ),
        nyaa_row(
            RIGHT_HASH,
            99302,
            "[Right] Research Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            5,
        )
    ))
}

#[tokio::test]
async fn misgrab_sweep_re_searches_a_single_episode_and_grabs_the_next_candidate() {
    let _gate = ENV_LOCK.lock().await;

    // The condemned release still tops the Nyaa page on seeders; the
    // re-search must skip it (it is blocklisted by the remediation)
    // and take the runner-up for the same slot.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(research_results_page()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9006;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Research Show").await;
    let grab_id = seed_unhandled_misgrab(
        &state,
        series_id,
        WRONG_HASH,
        "[Wrong] Research Show - 03 (1080p) [WEB].mkv",
        &[3],
        false,
    )
    .await;
    let client = install_recording_default_torrent_client(&state).await;

    let summary = ryokan::services::misgrab::sweep_once(&state)
        .await
        .expect("sweep runs");
    assert_eq!(
        summary.remediated,
        1,
        "{summary:?}\n{}",
        dump_logs(&state.db).await
    );

    let calls = wait_for_add_calls(&client, 1).await;
    assert_eq!(calls.len(), 1, "the re-search grabs exactly one release");
    assert!(
        calls[0].1.starts_with("cccccccc"),
        "the condemned hash is blocklisted, the runner-up fills the slot; grabbed {}",
        calls[0].1
    );
    assert_eq!(
        wait_for_log_like(
            &state.db,
            "Re-search after misgrab for '[Wrong] Research Show%grabbed 1 release(s)"
        )
        .await,
        1
    );

    // The old row is failed and blocklisted; the new one is pending
    // for the same episode.
    let old = ryokan::models::grabbed_torrents::get_by_id(&state.db, grab_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.state, "failed");
    assert_eq!(old.misgrab_action.as_deref(), Some("removed"));
    let pending = ryokan::models::grabbed_torrents::get_all_pending(&state.db)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].hash, RIGHT_HASH);
    assert_eq!(pending[0].episode_numbers, vec![3]);

    unset_nyaa_base();
}

#[tokio::test]
async fn misgrab_sweep_re_searches_the_whole_series_for_a_batch_grab() {
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(research_results_page()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9007;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Research Show").await;
    // The series search takes its targets from the monitoring rows.
    sqlx::query("UPDATE series SET episodes = 12, monitor_mode = 'all' WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let series_row = ryokan::models::series::get_by_id(&state.db, series_id)
        .await
        .unwrap()
        .unwrap();
    ryokan::services::monitoring::ensure_series_monitoring_rows(&state.db, &series_row)
        .await
        .unwrap();
    seed_unhandled_misgrab(
        &state,
        series_id,
        WRONG_HASH,
        "[Wrong] Research Show - 01-12 (1080p) [WEB]",
        &[1, 2, 3],
        true,
    )
    .await;
    let client = install_recording_default_torrent_client(&state).await;

    let summary = ryokan::services::misgrab::sweep_once(&state)
        .await
        .expect("sweep runs");
    assert_eq!(
        summary.remediated,
        1,
        "{summary:?}\n{}",
        dump_logs(&state.db).await
    );

    // A batch grab re-searches the series, not one slot: the sweep
    // takes whatever the series search can fill (here episode 3, the
    // only release the page offers) and never the blocklisted hash.
    let calls = wait_for_add_calls(&client, 1).await;
    assert!(!calls.is_empty(), "the series re-search grabs something");
    assert!(
        calls.iter().all(|(_, hash)| !hash.starts_with("aaaaaaaa")),
        "the condemned hash is never re-grabbed: {calls:?}"
    );
    assert_eq!(
        wait_for_log_like(
            &state.db,
            "Re-search after misgrab for '[Wrong] Research Show - 01-12%grabbed % release(s)"
        )
        .await,
        1
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn misgrab_sweep_stops_re_searching_after_the_loop_breaker() {
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(research_results_page()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9008;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Research Show").await;
    // Three misgrabs already handled today for this series ...
    for (i, hash) in [
        "1111111111111111111111111111111111111111",
        "2222222222222222222222222222222222222222",
        "3333333333333333333333333333333333333333",
    ]
    .iter()
    .enumerate()
    {
        let id = seed_unhandled_misgrab(
            &state,
            series_id,
            hash,
            &format!("[Wrong{i}] Research Show - 03 (1080p) [WEB].mkv"),
            &[3],
            false,
        )
        .await;
        sqlx::query(
            "UPDATE grabbed_torrents SET state = 'failed', misgrab_action = 'removed' WHERE id = ?",
        )
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
    }
    // ... and a fourth the sweep is about to act on.
    let fourth = seed_unhandled_misgrab(
        &state,
        series_id,
        WRONG_HASH,
        "[Wrong] Research Show - 03 (1080p) [WEB].mkv",
        &[3],
        false,
    )
    .await;
    let client = install_recording_default_torrent_client(&state).await;

    let summary = ryokan::services::misgrab::sweep_once(&state)
        .await
        .expect("sweep runs");
    assert_eq!(
        summary.remediated,
        1,
        "removal still happens; {summary:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(
        wait_for_log_like(&state.db, "Not re-searching after misgrab%").await,
        1,
        "the loop breaker logs why\n{}",
        dump_logs(&state.db).await
    );
    // Give a stray re-search every chance to show up before asserting
    // it never did.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        client.add_calls().is_empty(),
        "no re-search after {} misgrabs in a day",
        ryokan::services::misgrab::RESEARCH_LOOP_BREAKER
    );
    let old = ryokan::models::grabbed_torrents::get_by_id(&state.db, fourth)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.state, "failed");

    unset_nyaa_base();
}

// ─── Alternate titles are primary aliases ────────────────────────

#[tokio::test]
async fn alternate_title_drives_the_queries_and_counts_as_exact() {
    let _gate = ENV_LOCK.lock().await;

    // The only release on offer names the show the way one group does,
    // not the way AniList does. With that name on the series row as an
    // alternate title, the search must ask Nyaa for it (a query that
    // carries the alternate name) and take the release as an exact
    // match, cache or no cache.
    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "dddddddddddddddddddddddddddddddddddddddd",
        99401,
        "[Group] Nickname Show - 03 (1080p) [WEB].mkv",
        "1.4 GiB",
        40,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .and(query_param("q", "Nickname Show 03"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9009;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Official Long Title").await;
    sqlx::query("UPDATE series SET alternate_titles = 'Nickname Show' WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 3_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert_eq!(report.grabbed.len(), 1, "report={report:?}");
    assert!(
        report.grabbed[0].release_title.contains("Nickname Show"),
        "{report:?}"
    );
    let calls = client.add_calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1.starts_with("dddddddd"));

    // The alternate title was asked for by name, as a primary query.
    let asked: Vec<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "q")
                .map(|(_, v)| v.into_owned())
        })
        .collect();
    assert!(
        asked.iter().any(|q| q.starts_with("Nickname Show")),
        "queries sent: {asked:?}"
    );

    // Provenance says verbatim through the alternate title.
    let kind: String = sqlx::query_scalar(
        "SELECT match_kind FROM episode_grab_history WHERE series_id = ? AND episode_number = 3",
    )
    .bind(series_id)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(kind, "verbatim");

    unset_nyaa_base();
}

// ─── Ids that collide across numberings ──────────────────────────
//
// The search entry points read an id as a library (internal) id
// first and only then as an AniList id. A library whose first row is
// another show makes AniList id 1 (Cowboy Bebop) collide with it, so
// a caller that passes an AniList id searches the other show's titles.

/// "Decoy Show" at internal id 1, then "Research Show" with AniList id
/// 1 (internal id 2), every episode monitored. Returns Research Show's
/// library id.
async fn seed_research_show_behind_a_decoy(state: &AppState) -> i64 {
    let decoy = seed_series_with_cache(state, 9100, "Decoy Show").await;
    assert_eq!(decoy, 1, "the decoy holds internal id 1");
    let series_id = seed_series_with_cache(state, 1, "Research Show").await;
    sqlx::query("UPDATE series SET episodes = 12, monitor_mode = 'all' WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let series_row = ryokan::models::series::get_by_id(&state.db, series_id)
        .await
        .unwrap()
        .unwrap();
    ryokan::services::monitoring::ensure_series_monitoring_rows(&state.db, &series_row)
        .await
        .unwrap();
    series_id
}

#[tokio::test]
async fn misgrab_re_search_searches_the_series_its_anilist_id_collides_with_no_more() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(research_results_page()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    // One episode takes the episode search, a batch the series search.
    for (title, episodes, is_batch) in [
        (
            "[Wrong] Research Show - 03 (1080p) [WEB].mkv",
            &[3][..],
            false,
        ),
        (
            "[Wrong] Research Show - 01-12 (1080p) [WEB]",
            &[1, 2, 3][..],
            true,
        ),
    ] {
        let state = build_state().await;
        let series_id = seed_research_show_behind_a_decoy(&state).await;
        seed_unhandled_misgrab(&state, series_id, WRONG_HASH, title, episodes, is_batch).await;
        let client = install_recording_default_torrent_client(&state).await;

        let summary = ryokan::services::misgrab::sweep_once(&state)
            .await
            .expect("sweep runs");
        assert_eq!(summary.remediated, 1, "{summary:?}");

        // Searching the decoy's titles finds nothing on this page.
        let calls = wait_for_add_calls(&client, 1).await;
        assert_eq!(
            calls.len(),
            1,
            "batch={is_batch}: Research Show is searched\n{}",
            dump_logs(&state.db).await
        );
        assert!(calls[0].1.starts_with("cccccccc"), "{calls:?}");
    }

    unset_nyaa_base();
}

#[tokio::test]
async fn wanted_search_searches_the_listed_series_not_the_row_its_anilist_id_names() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(research_results_page()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let series_id = seed_research_show_behind_a_decoy(&state).await;
    let client = install_recording_default_torrent_client(&state).await;

    let response = ryokan::handlers::wanted::search(
        axum::extract::State(state.clone()),
        axum::extract::Query(AutoSearchQuery::default()),
        axum::Json(ryokan::handlers::wanted::WantedSearchRequest {
            series_ids: vec![series_id],
            tab: None,
        }),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);

    // The decoy's titles find nothing on this page; Research Show's
    // episode 3 is there.
    assert_eq!(
        wait_for_log_like(&state.db, "Searched 1 series, grabbed 1 release").await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);

    unset_nyaa_base();
}

// ─── Wanted search and a download client that cannot be reached ──

/// A client that could not be reached: every add fails as qBittorrent's
/// does with nothing listening. Its test answers the first
/// `answered_tests` times, then fails the same way.
struct UnreachableClient {
    answered_tests: usize,
    tests: std::sync::atomic::AtomicUsize,
    adds: std::sync::atomic::AtomicUsize,
}

const UNREACHABLE: &str =
    "qbit login failed: error sending request for url (http://127.0.0.1:9/api/v2/auth/login)";

#[async_trait]
impl DownloadClient for UnreachableClient {
    async fn test(&self) -> Result<String, String> {
        let n = self.tests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.answered_tests {
            return Ok("v5.1.4".into());
        }
        Err(UNREACHABLE.into())
    }
    async fn add_torrent(&self, _url: &str, _info_hash: &str) -> Result<AddOutcome, String> {
        self.adds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(UNREACHABLE.into())
    }
    async fn add_torrent_with_file_filter(
        &self,
        _url: &str,
        _hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        self.adds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(UNREACHABLE.into())
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(vec![])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(vec![])
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
        Ok(())
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        _files: &[usize],
        _wanted: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
}

/// Alpha Show and Beta Show, every episode monitored and none on disk,
/// behind a Nyaa page with episode 3 of each, and an unreachable client
/// whose test answers `answered_tests` times. Returns the two series
/// ids and the client; `expected_nyaa_requests` is checked on drop.
async fn wanted_search_fixture(
    answered_tests: usize,
    expected_nyaa_requests: impl Into<wiremock::Times>,
) -> (
    MockServer,
    AppState,
    [i64; 2],
    std::sync::Arc<UnreachableClient>,
) {
    let server = MockServer::start().await;
    let page = nyaa_results_page(&format!(
        "{}{}",
        nyaa_row(
            "dddddddddddddddddddddddddddddddddddddddd",
            99401,
            "[Grp] Alpha Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            50,
        ),
        nyaa_row(
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            99402,
            "[Grp] Beta Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            50,
        ),
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(page))
        .expect(expected_nyaa_requests)
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let mut ids = [0; 2];
    for (slot, (anilist_id, title)) in ids
        .iter_mut()
        .zip([(9201, "Alpha Show"), (9202, "Beta Show")])
    {
        let id = seed_series_with_cache(&state, anilist_id, title).await;
        sqlx::query("UPDATE series SET episodes = 12, monitor_mode = 'all' WHERE id = ?")
            .bind(id)
            .execute(&state.db)
            .await
            .unwrap();
        let row = ryokan::models::series::get_by_id(&state.db, id)
            .await
            .unwrap()
            .unwrap();
        ryokan::services::monitoring::ensure_series_monitoring_rows(&state.db, &row)
            .await
            .unwrap();
        *slot = id;
    }
    let client = std::sync::Arc::new(UnreachableClient {
        answered_tests,
        tests: std::sync::atomic::AtomicUsize::new(0),
        adds: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut clients: std::collections::HashMap<i64, std::sync::Arc<dyn DownloadClient>> =
        std::collections::HashMap::new();
    clients.insert(1, client.clone() as std::sync::Arc<dyn DownloadClient>);
    *state.download_clients.write().await = std::sync::Arc::new(DownloadClientPool {
        clients,
        default_torrent_id: Some(1),
        default_usenet_id: None,
    });
    (server, state, ids, client)
}

async fn start_wanted_search(state: &AppState, series_ids: [i64; 2]) {
    let response = ryokan::handlers::wanted::search(
        axum::extract::State(state.clone()),
        axum::extract::Query(AutoSearchQuery::default()),
        axum::Json(ryokan::handlers::wanted::WantedSearchRequest {
            series_ids: series_ids.to_vec(),
            tab: None,
        }),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
}

#[tokio::test]
async fn wanted_search_stops_at_the_first_series_the_client_could_not_take() {
    // The client answered the check before the first series, then
    // could not be reached. Before, every later series was searched
    // in full and failed the same way.
    let _gate = ENV_LOCK.lock().await;
    let (server, state, ids, client) = wanted_search_fixture(1, 1..).await;
    start_wanted_search(&state, ids).await;
    assert_eq!(
        wait_for_log_like(
            &state.db,
            "Searched 1 of 2 series, grabbed 0 releases, 1 failed. \
             The search stopped because the download client could not be reached."
        )
        .await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.adds.load(std::sync::atomic::Ordering::SeqCst), 1);
    let queries = received_queries(&server).await;
    assert!(
        queries.iter().any(|q| q.contains("Alpha Show")),
        "{queries:?}"
    );
    assert!(
        !queries.iter().any(|q| q.contains("Beta Show")),
        "{queries:?}"
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn wanted_search_with_no_client_reachable_searches_nothing() {
    let _gate = ENV_LOCK.lock().await;
    let (server, state, ids, client) = wanted_search_fixture(0, 0).await;
    start_wanted_search(&state, ids).await;
    assert_eq!(
        wait_for_log_like(
            &state.db,
            "Searched 0 of 2 series, grabbed 0 releases. \
             The search stopped because the download client could not be reached."
        )
        .await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.adds.load(std::sync::atomic::Ordering::SeqCst), 0);
    server.verify().await;
    unset_nyaa_base();
}

/// The `q` of every search Nyaa was sent, in order.
async fn received_queries(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "q")
                .map(|(_, v)| v.into_owned())
        })
        .collect()
}

#[tokio::test]
async fn an_untracked_series_page_searches_by_its_anilist_id() {
    // `/series/1?by=anilist` is Research Show's page while it is not in
    // the library; the decoy holds internal id 1. The page's searches
    // post the AniList id with `by=anilist`; read as an internal id it
    // searched the decoy.
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(research_results_page()))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    // The series search adds Research Show, which starts its hydration.
    set_provider_bases(&server.uri());

    let state = build_state().await;
    let decoy = seed_series_with_cache(&state, 9100, "Decoy Show").await;
    assert_eq!(decoy, 1, "the decoy holds internal id 1");
    ryokan::models::metadata_cache::upsert_provider(
        &state.db,
        1,
        None,
        &detail_for(1, "Research Show"),
    )
    .await
    .unwrap();
    let client = install_recording_default_torrent_client(&state).await;
    let by_anilist = || {
        axum::extract::Query(AutoSearchQuery {
            by: Some("anilist".into()),
            ..AutoSearchQuery::default()
        })
    };

    let axum::response::Json(report) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(1),
        by_anilist(),
    )
    .await
    .expect("series search");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert!(report.grabbed[0].release_title.contains("Research Show"));

    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((1, 3)),
        by_anilist(),
    )
    .await
    .expect("episode search");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert!(report.grabbed[0].release_title.contains("Research Show"));
    assert_eq!(client.add_calls().len(), 2);

    unset_nyaa_base();
    unset_provider_bases();
}

/// Nyaa answers with Research Show's two releases, and the fake client
/// is the torrent default. Research Show (AniList 1) is in the provider
/// cache and not in the library.
async fn untracked_research_show(
    server: &MockServer,
) -> (AppState, std::sync::Arc<AutoSearchRecordingClient>) {
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(research_results_page()))
        .mount(server)
        .await;
    set_nyaa_base(&server.uri());
    set_provider_bases(&server.uri());
    let state = build_state().await;
    ryokan::models::metadata_cache::upsert_provider(
        &state.db,
        1,
        None,
        &detail_for(1, "Research Show"),
    )
    .await
    .unwrap();
    let client = install_recording_default_torrent_client(&state).await;
    (state, client)
}

async fn search_untracked_research_show(
    state: &AppState,
) -> ryokan::services::auto_search::AutoSearchReport {
    let axum::response::Json(report) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(1),
        axum::extract::Query(AutoSearchQuery {
            by: Some("anilist".into()),
            ..AutoSearchQuery::default()
        }),
    )
    .await
    .expect("series search");
    report
}

#[tokio::test]
async fn a_search_of_a_series_outside_the_library_adds_it_when_it_grabs() {
    // f24: the toolbar search on the page of a series that is not in the
    // library sent its picks to the client and recorded nothing: no
    // series, no grab row, no tags. The downloads finished in the client
    // and were never imported, and the page went on showing every
    // episode Missing beside "Add to library".
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let (state, client) = untracked_research_show(&server).await;

    let report = search_untracked_research_show(&state).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(client.add_calls().len(), 1);

    let series_id: Option<i64> = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = 1")
        .fetch_optional(&state.db)
        .await
        .unwrap();
    let series_id = series_id.expect("the series is in the library once a release was taken");
    let grab: (i64, String, String) = sqlx::query_as(
        "SELECT series_id, state, episode_numbers FROM grabbed_torrents WHERE hash = ?",
    )
    .bind(&client.add_calls()[0].1)
    .fetch_one(&state.db)
    .await
    .expect("the download has a grab row");
    assert_eq!(grab, (series_id, "pending".to_string(), "[3]".to_string()));
    let tag: String = sqlx::query_scalar(
        "SELECT state FROM episode_quality_tags WHERE series_id = ? AND episode_number = 3",
    )
    .bind(series_id)
    .fetch_one(&state.db)
    .await
    .expect("the episode is marked as downloading");
    assert_eq!(tag, "grabbed");

    unset_nyaa_base();
    unset_provider_bases();
}

#[tokio::test]
async fn a_bare_id_with_no_library_row_adds_no_series() {
    // A library id whose series was removed reads as an AniList id (the
    // resolver's fallback), which is some other anime. Only a request
    // that says `by=anilist` names an entry outside the library on
    // purpose, and only that one adds it.
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let (state, client) = untracked_research_show(&server).await;

    let axum::response::Json(report) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(1),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("series search");
    assert_eq!(report.grabbed.len(), 1, "as before: {report:?}");
    assert_eq!(client.add_calls().len(), 1);
    let series: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(series, 0);

    unset_nyaa_base();
    unset_provider_bases();
}

#[tokio::test]
async fn a_removed_series_id_searches_no_other_series() {
    // Review note: a page left open on a removed series. Its library id
    // is another library series' AniList id (One Piece is 21), and the
    // series search looked it up as one after the resolver had refused
    // to: releases of a show nobody asked about were grabbed.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Grp] Classic Show - 03 (1080p) [WEB].mkv", 0x8921)]).await;
    let state = build_state().await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    let removed = seed_series_with_cache(&state, 9892, "Removed Show").await;
    let classic = seed_series_with_cache(&state, removed, "Classic Show").await;
    assert_ne!(removed, classic);
    ryokan::models::monitoring::set_episode_monitored(&state.db, classic, 3, true)
        .await
        .unwrap();
    sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(removed)
        .execute(&state.db)
        .await
        .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let (status, message) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(removed),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect_err("the series is gone");
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
    assert!(message.contains("no longer in the library"), "{message}");
    let (status, _) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((removed, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect_err("the series is gone");
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
    assert!(client.add_calls().is_empty(), "{:?}", client.add_calls());

    // Named as an AniList id it is the classic, on purpose.
    let axum::response::Json(report) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(removed),
        axum::extract::Query(AutoSearchQuery {
            by: Some("anilist".into()),
            ..AutoSearchQuery::default()
        }),
    )
    .await
    .expect("series search");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    unset_nyaa_base();
}

#[tokio::test]
async fn a_search_that_finds_nothing_adds_no_series() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let state = build_state().await;
    ryokan::models::metadata_cache::upsert_provider(
        &state.db,
        1,
        None,
        &detail_for(1, "Research Show"),
    )
    .await
    .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let report = search_untracked_research_show(&state).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert!(client.add_calls().is_empty());
    let series: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(
        series, 0,
        "a search that takes nothing leaves the library as it was"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn a_search_outside_the_library_adds_nothing_with_auto_add_off() {
    // "Add the series to the library when grabbing from Search", off:
    // the release goes to the client and the series is not tracked, as
    // that setting says.
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let (state, client) = untracked_research_show(&server).await;
    let cfg = Config {
        manual_search_auto_add: false,
        ..default_config()
    };
    ryokan::models::config::save_config(&state.db, &cfg)
        .await
        .unwrap();

    let report = search_untracked_research_show(&state).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(client.add_calls().len(), 1);
    let series: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(series, 0);

    unset_nyaa_base();
    unset_provider_bases();
}

#[tokio::test]
async fn interactive_batch_list_offers_unnumbered_packs_and_the_auto_grab_does_not() {
    // `[UTW] Angel Beats! [BD][h264-720p AC3]` names the series and
    // nothing of what it holds: usually the whole series, sometimes a
    // movie or one file. The interactive batch list offers it (its grab
    // opens the file picker); the automatic batch grab never takes it.
    // A weekly, a movie, a sequel named by its subtitle and a title
    // giving another year are no pack of this series.
    use ryokan::services::auto_search::{BatchList, collect_scored_batches_for_target};
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    let rows = [
        (1, "[UTW] Test Show [BD][h264-720p AC3]"),
        (2, "[Group] Test Show (01-12) [BD 1080p]"),
        (3, "[Group] Test Show - 05 (1080p) [WEB].mkv"),
        (4, "[Group] Test Show The Movie [BD 1080p]"),
        (5, "[UTW] Test Show Another Story [BD][h264-720p AC3]"),
        // A remake's year: the series aired in 2024.
        (6, "[UTW] Test Show (2009) [BD][h264-720p AC3]"),
    ]
    .iter()
    .map(|(n, title)| nyaa_row(&format!("{n:040x}"), 9000 + n, title, "8.0 GiB", 20))
    .collect::<String>();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let detail = detail_for(1002, "Test Show");
    let cfg = default_config();
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let titles = |list: BatchList| {
        let (state, detail, cfg, cfs) = (&state, &detail, &cfg, &cfs);
        async move {
            let results = collect_scored_batches_for_target(
                &state.db,
                detail,
                cfg,
                &SearchTarget::Single,
                cfs,
                &state.indexers,
                list,
            )
            .await;
            assert!(results.iter().all(|r| r.is_batch), "{results:?}");
            let mut titles: Vec<String> = results.into_iter().map(|r| r.title).collect();
            titles.sort();
            titles
        }
    };

    assert_eq!(
        titles(BatchList::Interactive).await,
        vec![
            "[Group] Test Show (01-12) [BD 1080p]".to_string(),
            "[UTW] Test Show [BD][h264-720p AC3]".to_string(),
        ]
    );
    assert_eq!(
        titles(BatchList::AutoGrab).await,
        vec!["[Group] Test Show (01-12) [BD 1080p]".to_string()]
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn a_queued_pack_skips_only_the_episodes_it_covers() {
    // Issue #300: a pack found for an early target ended the whole
    // series search ("Season pack queued; stopping episode search"),
    // so an episode the pack does not hold was never searched. The
    // pack now skips the targets it covers and the rest still run.
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let rows = [
        nyaa_row(
            &format!("{:040x}", 0x300a),
            30001,
            "[Group] Pack Show - 01-03 [BD 1080p]",
            "6.0 GiB",
            40,
        ),
        nyaa_row(
            &format!("{:040x}", 0x300b),
            30002,
            "[Group] Pack Show - 06 (1080p) [WEB].mkv",
            "1.4 GiB",
            40,
        ),
        nyaa_row(
            &format!("{:040x}", 0x300c),
            30003,
            "[Group] Pack Show - 05 [BD 1080p].mkv",
            "2.0 GiB",
            40,
        ),
    ]
    .concat();
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9300;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Pack Show").await;
    // Episodes 1, 2 and 5 are on disk below the cutoff, so they are
    // upgrade targets, searched after the missing episode 6; an
    // upgrade target takes a pack (the issue's case).
    let media_root = tempfile::tempdir().unwrap();
    let folder = media_root.path().join("Pack Show");
    std::fs::create_dir_all(&folder).unwrap();
    for ep in [1, 2, 5] {
        std::fs::write(
            folder.join(format!("Pack Show - {ep:02} (720p) [WEB].mkv")),
            b"x",
        )
        .unwrap();
    }
    let cfg = Config {
        media_root: media_root.path().to_string_lossy().into_owned(),
        cutoff_source: "bluray".into(),
        cutoff_resolution: "1080".into(),
        ..default_config()
    };
    ryokan::models::config::save_config(&state.db, &cfg)
        .await
        .unwrap();
    for ep in [1, 2, 5, 6] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, ep, true)
            .await
            .unwrap();
    }
    let client = install_recording_default_torrent_client(&state).await;

    let axum::response::Json(report) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("series search");

    let titles: Vec<&str> = report
        .grabbed
        .iter()
        .map(|h| h.release_title.as_str())
        .collect();
    assert_eq!(
        titles,
        [
            "[Group] Pack Show - 06 (1080p) [WEB].mkv",
            "[Group] Pack Show - 01-03 [BD 1080p]",
            // Searched after the pack: it used to end the search here.
            "[Group] Pack Show - 05 [BD 1080p].mkv",
        ],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 3);
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s == "Skipped 1 episode search that a queued release already covers"),
        "episode 2 is in the pack: {report:?}"
    );

    unset_nyaa_base();
}

/// A sequel cour beside a first season, in the metadata caches the
/// 12-hour sweep fills (`identify::load_franchise` reads them).
async fn seed_sequel_in_caches(db: &sqlx::SqlitePool, first: &AnimeDetail, sequel: &AnimeDetail) {
    seed_related_in_caches(db, first, sequel, "SEQUEL").await;
}

/// `first` and `other` in the metadata caches, `other` related to `first`
/// as `relation`.
async fn seed_related_in_caches(
    db: &sqlx::SqlitePool,
    first: &AnimeDetail,
    sequel: &AnimeDetail,
    relation: &str,
) {
    let mut first = first.clone();
    first.relations = vec![ryokan::services::anilist::RelatedEntry {
        id: sequel.id,
        id_mal: None,
        title_romaji: sequel.title_romaji.clone(),
        title_english: sequel.title_english.clone(),
        title_native: sequel.title_native.clone(),
        cover_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: String::new(),
        episodes: sequel.episodes,
        relation_type: relation.into(),
        season_year: sequel.season_year,
        media_type: "ANIME".into(),
    }];
    for d in [&first, sequel] {
        ryokan::models::local_metadata::replace_relations_for_provider(db, d.id, d)
            .await
            .unwrap();
        ryokan::models::metadata_cache::upsert_provider(db, d.id, None, d)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn auto_search_episode_handler_skips_a_release_another_entry_fits_better() {
    let _gate = ENV_LOCK.lock().await;

    // The release contains the series' name verbatim, but its names are
    // the sequel's in full: `identify` vetoes it for the first season,
    // and the report says which entry it looked like instead of
    // advising an alternate title.
    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "1212121212121212121212121212121212121212",
        99201,
        "[SubsPlease] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 06 (1080p) [ABCD1234].mkv",
        "1.4 GiB",
        200,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 9101;
    let state = build_state().await;
    let _series_id = seed_series_with_cache(&state, anilist_id, "Jujutsu Kaisen").await;
    let mut sequel = detail_for(9102, "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen");
    sequel.season_year = Some(2026);
    seed_sequel_in_caches(
        &state.db,
        &detail_for(anilist_id, "Jujutsu Kaisen"),
        &sequel,
    )
    .await;
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 6_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert!(report.grabbed.is_empty(), "report={report:?}");
    assert!(client.add_calls().is_empty());
    let note = report
        .skipped
        .iter()
        .find(|s| s.contains("fit another entry of it better"))
        .unwrap_or_else(|| panic!("report should name the other entry; report={report:?}"));
    assert!(
        note.contains("looks like Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen"),
        "{note}"
    );
    assert!(!note.contains("alternate title"), "{note}");

    unset_nyaa_base();
}

/// Hunter x Hunter 2011 tracked with the alternate title `Hunter x
/// Hunter`, and `[DP] Hunter x Hunter - 003`: the name is the 1999
/// series' exactly and, through the alternate, the 2011 one's too.
/// Returns the report and the number of grabs.
async fn search_hxh_2011_episode_3(track_1999: bool) -> (Vec<String>, usize) {
    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "3434343434343434343434343434343434343434",
        99301,
        "[DP] Hunter x Hunter - 003 [Multi Subs][BDRip][1080p]",
        "1.4 GiB",
        200,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let mut hxh_2011 = detail_for(11061, "HUNTER×HUNTER (2011)");
    hxh_2011.title_english = "Hunter x Hunter (2011)".into();
    hxh_2011.episodes = Some(148);
    hxh_2011.season_year = Some(2011);
    let mut hxh_1999 = detail_for(136, "HUNTER×HUNTER");
    hxh_1999.title_english = "Hunter x Hunter".into();
    hxh_1999.episodes = Some(62);
    hxh_1999.season_year = Some(1999);

    let series_id =
        ryokan::test_support::seed_series(&state.db, 11061, "HUNTER×HUNTER (2011)").await;
    ryokan::models::metadata_cache::upsert(&state.db, series_id, 11061, None, &hxh_2011)
        .await
        .unwrap();
    sqlx::query("UPDATE series SET alternate_titles = 'Hunter x Hunter' WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    if track_1999 {
        ryokan::test_support::seed_series(&state.db, 136, "HUNTER×HUNTER").await;
    }
    seed_related_in_caches(&state.db, &hxh_2011, &hxh_1999, "ALTERNATIVE").await;
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((11061_i64, 3_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    unset_nyaa_base();
    (report.skipped, client.add_calls().len())
}

#[tokio::test]
async fn auto_search_skips_a_release_another_tracked_series_fits_as_well() {
    let _gate = ENV_LOCK.lock().await;

    // Only the 2011 series tracked: the tie is with an entry the library
    // doesn't have (Sonarr never sees it), and the release is grabbed.
    let (_, grabs) = search_hxh_2011_episode_3(false).await;
    assert_eq!(grabs, 1);

    // Both tracked: Sonarr's ambiguous release, which neither takes
    // automatically. The report says which series it also fits.
    let (skipped, grabs) = search_hxh_2011_episode_3(true).await;
    assert_eq!(grabs, 0, "{skipped:?}");
    let note = skipped
        .iter()
        .find(|s| s.contains("fit another series in the library just as well"))
        .unwrap_or_else(|| panic!("report should name the other series: {skipped:?}"));
    assert!(note.contains("(also HUNTER×HUNTER)"), "{note}");
}

#[tokio::test]
async fn auto_search_episode_handler_takes_the_sequels_absolute_number_with_the_franchise_loaded() {
    let _gate = ENV_LOCK.lock().await;

    // The same franchise from the sequel's side: `Jujutsu Kaisen - 18`
    // is past the first season's twelve, so it is the sequel's sixth,
    // and identify keeps it (the old franchise pass ran with no sibling
    // guard at all to let these through).
    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "3434343434343434343434343434343434343434",
        99202,
        "[SubsPlease] Jujutsu Kaisen - 18 (1080p) [ABCD1234].mkv",
        "1.4 GiB",
        200,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let first = detail_for(9111, "Jujutsu Kaisen");
    let mut sequel = detail_for(9112, "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen");
    sequel.season_year = Some(2026);
    let state = build_state().await;
    let series_id =
        seed_series_with_cache(&state, 9112, "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen").await;
    sqlx::query("UPDATE series SET cumulative_prior_episodes = 12 WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    seed_sequel_in_caches(&state.db, &first, &sequel).await;
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((9112, 6_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert_eq!(report.grabbed.len(), 1, "report={report:?}");
    assert_eq!(client.add_calls().len(), 1);
    let detail: String = sqlx::query_scalar(
        "SELECT detail FROM logs WHERE message LIKE 'Grabbed: %' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(detail.contains("identity=target"), "{detail}");

    unset_nyaa_base();
}

/// A target and its relatives, by relation, in the metadata caches.
async fn seed_relatives_in_caches(
    db: &sqlx::SqlitePool,
    target: &AnimeDetail,
    relatives: &[(&AnimeDetail, &str)],
) {
    let mut target = target.clone();
    target.relations = relatives
        .iter()
        .map(|(rel, relation)| ryokan::services::anilist::RelatedEntry {
            id: rel.id,
            id_mal: None,
            title_romaji: rel.title_romaji.clone(),
            title_english: rel.title_english.clone(),
            title_native: rel.title_native.clone(),
            cover_url: String::new(),
            format: rel.format.clone(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: rel.episodes,
            relation_type: (*relation).into(),
            season_year: rel.season_year,
            media_type: "ANIME".into(),
        })
        .collect();
    ryokan::models::local_metadata::replace_relations_for_provider(db, target.id, &target)
        .await
        .unwrap();
    ryokan::models::metadata_cache::upsert_provider(db, target.id, None, &target)
        .await
        .unwrap();
    for (rel, _) in relatives {
        ryokan::models::metadata_cache::upsert_provider(db, rel.id, None, rel)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn find_all_for_target_labels_a_rival_and_drops_one_its_names_give_away() {
    let _gate = ENV_LOCK.lock().await;

    // For the 2001 series: its own release, the 2019 remake's (the year
    // fits only the remake: kept, labeled, scored below), and a sequel
    // named by its subtitle (dropped, as the sibling guard did).
    let server = MockServer::start().await;
    let html = nyaa_results_page(&format!(
        "{}{}{}",
        nyaa_row(
            "5656565656565656565656565656565656565656",
            99301,
            "[Leopard-Raws] Fruits Basket (2019) - 05 (TX 1280x720 x264 AAC).mp4",
            "400 MiB",
            300,
        ),
        nyaa_row(
            "7878787878787878787878787878787878787878",
            99302,
            "[Group] Fruits Basket - 05 (1080p) [WEB].mkv",
            "1.4 GiB",
            20,
        ),
        nyaa_row(
            "9090909090909090909090909090909090909090",
            99303,
            "[Group] Fruits Basket The Final - 05 (1080p) [WEB].mkv",
            "1.4 GiB",
            50,
        ),
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let mut original = detail_for(9301, "Fruits Basket");
    original.season_year = Some(2001);
    original.end_year = Some(2001);
    let mut remake = detail_for(9302, "Fruits Basket (2019)");
    remake.season_year = Some(2019);
    remake.end_year = Some(2019);
    let mut finale = detail_for(9303, "Fruits Basket: The Final");
    finale.season_year = Some(2021);
    finale.end_year = Some(2021);
    let state = build_state().await;
    seed_relatives_in_caches(
        &state.db,
        &original,
        &[(&remake, "ALTERNATIVE"), (&finale, "SEQUEL")],
    )
    .await;

    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let results = find_all_for_target(
        &state.db,
        &original,
        &default_config(),
        &SearchTarget::Episode(5),
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    let titles: Vec<&str> = results.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(titles.len(), 2, "{titles:?}");
    assert!(
        titles[0].starts_with("[Group] Fruits Basket - 05"),
        "{titles:?}"
    );
    assert!(titles[1].starts_with("[Leopard-Raws]"), "{titles:?}");
    let rival = results[1]
        .match_provenance
        .as_ref()
        .and_then(|p| p.identity.as_ref())
        .expect("the remake's release carries the verdict");
    assert_eq!(rival.looks_like(), Some("Fruits Basket (2019)"));
    assert!(
        results[1]
            .score_breakdown
            .iter()
            .any(|p| p.label == "Franchise identity" && p.delta < 0),
        "{:?}",
        results[1].score_breakdown
    );

    unset_nyaa_base();
}

/// #303: a split part (Steel Ball Run 2nd - 3rd STAGE, offset 1 from 1st
/// STAGE, absolute only) queries the number its releases carry, and the
/// list keeps only the release that is really the episode. Every pass
/// that names an episode has to use it: `Steel Ball Run 06` would fetch
/// episode 5's release, and episode 6's would never be on the page.
#[tokio::test]
async fn find_all_for_target_queries_a_split_part_by_its_absolute_number() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let rows = [
        nyaa_row(
            "1111111111111111111111111111111111111111",
            7007,
            "[Erai-raws] Steel Ball Run - 07 [1080p NF WEB-DL AVC AAC]",
            "1.3 GiB",
            50,
        ),
        nyaa_row(
            "2222222222222222222222222222222222222222",
            6006,
            "[Erai-raws] Steel Ball Run - 06 [1080p NF WEB-DL AVC AAC]",
            "1.3 GiB",
            50,
        ),
    ]
    .concat();
    Mock::given(method("GET"))
        .and(query_param("q", "Steel Ball Run 07"))
        .respond_with(Listing(nyaa_results_page(&rows)))
        .expect(1..)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(query_param("q", "Steel Ball Run 06"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page("")))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 210482, "Steel Ball Run").await;
    sqlx::query(
        "UPDATE series SET format = 'ONA', episodes = 11, cumulative_prior_episodes = 1, \
         cumulative_offset_source = 'split', cumulative_offset_season = 6 WHERE id = ?",
    )
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    let mut detail = detail_for(210482, "Steel Ball Run");
    detail.format = "ONA".into();
    detail.episodes = Some(11);
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let results = find_all_for_target(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Episode(6),
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    let titles: Vec<&str> = results.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(
        titles,
        vec!["[Erai-raws] Steel Ball Run - 07 [1080p NF WEB-DL AVC AAC]"],
        "{titles:?}"
    );

    unset_nyaa_base();
}

// ─── #330: the release group filter ─────────────────────────────

/// Two releases of episode 3: `[Other]` with far more seeders (it scores
/// higher with no group preference), `[Group]` with one.
async fn group_filter_fixture(anilist_id: i64, only_groups: &str) -> (MockServer, AppState) {
    let server = MockServer::start().await;
    let mut rows = String::new();
    rows.push_str(&nyaa_row(
        "a330a330a330a330a330a330a330a330a330a330",
        330,
        "[Other] Filter Show - 03 (1080p).mkv",
        "1.0 GiB",
        500,
    ));
    rows.push_str(&nyaa_row(
        "b330b330b330b330b330b330b330b330b330b330",
        331,
        "[Group] Filter Show - 03 (1080p).mkv",
        "1.0 GiB",
        1,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let state = build_state().await;
    ryokan::test_support::seed_series(&state.db, anilist_id, "Filter Show").await;
    sqlx::query("UPDATE series SET only_groups = ? WHERE anilist_id = ?")
        .bind(only_groups)
        .bind(anilist_id)
        .execute(&state.db)
        .await
        .unwrap();
    (server, state)
}

#[tokio::test]
async fn auto_search_takes_only_a_group_the_series_filter_allows() {
    let _gate = ENV_LOCK.lock().await;
    let (_server, state) = group_filter_fixture(3301, "Group").await;
    let detail = detail_for(3301, "Filter Show");
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let (best, diag) = ryokan::services::auto_search::find_best_for_target_with_diag(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Episode(3),
        false,
        false,
        &cfs,
        &state.indexers,
        None,
        Asked::Automatically,
    )
    .await;
    let best = best.expect("the allowed group's release is picked");
    assert_eq!(best.group, "Group", "the higher-scoring [Other] is refused");
    assert_eq!(
        diag.outside_group_filter,
        vec![(
            "[Other] Filter Show - 03 (1080p).mkv".to_string(),
            "Group not in the group filter: Other".to_string()
        )]
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_reports_releases_the_group_filter_refused() {
    let _gate = ENV_LOCK.lock().await;
    // The strict global list names neither group: nothing is grabbed,
    // and the report says why.
    let (_server, state) = group_filter_fixture(3302, "").await;
    let detail = detail_for(3302, "Filter Show");
    let cfg = Config {
        preferred_groups: "SubsPlease".into(),
        strict_preferred_groups: true,
        ..default_config()
    };
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let (best, diag) = ryokan::services::auto_search::find_best_for_target_with_diag(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Episode(3),
        false,
        false,
        &cfs,
        &state.indexers,
        None,
        Asked::Automatically,
    )
    .await;
    assert!(best.is_none(), "got {best:?}");
    assert_eq!(diag.outside_group_filter.len(), 2, "{diag:?}");
    let message = diag.describe("release").expect("a report line");
    assert!(
        message.contains("2 release(s) came from a group the group filter leaves out"),
        "{message}"
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn interactive_search_lists_refused_groups_below_the_rest() {
    let _gate = ENV_LOCK.lock().await;
    let (_server, state) = group_filter_fixture(3303, "Group").await;
    let detail = detail_for(3303, "Filter Show");
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let results = find_all_for_target(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Episode(3),
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    let groups: Vec<&str> = results.iter().map(|r| r.group.as_str()).collect();
    assert_eq!(
        groups,
        ["Group", "Other"],
        "both listed, the refused one last: {results:?}"
    );
    assert!(
        results[1].score > results[0].score,
        "the order is the filter's, not the score's"
    );
    unset_nyaa_base();
}

/// A Nyaa page whose every query answers `rows`, plus the series row with
/// `only_groups`.
async fn mock_every_query(
    rows: &str,
    anilist_id: i64,
    title: &str,
    only_groups: &str,
) -> (MockServer, AppState) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let state = build_state().await;
    ryokan::test_support::seed_series(&state.db, anilist_id, title).await;
    sqlx::query("UPDATE series SET only_groups = ? WHERE anilist_id = ?")
        .bind(only_groups)
        .bind(anilist_id)
        .execute(&state.db)
        .await
        .unwrap();
    (server, state)
}

#[tokio::test]
async fn a_refused_groups_bluray_does_not_skip_the_bd_probe() {
    // The BD probe runs only when no BluRay candidate was found. An
    // unlisted group's BluRay used to count, so the probe that finds the
    // allowed group's BluRay never ran.
    let _gate = ENV_LOCK.lock().await;
    let (server, state) = mock_every_query(
        &nyaa_row(
            "c330c330c330c330c330c330c330c330c330c330",
            340,
            "[Other] Probe Show - 03 (BluRay 1080p).mkv",
            "1.0 GiB",
            500,
        ),
        3310,
        "Probe Show",
        "Judas",
    )
    .await;
    Mock::given(method("GET"))
        .and(query_param("q", "Probe Show bluray"))
        .and(query_param("page", "rss"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(nyaa_results_page(&nyaa_row(
                "d330d330d330d330d330d330d330d330d330d330",
                341,
                "[Judas] Probe Show - 03 (BluRay 1080p).mkv",
                "1.0 GiB",
                5,
            ))),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    let detail = detail_for(3310, "Probe Show");
    let cfg = Config {
        finished_series_quality: "prefer_bd".into(),
        ..default_config()
    };
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let best = ryokan::services::auto_search::find_best_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Episode(3),
        false,
        false,
        &cfs,
        &state.indexers,
        None,
        Asked::Automatically,
    )
    .await;
    assert_eq!(
        best.map(|b| b.group).as_deref(),
        Some("Judas"),
        "the probe ran and found the allowed group's BluRay"
    );
    unset_nyaa_base();
}

fn two_packs() -> String {
    let mut rows = nyaa_row(
        "e330e330e330e330e330e330e330e330e330e330",
        350,
        "[Other] Pack Show 01-12 (1080p) [Batch]",
        "12.0 GiB",
        500,
    );
    rows.push_str(&nyaa_row(
        "f330f330f330f330f330f330f330f330f330f330",
        351,
        "[Group] Pack Show 01-12 (1080p) [Batch]",
        "12.0 GiB",
        1,
    ));
    rows
}

#[tokio::test]
async fn the_batch_auto_grab_takes_only_an_allowed_groups_pack() {
    let _gate = ENV_LOCK.lock().await;
    let (_server, state) = mock_every_query(&two_packs(), 3311, "Pack Show", "Group").await;
    let detail = detail_for(3311, "Pack Show");
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let (best, diag) = ryokan::services::auto_search::find_best_batch_for_target_with_diag(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
    )
    .await;
    assert_eq!(best.map(|b| b.group).as_deref(), Some("Group"));
    assert_eq!(
        diag.outside_group_filter,
        vec![(
            "[Other] Pack Show 01-12 (1080p) [Batch]".to_string(),
            "Group not in the group filter: Other".to_string()
        )]
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn the_interactive_batch_list_keeps_refused_packs_last() {
    use ryokan::services::auto_search::{BatchList, collect_scored_batches_for_target};
    let _gate = ENV_LOCK.lock().await;
    let (_server, state) = mock_every_query(&two_packs(), 3312, "Pack Show", "Group").await;
    let detail = detail_for(3312, "Pack Show");
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let results = collect_scored_batches_for_target(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
        BatchList::Interactive,
    )
    .await;
    let groups: Vec<&str> = results.iter().map(|r| r.group.as_str()).collect();
    assert_eq!(groups, ["Group", "Other"], "{results:?}");
    assert!(results[1].score > results[0].score);
    unset_nyaa_base();
}

#[tokio::test]
async fn the_episode_set_lists_refused_groups_last_within_each_episode() {
    let _gate = ENV_LOCK.lock().await;
    let (_server, state) = group_filter_fixture(3313, "Group").await;
    let detail = detail_for(3313, "Filter Show");
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let hits = ryokan::services::auto_search::find_all_for_episodes(
        &state.db,
        &detail,
        &default_config(),
        &[3],
        &cfs,
        &state.indexers,
    )
    .await;
    let groups: Vec<&str> = hits.iter().map(|h| h.result.group.as_str()).collect();
    assert_eq!(groups, ["Group", "Other"], "{hits:?}");
    assert!(hits[1].result.score > hits[0].result.score);
    unset_nyaa_base();
}

/// A torznab answer holding one release.
fn torznab_feed(title: &str, info_hash: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>{title}</title>
  <guid>guid-{info_hash}</guid>
  <enclosure url="https://tracker.test/dl/{info_hash}.torrent" length="2000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="20"/>
  <torznab:attr name="leechers" value="2"/>
  <torznab:attr name="infohash" value="{info_hash}"/>
  <torznab:attr name="category" value="5070"/>
</item>
</channel>
</rss>"#
    )
}

#[tokio::test]
async fn a_series_search_takes_no_upgrade_from_a_private_tracker_unless_the_series_allows_it() {
    // The series' "Upgrades from private trackers" box was read by the
    // daily upgrade search alone. The series page's search and the
    // Wanted page's reach the same on-disk episodes through this
    // handler, and replaced a file with a private tracker's release
    // whatever the box said.
    let _gate = ENV_LOCK.lock().await;
    // Nyaa has nothing; the tracker has a BluRay of episode 1.
    let nyaa = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&nyaa)
        .await;
    set_nyaa_base(&nyaa.uri());
    let tracker = MockServer::start().await;
    let hash = format!("{:040x}", 0x9400a);
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(torznab_feed(
            "[Group] Tracker Show - 01 [BD 1080p].mkv",
            &hash,
        )))
        .mount(&tracker)
        .await;

    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 9400, "Tracker Show").await;
    // Episode 1 is on disk below the cutoff: an upgrade target.
    let media_root = tempfile::tempdir().unwrap();
    let folder = media_root.path().join("Tracker Show");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("Tracker Show - 01 (720p) [WEB].mkv"), b"x").unwrap();
    let cfg = Config {
        media_root: media_root.path().to_string_lossy().into_owned(),
        cutoff_source: "bluray".into(),
        cutoff_resolution: "1080".into(),
        ..default_config()
    };
    ryokan::models::config::save_config(&state.db, &cfg)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, true)
        .await
        .unwrap();
    // The tracker: private, with a ratio of its own.
    let tracker_url = format!("{}/api", tracker.uri());
    let indexer_id = ryokan::models::indexers::insert(
        &state.db,
        ryokan::models::indexers::IndexerForm {
            name: "Tracker",
            kind: ryokan::models::indexers::KIND_TORZNAB,
            url: &tracker_url,
            api_key: "key",
            priority: 25,
            enabled: true,
            is_private_tracker: true,
            seed_ratio: Some(2.0),
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        },
    )
    .await
    .unwrap();
    ryokan::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
    let client = install_recording_default_torrent_client(&state).await;
    let search = || async {
        let axum::response::Json(report) = auto_search_series(
            axum::extract::State(state.clone()),
            axum::extract::Path(series_id),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await
        .expect("series search");
        report
    };

    // The box is off, as it is for a new series: the file stays.
    let report = search().await;
    assert!(
        report.grabbed.is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert!(
        report.skipped.iter().any(|s| s.contains("private tracker")),
        "the report says why: {report:?}"
    );
    assert!(client.add_calls().is_empty());

    // Ticked: the same search takes it, and the grab carries the
    // tracker's seed rules like any grab from that indexer.
    ryokan::models::series::update_allow_pt_upgrades(&state.db, series_id, true)
        .await
        .unwrap();
    let report = search().await;
    assert_eq!(
        report.grabbed.len(),
        1,
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);
    let row: (Option<i64>, bool) =
        sqlx::query_as("SELECT indexer_id, respect_seed_rules FROM grabbed_torrents")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(row, (Some(indexer_id), true));

    unset_nyaa_base();
}

// ─── The series' BD probe memo, and native-script queries ──────────

/// The `(c, q)` of every search `server` received, in arrival order.
async fn received_searches(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|r| {
            let param = |name: &str| {
                r.url
                    .query_pairs()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.into_owned())
            };
            Some((param("c").unwrap_or_default(), param("q")?))
        })
        .collect()
}

/// How many times each BD-probe query (`quality::bd_probe_queries`) was
/// sent.
fn bd_probe_counts(searches: &[(String, String)]) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for (_, q) in searches {
        if [" bluray", " BD", " BDRip", " remux"]
            .iter()
            .any(|suffix| q.ends_with(suffix))
        {
            *counts.entry(q.clone()).or_insert(0) += 1;
        }
    }
    counts
}

/// Episodes 3 and 4 of a finished series with BD preferred, as the
/// upgrade sweep searches them (one memo for the series, or none).
async fn search_episodes_3_and_4(
    state: &AppState,
    detail: &AnimeDetail,
    memo: Option<&ryokan::services::auto_search::SearchMemo>,
) {
    let cfg = Config {
        finished_series_quality: "prefer_bd".into(),
        ..default_config()
    };
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    for ep in [3, 4] {
        ryokan::services::auto_search::find_best_for_target(
            &state.db,
            detail,
            &cfg,
            &SearchTarget::Episode(ep),
            true,
            true,
            &cfs,
            &state.indexers,
            memo,
            Asked::Automatically,
        )
        .await;
    }
}

#[tokio::test]
async fn one_memo_sends_each_bd_probe_query_once_for_the_series() {
    // The BD probe never names the episode, so every target of a series
    // sent the same probe queries: twice here, 13 times for a 13-episode
    // upgrade sweep. A memo the targets share sends each once, to Nyaa
    // and to the indexers.
    use std::sync::Arc;
    let _gate = ENV_LOCK.lock().await;
    let nyaa = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&nyaa)
        .await;
    set_nyaa_base(&nyaa.uri());
    let torznab = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel></channel></rss>"#,
        ))
        .mount(&torznab)
        .await;
    let state = build_state().await;
    let row = ryokan::models::indexers::Indexer {
        id: 9401,
        name: "memo-indexer".to_string(),
        kind: ryokan::models::indexers::KIND_TORZNAB.to_string(),
        url: format!("{}/api", torznab.uri()),
        api_key: "k".to_string(),
        priority: 25,
        enabled: true,
        is_private_tracker: false,
        seed_ratio: None,
        seed_time_minutes: None,
        min_seeders: 0,
        request_timeout_secs: Some(5),
        download_client_id: None,
        rss_enabled: false,
        rss_last_polled_at: None,
        rss_last_poll_error: String::new(),
        rss_last_item_count: 0,
        categories: String::new(),
        caps_json: String::new(),
        caps_refreshed_at: None,
        created_at: 0,
        updated_at: 0,
    };
    let indexer = ryokan::services::indexers::torznab::TorznabIndexer::from_row_arc(&row)
        .expect("indexer must build");
    *state.indexers.write().await = Arc::new(vec![indexer]);
    let detail = detail_for(3401, "Memo Show");
    let probes = [
        "Memo Show BD",
        "Memo Show BDRip",
        "Memo Show bluray",
        "Memo Show remux",
    ];

    // No memo: each target sends the probe again.
    search_episodes_3_and_4(&state, &detail, None).await;
    let nyaa_before = received_searches(&nyaa).await;
    let torznab_before = received_searches(&torznab).await;
    for counts in [
        bd_probe_counts(&nyaa_before),
        bd_probe_counts(&torznab_before),
    ] {
        assert_eq!(
            counts,
            probes.iter().map(|q| (q.to_string(), 2)).collect(),
            "without a memo"
        );
    }

    // One memo for the series: once each.
    let memo = ryokan::services::auto_search::SearchMemo::default();
    search_episodes_3_and_4(&state, &detail, Some(&memo)).await;
    let nyaa_after = received_searches(&nyaa).await;
    let torznab_after = received_searches(&torznab).await;
    for counts in [
        bd_probe_counts(&nyaa_after[nyaa_before.len()..]),
        bd_probe_counts(&torznab_after[torznab_before.len()..]),
    ] {
        assert_eq!(
            counts,
            probes.iter().map(|q| (q.to_string(), 1)).collect(),
            "with one memo"
        );
    }
    // The episode queries are the target's own and still go out per target.
    let episode_queries = |searches: &[(String, String)]| {
        searches
            .iter()
            .filter(|(_, q)| q.ends_with(" 03") || q.ends_with(" 04"))
            .count()
    };
    assert_eq!(
        episode_queries(&nyaa_after[nyaa_before.len()..]),
        episode_queries(&nyaa_before)
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn a_failed_probe_search_is_asked_again_by_the_next_target() {
    // Only answers are kept: a failed search is asked again, and the
    // failure is still on record for "Nyaa could not be searched".
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(query_param("q", "Fail Show bluray"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let state = build_state().await;
    let detail = detail_for(3403, "Fail Show");
    let started = std::time::Instant::now();

    let memo = ryokan::services::auto_search::SearchMemo::default();
    search_episodes_3_and_4(&state, &detail, Some(&memo)).await;
    let counts = bd_probe_counts(&received_searches(&server).await);
    assert_eq!(counts["Fail Show bluray"], 2, "asked again: {counts:?}");
    assert_eq!(
        counts["Fail Show BD"], 1,
        "a good answer is kept: {counts:?}"
    );
    assert!(ryokan::services::nyaa::search_failure_since(started).is_some());
    unset_nyaa_base();
}

#[tokio::test]
async fn a_native_title_is_searched_in_the_english_category_unless_the_setting_skips_it() {
    // Nyaa's English-translated category almost never names a release by
    // the native title alone, so the Nyaa card can tell the automatic
    // paths not to search it there. Off by default: every title is
    // searched. Either way the title stays an alias, so a release named
    // by it still wins.
    let _gate = ENV_LOCK.lock().await;
    let title = "[Group] 進撃の巨人 - 05 (1080p).mkv";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(nyaa_results_page(&nyaa_row(
                "f340f340f340f340f340f340f340f340f340f340",
                340,
                title,
                "1.0 GiB",
                50,
            ))),
        )
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let state = build_state().await;
    let mut detail = detail_for(3402, "Shingeki no Kyojin");
    detail.title_english = "Attack on Titan".into();
    detail.title_native = "進撃の巨人".into();
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let search = |cfg: Config| {
        let (state, detail, cfs) = (&state, &detail, &cfs);
        async move {
            ryokan::services::auto_search::find_best_for_target(
                &state.db,
                detail,
                &cfg,
                &SearchTarget::Episode(5),
                false,
                false,
                cfs,
                &state.indexers,
                None,
                Asked::Automatically,
            )
            .await
        }
    };
    let skipping = || Config {
        skip_native_script_queries: true,
        ..default_config()
    };

    // The default sends the native title to the English category too.
    let best = search(default_config()).await;
    assert_eq!(best.map(|b| b.title).as_deref(), Some(title));
    let by_default = received_searches(&server).await;
    assert!(
        by_default
            .iter()
            .any(|(c, q)| c == "1_2" && q.contains("進撃")),
        "the native title is searched in the English category: {by_default:?}"
    );

    // With the setting on, it is not.
    let best = search(skipping()).await;
    assert_eq!(best.map(|b| b.title).as_deref(), Some(title));
    let skipped = received_searches(&server).await[by_default.len()..].to_vec();
    assert!(
        skipped
            .iter()
            .any(|(c, q)| c == "1_2" && q.contains("Titan")),
        "{skipped:?}"
    );
    assert!(
        skipped.iter().all(|(_, q)| !q.contains("進撃")),
        "no native-title query in the English category: {skipped:?}"
    );

    // Anime - All (non-English allowed) is still asked for it.
    let best = search(Config {
        allow_non_english: true,
        ..skipping()
    })
    .await;
    assert_eq!(best.map(|b| b.title).as_deref(), Some(title));
    let all = received_searches(&server).await;
    assert!(
        all[by_default.len() + skipped.len()..]
            .iter()
            .any(|(c, q)| c == "1_0" && q.contains("進撃")),
        "{all:?}"
    );
    unset_nyaa_base();
}

/// Whether each search Nyaa was sent asked for the RSS form, in order.
async fn rss_forms(server: &MockServer) -> Vec<bool> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/")
        .map(asks_for_rss)
        .collect()
}

#[tokio::test]
async fn a_persons_search_reads_the_html_page_and_an_automatic_one_the_rss_form() {
    // The RSS form is about half the bytes, but Nyaa's edge may serve it
    // up to 5 minutes old. The searches a person reads (an episode's,
    // the batch list) take the HTML page, the newest listing.
    use ryokan::services::auto_search::{
        BatchList, collect_scored_batches_for_target, find_best_batch_for_target,
        find_best_for_target,
    };
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let rows = [
        nyaa_row(
            "1801180118011801180118011801180118011801",
            1801,
            "[Group] Form Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            40,
        ),
        nyaa_row(
            "1802180218021802180218021802180218021802",
            1802,
            "[Group] Form Show (01-12) [BD 1080p]",
            "20.0 GiB",
            10,
        ),
    ]
    .concat();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let state = build_state().await;
    let detail = detail_for(1801, "Form Show");
    let cfg = default_config();
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let episode = SearchTarget::Episode(3);

    let results = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &episode,
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    assert!(
        results.iter().any(|r| r.title.contains("Form Show - 03")),
        "{results:?}"
    );
    let batches = collect_scored_batches_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
        BatchList::Interactive,
    )
    .await;
    assert!(
        batches.iter().any(|r| r.title.contains("(01-12)")),
        "{batches:?}"
    );
    let person = rss_forms(&server).await;
    assert!(!person.is_empty());
    assert!(
        person.iter().all(|rss| !rss),
        "a person's searches read the HTML page"
    );

    let best = find_best_for_target(
        &state.db,
        &detail,
        &cfg,
        &episode,
        false,
        false,
        &cfs,
        &state.indexers,
        None,
        Asked::Automatically,
    )
    .await;
    assert!(best.is_some_and(|b| b.title.contains("Form Show - 03")));
    find_best_batch_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
    )
    .await;
    let automatic = rss_forms(&server).await.split_off(person.len());
    assert!(!automatic.is_empty());
    assert!(
        automatic.iter().all(|rss| *rss),
        "the automatic searches read the RSS form"
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn during_a_nyaa_cooldown_a_persons_search_goes_out_and_an_automatic_one_waits() {
    // The cooldown after a 429 holds back the searches nobody waits on
    // (here the series-wide search). The episode's auto-search button,
    // Mark failed's replacement search, an interactive search and the
    // Search page, which a person waits on, still go out, and Nyaa's
    // answers to them leave the cooldown running.
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&nyaa_row(
            "9701970197019701970197019701970197019701",
            9701,
            "[Group] Cooldown Show - 03 (1080p) [WEB].mkv",
            "1.4 GiB",
            40,
        ))))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 9701, "Cooldown Show").await;
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 3, true)
        .await
        .unwrap();
    let client = install_recording_default_torrent_client(&state).await;
    let opts = ryokan::services::nyaa::SearchOptions {
        query: "cooldown show".into(),
        category: "1_2".into(),
        ..Default::default()
    };
    let sent = || async { server.received_requests().await.unwrap_or_default().len() };

    let err = ryokan::services::nyaa::search_rss(&opts, Asked::Automatically)
        .await
        .unwrap_err();
    assert!(err.starts_with("Nyaa request failed: HTTP 429"), "{err}");
    assert!(ryokan::services::nyaa::cooling_down().is_some());

    let before = sent().await;
    let axum::response::Json(report) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("series search");
    assert_eq!(sent().await, before, "the series search sent nothing");
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.contains("Nyaa cooling down")),
        "{report:?}"
    );

    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(client.add_calls().len(), 1);
    assert!(
        ryokan::services::nyaa::cooling_down().is_some(),
        "an answer to a person's search leaves the cooldown running"
    );

    let history = ryokan::models::episode_tags::get_grab_history(&state.db, series_id, 3)
        .await
        .unwrap();
    let form = serde_json::from_value(serde_json::json!({ "history_id": history[0].id })).unwrap();
    let before = sent().await;
    let axum::response::Json(report) = ryokan::handlers::library::episodes::mark_episode_failed(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::Json(form),
    )
    .await
    .expect("mark failed");
    assert!(sent().await > before, "the replacement search went out");
    assert!(
        !report.skipped.iter().any(|s| s.contains("cooling down")),
        "{report:?}"
    );

    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let results = find_all_for_target(
        &state.db,
        &detail_for(9701, "Cooldown Show"),
        &default_config(),
        &SearchTarget::Episode(3),
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    assert!(
        results
            .iter()
            .any(|r| r.title.contains("Cooldown Show - 03")),
        "{results:?}"
    );

    let uri: axum::http::Uri = "/api/search/page?query=cooldown+show&category=1_2"
        .parse()
        .unwrap();
    let axum::Json(page) = ryokan::handlers::search::search_page_api(
        axum::extract::State(state.clone()),
        None,
        axum::extract::Query::try_from_uri(&uri).unwrap(),
    )
    .await
    .expect("the Search page goes out");
    assert!(
        page.results
            .iter()
            .any(|r| r.title.contains("Cooldown Show - 03")),
        "{:?}",
        page.results
    );

    // The same search asked with an API key may be a loop: it waits,
    // and goes out once the cooldown is over.
    let (_, key) = ryokan::models::api_key::create(&state.db, "script", &["search".to_string()])
        .await
        .unwrap();
    let app = axum::Router::new()
        .route(
            "/api/search/page",
            axum::routing::get(ryokan::handlers::search::search_page_api),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            ryokan::handlers::auth::require_auth,
        ))
        .with_state(state.clone());
    let by_key = || {
        let request = axum::http::Request::get(uri.clone())
            .header("X-Api-Key", &key)
            .body(axum::body::Body::empty())
            .unwrap();
        tower::ServiceExt::oneshot(app.clone(), request)
    };
    let before = sent().await;
    let refused = by_key().await.unwrap();
    assert_eq!(refused.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert_eq!(sent().await, before, "a key's search sent nothing");

    ryokan::services::nyaa::end_cooldown_for_tests();
    let answered = by_key().await.unwrap();
    assert_eq!(answered.status(), axum::http::StatusCode::OK);
    let body = axum::body::to_bytes(answered.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("Cooldown Show - 03"));
    ryokan::services::nyaa::end_cooldown_for_tests();
    unset_nyaa_base();
}

// ─── A release and every episode it covers ─────────────────────────

/// A library series whose folder holds `files` (`(episode, tail)`, named
/// `<title> - NN <tail>.mkv`) under a BluRay 1080p cutoff, with a
/// recording client. Returns the state, the series id, the client and
/// the folder's guard.
async fn series_on_disk(
    anilist_id: i64,
    title: &str,
    files: &[(i32, &str)],
    cfg: Config,
) -> (
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, title).await;
    let media_root = tempfile::tempdir().unwrap();
    let folder = media_root.path().join(title);
    std::fs::create_dir_all(&folder).unwrap();
    for (ep, tail) in files {
        std::fs::write(folder.join(format!("{title} - {ep:02} {tail}.mkv")), b"x").unwrap();
    }
    let cfg = Config {
        media_root: media_root.path().to_string_lossy().into_owned(),
        cutoff_source: "bluray".into(),
        cutoff_resolution: "1080".into(),
        ..cfg
    };
    ryokan::models::config::save_config(&state.db, &cfg)
        .await
        .unwrap();
    let client = install_recording_default_torrent_client(&state).await;
    (state, series_id, client, media_root)
}

/// Pin `episode`'s file as a BluRay 1080p Remux.
async fn pin_as_remux(db: &sqlx::SqlitePool, series_id: i64, episode: i32) {
    sqlx::query(
        "INSERT INTO episode_quality_tags \
         (series_id, episode_number, quality_tag, source, resolution, is_remux, is_bdmv, \
          manual_override, state) \
         VALUES (?, ?, 'BluRay-1080p Remux', 'BluRay', '1080p', 1, 0, 1, 'completed')",
    )
    .bind(series_id)
    .bind(episode)
    .execute(db)
    .await
    .unwrap();
}

/// Nyaa answering every search with `rows` (`(title, hash seed)`).
async fn nyaa_listing(rows: &[(&str, u64)]) -> MockServer {
    let server = MockServer::start().await;
    let items: String = rows
        .iter()
        .map(|(title, n)| nyaa_row(&format!("{n:040x}"), *n, title, "2.0 GiB", 40))
        .collect();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&items)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    server
}

async fn search_series(
    state: &AppState,
    series_id: i64,
) -> ryokan::services::auto_search::AutoSearchReport {
    let axum::response::Json(report) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("series search");
    report
}

#[tokio::test]
async fn a_series_search_takes_no_pack_over_a_pinned_episode_it_covers() {
    // Episode 1 is a pinned Remux and episode 2 is under the cutoff. The
    // pack found for episode 2 was judged against episode 2 alone and
    // taken, and the import replaced the pinned file.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Packers] Cover Show - 01-03 [BD 1080p]", 0x8001)]).await;
    let (state, series_id, client, _root) = series_on_disk(
        9801,
        "Cover Show",
        &[(1, "(1080p) [BD Remux]"), (2, "(720p) [WEB]")],
        default_config(),
    )
    .await;
    pin_as_remux(&state.db, series_id, 1).await;
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 2, true)
        .await
        .unwrap();

    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert!(client.add_calls().is_empty());
    assert_eq!(
        report.skipped,
        [
            "Episode 2: skipped a release that would also replace episode 1 (Existing file is pinned)"
        ],
        "{report:?}"
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn a_refused_pack_gives_way_to_the_release_ranked_behind_it() {
    // The pack is from a preferred group and outranks the single
    // release of episode 2; it covers the pinned episode 1, so the
    // single is the one taken.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[Packers] Cover Show - 01-03 [BD 1080p]", 0x8011),
        ("[Other] Cover Show - 02 [BD 1080p].mkv", 0x8012),
    ])
    .await;
    let (state, series_id, client, _root) = series_on_disk(
        9802,
        "Cover Show",
        &[(1, "(1080p) [BD Remux]"), (2, "(720p) [WEB]")],
        Config {
            preferred_groups: "Packers".into(),
            ..default_config()
        },
    )
    .await;
    pin_as_remux(&state.db, series_id, 1).await;
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 2, true)
        .await
        .unwrap();

    let report = search_series(&state, series_id).await;
    let titles: Vec<&str> = report
        .grabbed
        .iter()
        .map(|h| h.release_title.as_str())
        .collect();
    assert_eq!(
        titles,
        ["[Other] Cover Show - 02 [BD 1080p].mkv"],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);
    unset_nyaa_base();
}

// ─── What a series search looks for ────────────────────────────────

/// Turn a seeded series into a one-episode film, in its row and its
/// cached detail.
async fn make_film(state: &AppState, series_id: i64, anilist_id: i64, title: &str) {
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', episodes = 1, status = 'FINISHED' WHERE id = ?",
    )
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    let detail = AnimeDetail {
        format: "MOVIE".into(),
        episodes: Some(1),
        ..detail_for(anilist_id, title)
    };
    ryokan::models::metadata_cache::upsert(&state.db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_film_on_disk_is_not_a_missing_target() {
    // The film is on disk, pinned, unmonitored, with upgrades off. The
    // series search read "nothing monitored" as "search the whole
    // entry" and never asked whether the file was there, so it took a
    // 720p WEB-DL over the pinned BluRay.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Quality] Film Show (WEB-DL 720p).mkv", 0x8021)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9803, "Film Show", &[(1, "(1080p) [BD]")], default_config()).await;
    make_film(&state, series_id, 9803, "Film Show").await;
    pin_as_remux(&state.db, series_id, 1).await;
    sqlx::query("UPDATE series SET monitor_mode = 'none', allow_upgrades = 0 WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, false)
        .await
        .unwrap();

    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert!(client.add_calls().is_empty());

    // Monitored, it is still on disk: not missing.
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, true)
        .await
        .unwrap();
    let report = search_series(&state, series_id).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert!(client.add_calls().is_empty());
    unset_nyaa_base();
}

#[tokio::test]
async fn an_unmonitored_film_is_not_searched() {
    // Not on disk and not monitored: nothing to search. Monitored, the
    // same search takes it.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Quality] Quiet Film (BD 1080p).mkv", 0x8031)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9804, "Quiet Film", &[], default_config()).await;
    make_film(&state, series_id, 9804, "Quiet Film").await;
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, false)
        .await
        .unwrap();

    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert!(client.add_calls().is_empty());

    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, true)
        .await
        .unwrap();
    let report = search_series(&state, series_id).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(client.add_calls().len(), 1);
    unset_nyaa_base();
}

/// "Air Show", airing: twelve episodes, the first three aired and the
/// fourth scheduled, episodes 1 to 4 monitored. Episode 1 is on disk
/// under the cutoff (an upgrade target), episode 2 is downloading.
/// Nyaa lists a release of each of the four.
async fn airing_show_fixture(
    anilist_id: i64,
) -> (
    MockServer,
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    let nyaa = nyaa_listing(&[
        ("[Grp] Air Show - 01 [BD 1080p].mkv", 0x8041),
        ("[Grp] Air Show - 02 (1080p) [WEB].mkv", 0x8042),
        ("[Grp] Air Show - 03 (1080p) [WEB].mkv", 0x8043),
        ("[Grp] Air Show - 04 (1080p) [WEB].mkv", 0x8044),
    ])
    .await;
    let (state, series_id, client, root) = series_on_disk(
        anilist_id,
        "Air Show",
        &[(1, "(720p) [WEB]")],
        default_config(),
    )
    .await;
    sqlx::query("UPDATE series SET status = 'RELEASING', episodes = 12 WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let detail = AnimeDetail {
        status: "RELEASING".into(),
        ..detail_for(anilist_id, "Air Show")
    };
    ryokan::models::metadata_cache::upsert(&state.db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    let now = ryokan::services::datetime::now_unix();
    for (episode, offset_days) in [(1, -21), (2, -14), (3, -7), (4, 7)] {
        sqlx::query("INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, ?, ?)")
            .bind(series_id)
            .bind(episode)
            .bind(now + offset_days * 86_400)
            .execute(&state.db)
            .await
            .unwrap();
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }
    ryokan::models::episode_tags::record_grab(
        &state.db,
        series_id,
        2,
        &ryokan::services::source::classify_release_sync("[Old] Air Show - 02 (720p) [WEB]", None),
        "[Old] Air Show - 02 (720p) [WEB].mkv",
        "Old",
        0,
        false,
    )
    .await
    .unwrap();
    (nyaa, state, series_id, client, root)
}

fn grabbed_titles(report: &ryokan::services::auto_search::AutoSearchReport) -> Vec<&str> {
    report
        .grabbed
        .iter()
        .map(|h| h.release_title.as_str())
        .collect()
}

#[tokio::test]
async fn a_series_search_skips_what_is_downloading_and_what_has_not_aired() {
    // Missing targets were "monitored and not on disk": episode 2,
    // already downloading, got a second release, and episode 4, a week
    // from airing, was searched too.
    let _gate = ENV_LOCK.lock().await;
    let (nyaa, state, series_id, client, _root) = airing_show_fixture(9805).await;

    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [
            "[Grp] Air Show - 03 (1080p) [WEB].mkv",
            "[Grp] Air Show - 01 [BD 1080p].mkv",
        ],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 2);
    let queries = received_queries(&nyaa).await;
    assert!(
        !queries
            .iter()
            .any(|q| q.ends_with(" 02") || q.ends_with(" 04")),
        "{queries:?}"
    );
    unset_nyaa_base();
}

/// The Wanted page's search of `series_id` on `tab`, awaited to its
/// last log line.
async fn wanted_search(state: &AppState, series_id: i64, tab: &str) {
    let response = ryokan::handlers::wanted::search(
        axum::extract::State(state.clone()),
        axum::extract::Query(AutoSearchQuery::default()),
        axum::Json(ryokan::handlers::wanted::WantedSearchRequest {
            series_ids: vec![series_id],
            tab: Some(tab.into()),
        }),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
    assert_eq!(
        wait_for_log_like(&state.db, "Searched 1 series, grabbed 1 release").await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
}

#[tokio::test]
async fn the_wanted_missing_search_searches_the_episodes_its_row_lists() {
    // The Missing row lists episode 3 alone: 1 is on disk, 2 is
    // downloading, 4 has not aired. Its search ran the whole series
    // search, upgrade targets included.
    let _gate = ENV_LOCK.lock().await;
    let (_nyaa, state, series_id, client, _root) = airing_show_fixture(9806).await;
    wanted_search(&state, series_id, "missing").await;
    let calls = client.add_calls();
    assert_eq!(calls.len(), 1, "{calls:?}\n{}", dump_logs(&state.db).await);
    assert!(calls[0].1.ends_with("8043"), "{calls:?}");
    unset_nyaa_base();
}

#[tokio::test]
async fn the_wanted_cutoff_search_searches_the_episodes_its_row_lists() {
    // The cutoff row lists episode 1 alone. Its search also took the
    // missing episodes.
    let _gate = ENV_LOCK.lock().await;
    let (_nyaa, state, series_id, client, _root) = airing_show_fixture(9807).await;
    wanted_search(&state, series_id, "cutoff").await;
    let calls = client.add_calls();
    assert_eq!(calls.len(), 1, "{calls:?}\n{}", dump_logs(&state.db).await);
    assert!(calls[0].1.ends_with("8041"), "{calls:?}");
    unset_nyaa_base();
}

#[tokio::test]
async fn a_two_episode_file_is_dispatched_once() {
    // `- 01-02 (...).mkv` is one file holding both episodes. Only a
    // batch marked its episodes as covered, so the search for episode 2
    // found the same file and sent it to the client again.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa =
        nyaa_listing(&[("[SubsPlease] Twin Show - 01-02 (WEB-DL 1080p).mkv", 0x8051)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9808, "Twin Show", &[], default_config()).await;
    for episode in [1, 2] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }

    let report = search_series(&state, series_id).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(client.add_calls().len(), 1);
    let history: Vec<(i32, i64)> = sqlx::query_as(
        "SELECT episode_number, COUNT(*) FROM episode_grab_history WHERE series_id = ? \
         GROUP BY episode_number ORDER BY episode_number",
    )
    .bind(series_id)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(history, [(1, 1), (2, 1)]);
    unset_nyaa_base();
}

// ─── Which client an automatic grab goes to ────────────────────────

/// A recording client of a given protocol whose add answers with `id`
/// (SABnzbd's `nzo_id`; a torrent client echoes the hash it was given).
struct RoutedClient {
    protocol: &'static str,
    answers: Option<&'static str>,
    adds: StdMutex<Vec<String>>,
}

impl RoutedClient {
    fn new(protocol: &'static str, answers: Option<&'static str>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            protocol,
            answers,
            adds: StdMutex::new(Vec::new()),
        })
    }
    fn adds(&self) -> Vec<String> {
        self.adds.lock().unwrap().clone()
    }
}

#[async_trait]
impl DownloadClient for RoutedClient {
    async fn test(&self) -> Result<String, String> {
        Ok("mock".into())
    }
    async fn add_torrent(&self, url: &str, _info_hash: &str) -> Result<AddOutcome, String> {
        self.adds.lock().unwrap().push(url.to_string());
        Ok(AddOutcome::Added)
    }
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        info_hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        self.adds.lock().unwrap().push(url.to_string());
        Ok((
            AddOutcome::Added,
            self.answers.unwrap_or(info_hash).to_string(),
        ))
    }
    async fn add_torrent_with_file_filter(
        &self,
        _url: &str,
        _hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        Ok(SelectiveOutcome::FullDownload)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(vec![])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(vec![])
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
        Ok(())
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        _files: &[usize],
        _wanted: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn protocol(&self) -> &'static str {
        self.protocol
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "Mock"
    }
}

async fn install_clients(
    state: &AppState,
    clients: &[(i64, std::sync::Arc<RoutedClient>)],
    default_torrent_id: Option<i64>,
    default_usenet_id: Option<i64>,
) {
    let clients = clients
        .iter()
        .map(|(id, c)| (*id, c.clone() as std::sync::Arc<dyn DownloadClient>))
        .collect();
    *state.download_clients.write().await = std::sync::Arc::new(DownloadClientPool {
        clients,
        default_torrent_id,
        default_usenet_id,
    });
}

#[tokio::test]
async fn an_automatic_nyaa_grab_goes_to_the_nyaa_cards_client() {
    // Client 1 is the torrent default; the Nyaa card names client 2.
    // The interactive grab went to 2 and every automatic one to 1.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[Grp] Pin Route - 03 (1080p) [WEB].mkv", 0x8061),
        ("[Grp] Pin Route (01-12) [BD 1080p]", 0x8062),
    ])
    .await;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 9810, "Pin Route").await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    // The Nyaa card's own save is the one writer of this column.
    sqlx::query("UPDATE config SET nyaa_download_client_id = 2 WHERE id = 1")
        .execute(&state.db)
        .await
        .unwrap();
    let default_client = RoutedClient::new("torrent", None);
    let nyaa_client = RoutedClient::new("torrent", None);
    install_clients(
        &state,
        &[(1, default_client.clone()), (2, nyaa_client.clone())],
        Some(1),
        None,
    )
    .await;

    // One episode's search, and the batch grab.
    let _ = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    let _ = ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("batch search");

    assert_eq!(default_client.adds(), Vec::<String>::new());
    assert_eq!(
        nyaa_client.adds().len(),
        2,
        "{}",
        dump_logs(&state.db).await
    );
    let stamped: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents ORDER BY id")
            .fetch_all(&state.db)
            .await
            .unwrap();
    assert_eq!(stamped, [Some(2), Some(2)]);
    unset_nyaa_base();
}

/// A newznab answer holding one NZB.
fn newznab_feed(title: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">
<channel>
<item>
  <title>{title}</title>
  <guid>guid-nzb</guid>
  <enclosure url="https://usenet.test/nzb/1.nzb" length="2000000000" type="application/x-nzb"/>
  <newznab:attr name="category" value="5070"/>
</item>
</channel>
</rss>"#
    )
}

/// A library series, a newznab indexer listing `title`, and SABnzbd
/// alone as the usenet default: no torrent client at all. Nyaa lists
/// `nyaa_rows`, which nothing here can download.
async fn usenet_only_fixture(
    anilist_id: i64,
    show: &str,
    title: &str,
    nyaa_rows: &[(&str, u64)],
) -> (
    MockServer,
    MockServer,
    AppState,
    i64,
    std::sync::Arc<RoutedClient>,
) {
    let nyaa = nyaa_listing(nyaa_rows).await;
    let usenet = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(newznab_feed(title)))
        .mount(&usenet)
        .await;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, show).await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    let url = format!("{}/api", usenet.uri());
    ryokan::models::indexers::insert(
        &state.db,
        ryokan::models::indexers::IndexerForm {
            name: "Usenet",
            kind: ryokan::models::indexers::KIND_NEWZNAB,
            url: &url,
            api_key: "key",
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        },
    )
    .await
    .unwrap();
    ryokan::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
    let sab = RoutedClient::new("usenet", Some("SABnzbd_nzo_abc123"));
    install_clients(&state, &[(7, sab.clone())], None, Some(7)).await;
    (nyaa, usenet, state, series_id, sab)
}

#[tokio::test]
async fn a_usenet_only_setup_can_auto_search() {
    // Only SABnzbd is configured. The search was refused up front
    // ("Download client not configured") because the check asked for a
    // torrent default, though the result would have gone to SABnzbd.
    // Nyaa's torrent of the same episode cannot be sent anywhere and is
    // passed over.
    let _gate = ENV_LOCK.lock().await;
    let (_nyaa, _usenet, state, series_id, sab) = usenet_only_fixture(
        9811,
        "Usenet Show",
        "[Grp] Usenet Show - 03 (WEB-DL 1080p).mkv",
        &[("[Top] Usenet Show - 03 (1080p) [WEB].mkv", 0x8071)],
    )
    .await;

    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("a usenet-only search is not refused");
    assert_eq!(
        grabbed_titles(&report),
        ["[Grp] Usenet Show - 03 (WEB-DL 1080p).mkv"],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(sab.adds(), ["https://usenet.test/nzb/1.nzb"]);
    let row: (String, Option<i64>) =
        sqlx::query_as("SELECT hash, download_client_id FROM grabbed_torrents")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(row, ("SABnzbd_nzo_abc123".to_string(), Some(7)));
    unset_nyaa_base();
}

#[tokio::test]
async fn a_usenet_batch_grab_records_the_id_sabnzbd_gave() {
    // The batch grab was the one path left on `add_torrent`, which
    // drops the id SABnzbd answers with: the grab was stored under the
    // release's (empty) info hash and marked removed 30 s later.
    let _gate = ENV_LOCK.lock().await;
    let (_nyaa, _usenet, state, series_id, sab) = usenet_only_fixture(
        9812,
        "Usenet Pack",
        "[Grp] Usenet Pack (01-12) [BD 1080p]",
        &[],
    )
    .await;

    let _ = ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("batch search");
    assert_eq!(sab.adds().len(), 1);
    let row: (String, Option<i64>) =
        sqlx::query_as("SELECT hash, download_client_id FROM grabbed_torrents")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(row, ("SABnzbd_nzo_abc123".to_string(), Some(7)));
    unset_nyaa_base();
}

// ─── Films as upgrade targets ──────────────────────────────────────

#[tokio::test]
async fn a_series_search_upgrades_a_film_and_judges_the_release() {
    // The film is on disk as WEB 720p under a BluRay 1080p cutoff. Its
    // upgrade target was searched as "episode 1", which no film release
    // names. Searched as one release, the find still has to be an
    // upgrade: a WEB 480p is not taken.
    let _gate = ENV_LOCK.lock().await;
    for (anilist_id, offered, expect_grab) in [
        (9820, "[Quality] Up Film (BD 1080p).mkv", true),
        (9821, "[Quality] Up Film (WEB 480p).mkv", false),
    ] {
        let _nyaa = nyaa_listing(&[(offered, 0x8100 + anilist_id as u64)]).await;
        let (state, series_id, client, _root) = series_on_disk(
            anilist_id,
            "Up Film",
            &[(1, "(720p) [WEB]")],
            default_config(),
        )
        .await;
        make_film(&state, series_id, anilist_id, "Up Film").await;
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, true)
            .await
            .unwrap();

        let report = search_series(&state, series_id).await;
        assert_eq!(
            grabbed_titles(&report),
            if expect_grab { vec![offered] } else { vec![] },
            "{report:?}\n{}",
            dump_logs(&state.db).await
        );
        assert_eq!(client.add_calls().len(), usize::from(expect_grab));
        unset_nyaa_base();
    }
}

// ─── SeaDex picks and the episode searched for ─────────────────────

fn seadex_pick(title: &str, hash: &str) -> ryokan::services::nyaa::SearchResult {
    ryokan::services::nyaa::SearchResult {
        match_provenance: None,
        title: title.to_string(),
        link: "https://nyaa.si/view/77".into(),
        magnet: format!("magnet:?xt=urn:btih:{hash}"),
        torrent: String::new(),
        size: "1.0 GiB".into(),
        size_bytes: 1 << 30,
        seeders: 30,
        leechers: 0,
        downloads: 0,
        group: "nks".into(),
        resolution: "720".into(),
        quality_label: String::new(),
        source: String::new(),
        web_kind: String::new(),
        is_remux: false,
        is_bdmv: false,
        is_batch: false,
        is_trusted: false,
        score: 0,
        info_hash: hash.to_string(),
        score_breakdown: Vec::new(),
        upload_date: String::new(),
        indexer_id: None,
        indexer_name: String::new(),
    }
}

/// Put a SeaDex answer for `anilist_id` in the lookup cache: `hash` as
/// the curated release, and `candidates` as the releases fetched from
/// their Nyaa pages.
async fn warm_seadex(
    db: &sqlx::SqlitePool,
    anilist_id: i64,
    hash: &str,
    candidates: &[ryokan::services::nyaa::SearchResult],
) {
    let payload = serde_json::json!({ "hashes": [hash], "candidates": candidates });
    sqlx::query(
        "INSERT INTO seadex_lookup_cache (anilist_id, payload_json, cached_at) VALUES (?, ?, ?)",
    )
    .bind(anilist_id)
    .bind(payload.to_string())
    .bind(ryokan::services::datetime::now_unix())
    .execute(db)
    .await
    .unwrap();
    ryokan::services::auto_search::seadex_warm_cache_from_db(db).await;
}

#[tokio::test]
async fn a_seadex_pick_of_another_episode_is_not_grabbed_for_this_one() {
    // SeaDex says the release is this series', which skips the title
    // gate, episode check included: a pick titled `- 01` was grabbed
    // for episode 2 over the episode 2 on offer, and recorded as it.
    let _gate = ENV_LOCK.lock().await;
    const PICK: &str = "[nks] Dex Show - 01 (BD 1280x720 10bit AC3) [3D832691].mkv";
    for (anilist_id, seeded) in [(9830_i64, true), (9831, false)] {
        let hash = format!("{:040x}", 0x8200 + anilist_id);
        // Seeded from its Nyaa page, or found by the search itself.
        let mut rows = vec![(
            "[SubsPlease] Dex Show - 02 (WEB-DL 1080p).mkv",
            0x8300 + anilist_id as u64,
        )];
        if !seeded {
            rows.push((PICK, 0x8200 + anilist_id as u64));
        }
        let _nyaa = nyaa_listing(&rows).await;
        let state = build_state().await;
        let series_id = seed_series_with_cache(&state, anilist_id, "Dex Show").await;
        ryokan::models::config::save_config(
            &state.db,
            &Config {
                seadex_enabled: true,
                ..default_config()
            },
        )
        .await
        .unwrap();
        let candidates = if seeded {
            vec![seadex_pick(PICK, &hash)]
        } else {
            vec![]
        };
        warm_seadex(&state.db, anilist_id, &hash, &candidates).await;
        let client = install_recording_default_torrent_client(&state).await;

        let axum::response::Json(report) = auto_search_episode(
            axum::extract::State(state.clone()),
            axum::extract::Path((series_id, 2)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await
        .expect("episode search");
        assert_eq!(
            grabbed_titles(&report),
            ["[SubsPlease] Dex Show - 02 (WEB-DL 1080p).mkv"],
            "seeded={seeded} {report:?}\n{}",
            dump_logs(&state.db).await
        );
        assert_eq!(client.add_calls().len(), 1);
        unset_nyaa_base();
    }
}

// ─── Base scoring of indexer results, and the subs preference ──────

/// A torznab answer holding `items` (`(title, info hash)`), 22 seeders
/// each.
fn torznab_items(items: &[(&str, String)]) -> String {
    let items: String = items
        .iter()
        .map(|(title, hash)| {
            format!(
                r#"<item>
  <title>{title}</title>
  <guid>guid-{hash}</guid>
  <enclosure url="https://tracker.test/dl/{hash}.torrent" length="2000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="22"/>
  <torznab:attr name="infohash" value="{hash}"/>
  <torznab:attr name="category" value="5070"/>
</item>"#
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>{items}</channel>
</rss>"#
    )
}

#[tokio::test]
async fn an_indexers_results_get_the_base_score_nyaas_do() {
    // A torznab result started from a score of zero: no seeders, no
    // preferred resolution, no revision. A `v1` tied with its `v2` and
    // was grabbed when it came first.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[]).await;
    let tracker = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(torznab_items(&[
            (
                "[Quality] Base Show - 03 (WEB-DL 1080p).mkv",
                format!("{:040x}", 0x8401),
            ),
            (
                "[Quality] Base Show - 03v2 (WEB-DL 1080p).mkv",
                format!("{:040x}", 0x8402),
            ),
        ])))
        .mount(&tracker)
        .await;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 9840, "Base Show").await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    let url = format!("{}/api", tracker.uri());
    ryokan::models::indexers::insert(
        &state.db,
        ryokan::models::indexers::IndexerForm {
            name: "Tracker",
            kind: ryokan::models::indexers::KIND_TORZNAB,
            url: &url,
            api_key: "key",
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        },
    )
    .await
    .unwrap();
    ryokan::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
    let _client = install_recording_default_torrent_client(&state).await;

    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let listed = find_all_for_target(
        &state.db,
        &detail_for(9840, "Base Show"),
        &default_config(),
        &SearchTarget::Episode(3),
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    let score_of = |title: &str| {
        listed
            .iter()
            .find(|r| r.title.contains(title))
            .map(|r| r.score)
            .unwrap_or_else(|| panic!("{title} not listed: {listed:?}"))
    };
    assert_eq!(score_of("- 03v2 ") - score_of("- 03 "), 10, "{listed:?}");
    let v2 = listed.iter().find(|r| r.title.contains("- 03v2 ")).unwrap();
    for label in ["Seeders", "Preferred resolution", "Release revision"] {
        assert!(
            v2.score_breakdown.iter().any(|c| c.label == label),
            "{label}: {:?}",
            v2.score_breakdown
        );
    }

    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(
        grabbed_titles(&report),
        ["[Quality] Base Show - 03v2 (WEB-DL 1080p).mkv"],
        "{report:?}"
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn a_series_search_scores_by_the_saved_subs_preference() {
    // Prefer subs is off, so a dual-audio release gets the bonus. The
    // series searches passed `prefer_subs: true` whatever was saved and
    // gave it the penalty.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[Grp] Voice Show - 03 (1080p) [WEB].mkv", 0x8501),
        (
            "[Grp] Voice Show - 03 (1080p) [WEB] [Dual Audio].mkv",
            0x8502,
        ),
    ])
    .await;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 9850, "Voice Show").await;
    let cfg = Config {
        prefer_subs: false,
        ..default_config()
    };
    ryokan::models::config::save_config(&state.db, &cfg)
        .await
        .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let listed = find_all_for_target(
        &state.db,
        &detail_for(9850, "Voice Show"),
        &cfg,
        &SearchTarget::Episode(3),
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    let dual = listed
        .iter()
        .find(|r| r.title.contains("Dual Audio"))
        .expect("the dual-audio release is listed");
    assert!(
        dual.score_breakdown
            .iter()
            .any(|c| c.label == "Dub / dual audio bonus" && c.delta == 15),
        "{:?}",
        dual.score_breakdown
    );

    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(
        grabbed_titles(&report),
        ["[Grp] Voice Show - 03 (1080p) [WEB] [Dual Audio].mkv"],
        "{report:?}"
    );
    assert_eq!(client.add_calls().len(), 1);
    unset_nyaa_base();
}

#[tokio::test]
async fn a_show_with_no_count_on_a_break_is_searched() {
    // Review bug 7, end to end: no count, no next episode, episode 3's
    // slot has passed.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Grp] Break Show - 03 (1080p) [WEB].mkv", 0x8901)]).await;
    let (state, series_id, client, _root) = series_on_disk(
        9890,
        "Break Show",
        &[(1, "(1080p) [BD]"), (2, "(1080p) [BD]")],
        default_config(),
    )
    .await;
    sqlx::query("UPDATE series SET status = 'RELEASING', episodes = NULL WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let detail = AnimeDetail {
        status: "RELEASING".into(),
        episodes: None,
        end_year: None,
        ..detail_for(9890, "Break Show")
    };
    ryokan::models::metadata_cache::upsert(&state.db, series_id, 9890, None, &detail)
        .await
        .unwrap();
    let now = ryokan::services::datetime::now_unix();
    sqlx::query("INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, 3, ?)")
        .bind(series_id)
        .bind(now - 86_400)
        .execute(&state.db)
        .await
        .unwrap();
    for episode in 1..=3 {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        ["[Grp] Break Show - 03 (1080p) [WEB].mkv"],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);
    unset_nyaa_base();
}

#[tokio::test]
async fn a_series_that_has_not_started_is_not_searched_whatever_its_provider_calls_that() {
    // A series held under MyAnimeList alone stores MAL's word for "not
    // started", and Kitsu has three of its own. Only AniList's was read,
    // so such a series had aired in full: it was on Wanted and searched
    // episode by episode, and for a remake the release found is the older
    // show's.
    let _gate = ENV_LOCK.lock().await;
    let nyaa = nyaa_listing(&[("[Grp] Unaired Show - 01 (1080p) [WEB].mkv", 0x8f01)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9990, "Unaired Show", &[], default_config()).await;
    for episode in 1..=3 {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }
    for status in ["NOT_YET_RELEASED", "NOT_YET_AIRED", "UPCOMING"] {
        sqlx::query("UPDATE series SET status = ?, episodes = 12 WHERE id = ?")
            .bind(status)
            .bind(series_id)
            .execute(&state.db)
            .await
            .unwrap();
        let detail = AnimeDetail {
            status: status.into(),
            end_year: None,
            ..detail_for(9990, "Unaired Show")
        };
        ryokan::models::metadata_cache::upsert(&state.db, series_id, 9990, None, &detail)
            .await
            .unwrap();
        assert!(
            !wanted_page(&state, "missing").await.contains("E01"),
            "{status}: on Wanted"
        );
        let report = search_series(&state, series_id).await;
        assert!(report.grabbed.is_empty(), "{status}: {report:?}");
        assert!(
            received_queries(&nyaa).await.is_empty(),
            "{status}: Nyaa was asked"
        );
    }
    assert!(client.add_calls().is_empty());
    unset_nyaa_base();
}

#[tokio::test]
async fn a_series_search_gives_an_episode_that_has_just_aired_its_row_first() {
    // Missing Episodes writes no row for an episode until it has aired,
    // and the row came from an RSS pass or a view of the series. A search
    // started before either (a Seerr request made as the episode aired)
    // read the rows as they stood and found nothing to look for.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Grp] Returning Show - 02 (1080p) [WEB].mkv", 0x8f11)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9991, "Returning Show", &[], default_config()).await;
    sqlx::query("UPDATE series SET status = 'RELEASING', episodes = 3 WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let detail = AnimeDetail {
        status: "RELEASING".into(),
        episodes: Some(3),
        end_year: None,
        ..detail_for(9991, "Returning Show")
    };
    ryokan::models::metadata_cache::upsert(&state.db, series_id, 9991, None, &detail)
        .await
        .unwrap();
    let slot = |offset: i64| {
        let db = state.db.clone();
        async move {
            sqlx::query(
                "INSERT INTO episode_airings (series_id, episode, airing_at) \
                 VALUES (?, 2, unixepoch() + ?) \
                 ON CONFLICT(series_id, episode) DO UPDATE SET airing_at = excluded.airing_at",
            )
            .bind(series_id)
            .bind(offset)
            .execute(&db)
            .await
            .unwrap();
        }
    };
    slot(3600).await;
    ryokan::services::monitoring::apply_monitor_mode(
        &state.db,
        series_id,
        ryokan::models::monitoring::MonitorMode::Missing,
    )
    .await
    .unwrap();
    // The first episode is one its owner does not want.
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, false)
        .await
        .unwrap();
    // The second airs. No page, no RSS pass.
    slot(-60).await;

    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        ["[Grp] Returning Show - 02 (1080p) [WEB].mkv"],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);
    // The row set by hand is as it was.
    assert_eq!(
        ryokan::models::monitoring::get_monitored_episode_numbers(&state.db, series_id)
            .await
            .unwrap(),
        [2]
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn another_seasons_file_does_not_stand_for_the_episode() {
    // f25: `Season 02/... S02E03` in the folder. The series page shows
    // episode 3 missing, and neither the search nor the daily sweep
    // ever looked for it: the one thought it was there, the other tried
    // to upgrade the sequel's file.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Grp] Merged Show - 03 [BD 1080p].mkv", 0x8911)]).await;
    let (state, series_id, client, root) =
        series_on_disk(9891, "Merged Show", &[], default_config()).await;
    // Refreshed, with nothing before it: a first season.
    sqlx::query("UPDATE series SET episodes = 12, cumulative_offset_known = 1 WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let second = root.path().join("Merged Show/Season 02");
    std::fs::create_dir_all(&second).unwrap();
    std::fs::write(second.join("Merged Show - S02E03 (720p) [WEB].mkv"), b"x").unwrap();

    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(
        summary.episodes_checked,
        0,
        "{}",
        dump_logs(&state.db).await
    );

    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 3, true)
        .await
        .unwrap();
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        ["[Grp] Merged Show - 03 [BD 1080p].mkv"],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);
    unset_nyaa_base();
}

/// `title` on disk as `Season 02/<title> - S02Exx (720p) [WEB].mkv` for
/// episodes 1 to 3, all it has, every one monitored.
async fn kept_under_season_2(
    anilist_id: i64,
    title: &str,
) -> (
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    let (state, series_id, client, root) =
        series_on_disk(anilist_id, title, &[], default_config()).await;
    sqlx::query("UPDATE series SET episodes = 3, status = 'FINISHED' WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let folder = root.path().join(title).join("Season 02");
    std::fs::create_dir_all(&folder).unwrap();
    for ep in 1..=3 {
        let name = format!("{title} - S02E{ep:02} (720p) [WEB].mkv");
        std::fs::write(folder.join(name), b"x").unwrap();
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, ep, true)
            .await
            .unwrap();
    }
    (state, series_id, client, root)
}

/// The episodes the Wanted page's `tab` lists, as `Enn` chips.
async fn wanted_page(state: &AppState, tab: &str) -> String {
    ryokan::handlers::wanted::page(
        axum::extract::State(state.clone()),
        axum_htmx::HxRequest(true),
        axum_htmx::HxBoosted(false),
        axum::extract::Query(ryokan::handlers::wanted::WantedQuery {
            tab: Some(tab.to_string()),
        }),
    )
    .await
    .0
}

#[tokio::test]
async fn a_sequel_kept_under_its_own_season_has_its_episodes() {
    // "Season 2" with its files named `S02Exx`, by Sonarr or by its
    // owner. Read as another season's they were all missing, and the
    // search and RSS downloaded the season again.
    let _gate = ENV_LOCK.lock().await;
    let nyaa = nyaa_listing(&[
        ("[Grp] Sequel Show Season 2 - 01 (720p) [WEB].mkv", 0x8931),
        ("[Grp] Sequel Show Season 2 - 02 (720p) [WEB].mkv", 0x8932),
    ])
    .await;
    let (state, series_id, client, _root) = kept_under_season_2(9893, "Sequel Show Season 2").await;

    let missing = wanted_page(&state, "missing").await;
    assert!(!missing.contains("E01"), "{missing}");
    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty() && client.add_calls().is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );

    // They are its files for an upgrade as well: the cutoff tab lists
    // them and the sweep takes a better release of one.
    let cutoff = wanted_page(&state, "cutoff").await;
    assert!(cutoff.contains("E02") && cutoff.contains("E03"), "{cutoff}");
    drop(nyaa);
    let _nyaa = nyaa_listing(&[("[Grp] Sequel Show Season 2 - 02 [BD 1080p].mkv", 0x8933)]).await;
    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(summary.episodes_checked, 3);
    assert_eq!(
        summary.upgrades_grabbed,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn a_file_whose_season_is_unclear_downloads_nothing() {
    // A sequel named by a subtitle, not refreshed yet: nothing says
    // whether `S02Exx` is its own. Not knowing must not cost a download:
    // no search, no upgrade, nothing on Wanted to search for.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[Grp] Subtitled Show: Farmland - 01 [BD 1080p].mkv", 0x8941),
        ("[Grp] Subtitled Show: Farmland - 02 [BD 1080p].mkv", 0x8942),
    ])
    .await;
    let (state, series_id, client, _root) =
        kept_under_season_2(9894, "Subtitled Show: Farmland").await;
    for tab in ["missing", "cutoff"] {
        let page = wanted_page(&state, tab).await;
        assert!(
            !page.contains("E01") && !page.contains("E02"),
            "{tab}: {page}"
        );
    }
    let report = search_series(&state, series_id).await;
    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(summary.episodes_checked, 0);
    assert!(
        client.add_calls().is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

// ─── A source that failed ──────────────────────────────────────────

/// An indexer row at `uri`, in the cache the searches read.
async fn add_torznab(state: &AppState, name: &str, uri: &str) {
    ryokan::models::indexers::insert(
        &state.db,
        ryokan::models::indexers::IndexerForm {
            name,
            kind: ryokan::models::indexers::KIND_TORZNAB,
            url: &format!("{uri}/api"),
            api_key: "key",
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        },
    )
    .await
    .unwrap();
    ryokan::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
}

async fn down_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(502).set_body_string("<html>down</html>"))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_search_whose_only_indexer_failed_says_so() {
    // o05: with Nyaa off and Prowlarr not answering, the search ended
    // "no matching release found", as if no such release existed.
    let _gate = ENV_LOCK.lock().await;
    let tracker = down_server().await;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 9870, "Down Show").await;
    ryokan::models::config::save_config(
        &state.db,
        &Config {
            nyaa_enabled: false,
            ..default_config()
        },
    )
    .await
    .unwrap();
    add_torznab(&state, "Prowlarr", &tracker.uri()).await;
    let client = install_recording_default_torrent_client(&state).await;

    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 1)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert!(client.add_calls().is_empty());
    assert_eq!(
        report.skipped,
        ["Episode 1: Prowlarr could not be searched (Indexer returned HTTP 502 Bad Gateway)"],
        "{report:?}"
    );

    // The batch search reports the same way.
    let (_, message) = ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect_err("nothing found");
    assert!(
        message.starts_with("Prowlarr could not be searched"),
        "{message}"
    );
}

#[tokio::test]
async fn a_failed_indexer_beside_one_that_answered_is_named_too() {
    let _gate = ENV_LOCK.lock().await;
    let nyaa = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page("")))
        .mount(&nyaa)
        .await;
    set_nyaa_base(&nyaa.uri());
    let tracker = down_server().await;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 9871, "Half Down Show").await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    let search = || async {
        let axum::response::Json(report) = auto_search_episode(
            axum::extract::State(state.clone()),
            axum::extract::Path((series_id, 1)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await
        .expect("episode search");
        report.skipped
    };
    install_recording_default_torrent_client(&state).await;
    // Every source answered: there is no such release.
    assert_eq!(search().await, ["Episode 1: no matching release found"]);
    add_torznab(&state, "Prowlarr", &tracker.uri()).await;
    assert_eq!(
        search().await,
        [
            "Episode 1: no matching release found, and Prowlarr could not be searched (Indexer returned HTTP 502 Bad Gateway)"
        ]
    );
    unset_nyaa_base();
}

// ─── A missing absolute offset ─────────────────────────────────────

#[tokio::test]
async fn one_episodes_search_fills_in_a_missing_offset() {
    // o05: a season the Sonarr shim's fan-out added has no offset yet.
    // The series search looks it up first, and one episode's button
    // found nothing when the only release is the absolute-numbered one.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[(
        "[SubsPlease] Jujutsu Kaisen - 48 (1080p) [ABCD1234].mkv",
        0x8701,
    )])
    .await;
    let title = "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen";
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 172463, title).await;
    // The rule's source entry is cached, so nothing is asked of AniList.
    let first = detail_for(113415, "Jujutsu Kaisen");
    ryokan::models::metadata_cache::upsert_provider(&state.db, 113415, None, &first)
        .await
        .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 1)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(
        grabbed_titles(&report),
        ["[SubsPlease] Jujutsu Kaisen - 48 (1080p) [ABCD1234].mkv"],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);
    let offset: i32 =
        sqlx::query_scalar("SELECT cumulative_prior_episodes FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(offset, 47);
    unset_nyaa_base();
}

// ─── Two paths after the same episode ──────────────────────────────

/// Nyaa answering `rows` after a while, so another path can grab in the
/// meantime.
async fn slow_nyaa_listing(rows: &[(&str, u64)]) -> MockServer {
    let server = MockServer::start().await;
    let items: String = rows
        .iter()
        .map(|(title, n)| nyaa_row(&format!("{n:040x}"), *n, title, "2.0 GiB", 40))
        .collect();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(nyaa_results_page(&items))
                .set_delay(std::time::Duration::from_millis(600)),
        )
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    server
}

#[tokio::test]
async fn a_series_search_leaves_an_episode_another_path_grabbed_meanwhile() {
    // o12: the upgrade sweep, Wanted's search and RSS each go by what
    // they read before they searched, so two of them took an upgrade of
    // one episode. RSS has sent its release of episode 2 and its client
    // has not answered yet: the row is there, with no episode list.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = slow_nyaa_listing(&[
        ("[Grp] Race Show - 02 [BD 1080p].mkv", 0x8801),
        ("[Grp] Race Show - 03 [BD 1080p].mkv", 0x8802),
    ])
    .await;
    let (state, series_id, client, _root) = series_on_disk(
        9880,
        "Race Show",
        &[(2, "(720p) [WEB]"), (3, "(720p) [WEB]")],
        default_config(),
    )
    .await;
    for ep in [2, 3] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, ep, true)
            .await
            .unwrap();
    }
    let other_hash = format!("{:040x}", 0x99);
    let other = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        ryokan::models::grabbed_torrents::AheadGrab::write(
            &state.db,
            ryokan::models::grabbed_torrents::GrabAhead {
                hash: &other_hash,
                torrent_name: "[RSS] Race Show - 02 [BD 1080p].mkv",
                series_id,
                is_batch: false,
                download_client_id: Some(1),
                source_url: "magnet:",
                automatic: false,
            },
        )
        .await
    };
    let (report, _ahead) = tokio::join!(search_series(&state, series_id), other);
    assert_eq!(
        grabbed_titles(&report),
        ["[Grp] Race Show - 03 [BD 1080p].mkv"],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.starts_with("Episode 2: ") && s.contains("in the meantime")),
        "{report:?}"
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn the_upgrade_sweep_leaves_an_episode_another_path_grabbed_meanwhile() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = slow_nyaa_listing(&[("[Grp] Sweep Race - 02 [BD 1080p].mkv", 0x8811)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9881, "Sweep Race", &[(2, "(720p) [WEB]")], default_config()).await;
    let other = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        // Grabbed and imported already: the file the sweep read is gone.
        let id = ryokan::models::grabbed_torrents::record_grab(
            &state.db,
            &format!("{:040x}", 0x98),
            "[RSS] Sweep Race - 02 [BD 1080p].mkv",
            series_id,
            &[2],
            false,
        )
        .await
        .unwrap()
        .expect("recorded");
        sqlx::query("UPDATE grabbed_torrents SET state = 'imported' WHERE id = ?")
            .bind(id)
            .execute(&state.db)
            .await
            .unwrap();
    };
    let (summary, ()) = tokio::join!(ryokan::services::upgrade::run_once(&state), other);
    let summary = summary.expect("the sweep runs");
    assert_eq!(
        summary.upgrades_grabbed,
        0,
        "{}",
        dump_logs(&state.db).await
    );
    assert!(client.add_calls().is_empty());

    // Nothing took it meanwhile: the next pass does.
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&state.db)
        .await
        .unwrap();
    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(
        summary.upgrades_grabbed,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

/// A second library series under the same media root, with `files` as
/// in [`series_on_disk`].
async fn add_series_on_disk(
    state: &AppState,
    root: &std::path::Path,
    anilist_id: i64,
    title: &str,
    files: &[(i32, &str)],
) -> i64 {
    let id = seed_series_with_cache(state, anilist_id, title).await;
    let folder = root.join(title);
    std::fs::create_dir_all(&folder).unwrap();
    for (ep, tail) in files {
        std::fs::write(folder.join(format!("{title} - {ep:02} {tail}.mkv")), b"x").unwrap();
    }
    id
}

#[tokio::test]
async fn the_upgrade_sweep_tags_no_episode_for_another_series_download() {
    // Review bug 5: one pack covers two library series. The sweep grabs
    // it for the first, finds it again for the second, and wrote
    // `grabbed` tags there with no grab behind them. Every search skips
    // such an episode, and nothing ever clears it.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Packers] Twin Show Side - 01-03 [BD 1080p]", 0x8821)]).await;
    let (state, first, client, root) =
        series_on_disk(9882, "Twin Show", &[(2, "(720p) [WEB]")], default_config()).await;
    let second = add_series_on_disk(
        &state,
        root.path(),
        9883,
        "Twin Show Side",
        &[(2, "(720p) [WEB]")],
    )
    .await;
    // The pack is downloading for the first series already.
    let hash = format!("{:040x}", 0x8821);
    ryokan::models::grabbed_torrents::record_grab(
        &state.db,
        &hash,
        "[Packers] Twin Show Side - 01-03 [BD 1080p]",
        first,
        &[1, 2, 3],
        true,
    )
    .await
    .unwrap()
    .expect("recorded");
    ryokan::models::series::update_allow_upgrades(&state.db, first, false)
        .await
        .unwrap();

    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(summary.upgrades_grabbed, 0);
    assert!(client.add_calls().is_empty(), "{:?}", client.add_calls());
    let tagged: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
            .bind(second)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(tagged, 0);

    // Once the first series' download is over, the same release is the
    // second one's to take.
    sqlx::query("UPDATE grabbed_torrents SET state = 'removed'")
        .execute(&state.db)
        .await
        .unwrap();
    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(
        summary.upgrades_grabbed,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn a_release_the_client_refuses_gives_way_and_the_search_goes_on() {
    // Review bug 6: episode 5's best release sits in qBittorrent under
    // another app's category, which its add answers with an error. The
    // whole search ended there, at every try, and episode 6 was never
    // searched.
    let _gate = ENV_LOCK.lock().await;
    let held = format!("{:040x}", 0x8831);
    let _nyaa = nyaa_listing(&[
        ("[Best] Held Show - 05 [BD 1080p].mkv", 0x8831),
        ("[Next] Held Show - 05 (720p) [WEB].mkv", 0x8832),
        ("[Best] Held Show - 06 [BD 1080p].mkv", 0x8833),
    ])
    .await;
    let (state, series_id, client, _root) =
        series_on_disk(9884, "Held Show", &[], default_config()).await;
    for ep in [5, 6] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, ep, true)
            .await
            .unwrap();
    }
    client.refuse(
        &held,
        "This release is already in qBittorrent under the category \"other\"",
    );
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [
            "[Next] Held Show - 05 (720p) [WEB].mkv",
            "[Best] Held Show - 06 [BD 1080p].mkv"
        ],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    // Nothing is left of the refused one.
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents WHERE hash = ?")
        .bind(&held)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    unset_nyaa_base();
}

#[tokio::test]
async fn a_refused_release_with_nothing_behind_it_is_reported() {
    let _gate = ENV_LOCK.lock().await;
    let held = format!("{:040x}", 0x8841);
    let _nyaa = nyaa_listing(&[("[Best] Held Show - 05 [BD 1080p].mkv", 0x8841)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9885, "Held Show", &[], default_config()).await;
    for ep in [5, 6] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, ep, true)
            .await
            .unwrap();
    }
    client.refuse(&held, "This release is already in qBittorrent");
    let report = search_series(&state, series_id).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert_eq!(
        report.skipped,
        [
            "Episode 5: This release is already in qBittorrent",
            "Episode 6: no matching release found"
        ],
        "{report:?}"
    );

    // A client that cannot be reached still ends the search: every
    // other add would wait out the same timeout.
    client.refuse(&held, "qbit add: error sending request for url");
    let (status, message) = auto_search_series(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect_err("the search ends");
    assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
    assert!(message.contains("error sending request"), "{message}");
    unset_nyaa_base();
}

// ─── A release that is no video ────────────────────────────────────

#[tokio::test]
async fn a_subtitle_file_is_not_taken_as_a_pack() {
    // `... 01-02.ass` is a torrent of one subtitle file. Its extension
    // is cut before the title is read, so it read as the pack of
    // episodes 1-2, was grabbed, and ended the search for the series.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[S&Y-Autism] Sub Show 01-02.ass", 0x8601)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9860, "Sub Show", &[], default_config()).await;
    for episode in [1, 2] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }
    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert!(client.add_calls().is_empty());
    unset_nyaa_base();
}

/// Mark failed asks for another release, but which one is Ryokan's pick:
/// the import replaces the file on disk with it only as an upgrade. The
/// row says so from the moment it is written. It was stamped after the
/// search, and a grab cut off before that read as a person's.
#[tokio::test]
async fn mark_failed_grabs_its_replacement_as_ryokans_own_pick() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[One] Replaced Show - 03 (1080p) [WEB].mkv", 0x7a01),
        ("[Two] Replaced Show - 03 (1080p) [WEB].mkv", 0x7a02),
    ])
    .await;
    let (state, series_id, client, _root) =
        series_on_disk(9960, "Replaced Show", &[], default_config()).await;
    let automatic = || async {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT torrent_name, automatic FROM grabbed_torrents WHERE state = 'pending'",
        )
        .fetch_all(&state.db)
        .await
        .unwrap()
    };

    let axum::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    let first = automatic().await;
    assert_eq!(first[0].1, 0, "one episode's own search is the person's");

    let history = ryokan::models::episode_tags::get_grab_history(&state.db, series_id, 3)
        .await
        .unwrap();
    let form = serde_json::from_value(serde_json::json!({ "history_id": history[0].id })).unwrap();
    let axum::Json(report) = ryokan::handlers::library::episodes::mark_episode_failed(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::Json(form),
    )
    .await
    .expect("mark failed");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    let second = automatic().await;
    assert_eq!(second.len(), 1);
    assert_ne!(second[0].0, first[0].0, "another release");
    assert_eq!(second[0].1, 1);
    assert_eq!(client.add_calls().len(), 2);
    unset_nyaa_base();
}

// ─── A one-episode entry and a series of the same name ──────────

/// The 2013 film "Little Witch Academia" in the library, missing and
/// monitored, with the 2017 series as AniList relates and titles it in
/// the film's cached detail. The series is not in the library.
async fn film_beside_its_series(
    anilist_id: i64,
) -> (
    AppState,
    i64,
    AnimeDetail,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    let title = "Little Witch Academia";
    let (state, series_id, client, root) =
        series_on_disk(anilist_id, title, &[], default_config()).await;
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', episodes = 1, status = 'FINISHED', \
         season_year = 2013 WHERE id = ?",
    )
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    let detail = AnimeDetail {
        format: "MOVIE".into(),
        episodes: Some(1),
        season_year: Some(2013),
        end_year: Some(2013),
        relations: vec![ryokan::services::anilist::RelatedEntry {
            id: anilist_id + 1,
            id_mal: None,
            title_romaji: "Little Witch Academia (TV)".into(),
            title_english: "Little Witch Academia (TV)".into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(25),
            relation_type: "ALTERNATIVE".into(),
            season_year: Some(2017),
            media_type: "ANIME".into(),
        }],
        ..detail_for(anilist_id, title)
    };
    ryokan::models::metadata_cache::upsert(&state.db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, true)
        .await
        .unwrap();
    (state, series_id, detail, client, root)
}

const SERIES_BD: &str = "[Asenshi] Little Witch Academia [BD 810p AAC]";
const SERIES_PACK: &str = "[MiniMTBB] Little Witch Academia S1 (BD 1080p)";
const FILM_BD: &str = "[Commie] Little Witch Academia (2013) [BD 1080p AAC]";

/// A series' disc release names no episode, like a film's one release.
/// The series search of the film took the 25-episode series' BD for it,
/// titled plainly or as a pack. The film's own release, which names its
/// year, is still taken.
#[tokio::test]
async fn a_series_search_leaves_the_series_disc_release_for_the_film_of_its_name() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[(SERIES_BD, 0x8101), (SERIES_PACK, 0x8102)]).await;
    let (state, series_id, _detail, client, _root) = film_beside_its_series(9811).await;

    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert!(client.add_calls().is_empty());
    assert!(
        report.skipped.iter().any(|line| line
            .contains("2 release(s) named no episode and could be a series of the same name")
            && line.contains("(also Little Witch Academia (TV))")),
        "{report:?}"
    );
    unset_nyaa_base();

    let _nyaa = nyaa_listing(&[
        (SERIES_BD, 0x8101),
        (SERIES_PACK, 0x8102),
        (FILM_BD, 0x8103),
    ])
    .await;
    let report = search_series(&state, series_id).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(report.grabbed[0].release_title, FILM_BD);
    assert_eq!(client.add_calls().len(), 1);
    unset_nyaa_base();
}

/// One episode's own Auto search button picks by itself too, and the
/// interactive list still shows the release for a person to take.
#[tokio::test]
async fn the_films_own_search_button_leaves_it_and_the_interactive_list_keeps_it() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[(SERIES_BD, 0x8111), (FILM_BD, 0x8113)]).await;
    let (state, series_id, detail, client, _root) = film_beside_its_series(9821).await;
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];

    let listed = find_all_for_target(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Single,
        true,
        &cfs,
        &state.indexers,
    )
    .await;
    let tie_of = |title: &str| {
        let row = listed
            .iter()
            .find(|r| r.title == title)
            .unwrap_or_else(|| panic!("{title} is listed: {listed:?}"));
        row.score_breakdown
            .iter()
            .find(|part| part.label == "Franchise identity")
            .map(|part| (part.delta, part.detail.clone().unwrap_or_default()))
    };
    assert_eq!(
        tie_of(SERIES_BD),
        Some((-10, "fits Little Witch Academia (TV) as well".to_string()))
    );
    assert_eq!(tie_of(FILM_BD), None);

    let axum::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 1)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(report.grabbed[0].release_title, FILM_BD);
    assert_eq!(client.add_calls().len(), 1);
    unset_nyaa_base();
}

/// AniList relates no series to this film, but one of the same name is
/// in the library: its disc release is not the film's either, unless the
/// title's year says so.
#[tokio::test]
async fn a_library_series_of_the_films_name_keeps_its_disc_release() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Group] Blue Summer [BD 1080p]", 0x8121)]).await;
    let (state, film_id, client, _root) =
        series_on_disk(9831, "Blue Summer", &[], default_config()).await;
    make_film(&state, film_id, 9831, "Blue Summer").await;
    ryokan::models::monitoring::set_episode_monitored(&state.db, film_id, 1, true)
        .await
        .unwrap();

    // Alone in the library, the unnumbered BD is the film.
    let report = search_series(&state, film_id).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(client.add_calls().len(), 1);
    unset_nyaa_base();

    // The same search with the series in the library, and no grab yet.
    let _nyaa = nyaa_listing(&[
        ("[Group] Blue Summer [BD 720p]", 0x8122),
        ("[Group] Blue Summer (2012) [BD 720p]", 0x8123),
    ])
    .await;
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM episode_quality_tags")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE series SET season_year = 2012 WHERE id = ?")
        .bind(film_id)
        .execute(&state.db)
        .await
        .unwrap();
    let series_id = ryokan::test_support::seed_series(&state.db, 9832, "Blue Summer").await;
    sqlx::query(
        "UPDATE series SET format = 'TV', episodes = 12, season_year = 2020, \
         end_year = 2020 WHERE id = ?",
    )
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    let report = search_series(&state, film_id).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(
        report.grabbed[0].release_title,
        "[Group] Blue Summer (2012) [BD 720p]"
    );
    unset_nyaa_base();
}
