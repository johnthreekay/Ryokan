//! Wiremock coverage for `services::auto_search::find_all_for_target` and
//! the handlers above it: alias matching, sibling rejection, season
//! filtering, the SeaDex bypass and the multi-phase query sweep. Nyaa is a
//! wiremock behind `RYOKAN_NYAA_API_BASE`; a person's searches read its
//! HTML page (`nyaa::search`), the automatic ones the RSS form
//! (`nyaa::search_rss`). Tests here serialize on `ENV_LOCK`.

use ryokan::AppState;
use ryokan::models::config::Config;
use ryokan::services::anilist::AnimeDetail;
use ryokan::services::auto_search::{
    EpisodeSetHit, GateDiagnostics, SearchMemo, SearchTarget, find_all_for_target,
    find_ranked_for_target, search_episode_set, select_episode_set,
};
use ryokan::services::custom_formats::CompiledCustomFormat;
use ryokan::services::nyaa::{Asked, SearchResult};
use ryokan::test_support::{build_test_app_state, in_memory_pool};
use sqlx::SqlitePool;
use std::sync::LazyLock;
use tokio::sync::Mutex;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serializes the tests here around the process-wide
/// `RYOKAN_NYAA_API_BASE`. Under nextest each test has its own process
/// anyway.
static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

// ─── Nyaa fixture builders ───────────────────────────────────────

/// The RSS form of a Nyaa search (`?page=rss`) wrapping `items_xml`. The
/// channel's own title is not a release. Fewer than 75 items, so has_next
/// stays false.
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

/// One Nyaa RSS item with the fields the parser reads. `info_hash` is the
/// 40-char hex Nyaa prints: the parser builds the magnet from it, and it is
/// the candidate's dedup key.
fn nyaa_row(info_hash: &str, view_id: u64, title: &str, size: &str, seeders: i32) -> String {
    nyaa_row_posted(info_hash, view_id, title, size, seeders, "01 Apr 2024")
}

/// [`nyaa_row`] for a release posted on `day` (`01 Apr 2024`).
fn nyaa_row_posted(
    info_hash: &str,
    view_id: u64,
    title: &str,
    size: &str,
    seeders: i32,
    day: &str,
) -> String {
    let title = title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<item>
  <title>{title}</title>
  <link>https://nyaa.si/download/{view_id}.torrent</link>
  <guid isPermaLink="true">https://nyaa.si/view/{view_id}</guid>
  <pubDate>{day} 12:00:00 -0000</pubDate>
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

/// The HTML results page listing the items of `rss` (a
/// `nyaa_results_page`): the table the scraper reads, eight `<td>` cells a
/// row.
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

/// Nyaa's answer for the items of an RSS page, in the form the request
/// asked for: RSS for automatic searches, HTML for a person's.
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

/// The first batch the batch button would send, and what was turned away
/// before it.
async fn find_best_batch_for_target(
    db: &sqlx::SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[ryokan::services::custom_formats::CompiledCustomFormat],
    indexers: &ryokan::IndexerCache,
) -> (
    Option<ryokan::services::nyaa::SearchResult>,
    ryokan::services::auto_search::GateDiagnostics,
) {
    let mut found = ryokan::services::auto_search::find_batches_for_target(
        db, detail, config, target, cfs, indexers,
    )
    .await;
    (found.next().await, found.turned_away)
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

/// The AppState `find_all_for_target` reads: no download client, no
/// indexers (Nyaa is the only source), no CFs.
async fn build_state() -> AppState {
    let db = in_memory_pool().await;
    build_test_app_state(db, None)
}

/// The best of what an automatic search ranks, and what its gate turned
/// away.
#[allow(clippy::too_many_arguments)]
async fn find_best_for_target_with_diag(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    allow_batch: bool,
    batch_episode_match: bool,
    cfs: &[CompiledCustomFormat],
    indexers: &ryokan::IndexerCache,
    memo: Option<&SearchMemo>,
    asked: Asked,
) -> (Option<SearchResult>, GateDiagnostics) {
    let (ranked, diag) = find_ranked_for_target(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers,
        memo,
        asked,
    )
    .await;
    (ranked.into_iter().next(), diag)
}

#[allow(clippy::too_many_arguments)]
async fn find_best_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    allow_batch: bool,
    batch_episode_match: bool,
    cfs: &[CompiledCustomFormat],
    indexers: &ryokan::IndexerCache,
    memo: Option<&SearchMemo>,
    asked: Asked,
) -> Option<SearchResult> {
    find_best_for_target_with_diag(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers,
        memo,
        asked,
    )
    .await
    .0
}

/// The Wanted page's episode-set search, whole.
async fn find_all_for_episodes(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    episodes: &[i32],
    cfs: &[CompiledCustomFormat],
    indexers: &ryokan::IndexerCache,
) -> Vec<EpisodeSetHit> {
    let results = search_episode_set(db, detail, config, episodes, cfs, indexers).await;
    select_episode_set(db, detail, config, results, episodes).await
}

/// Points the Nyaa seam at the wiremock. Hold `ENV_LOCK`.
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

/// The metadata providers' bases, pointed at the wiremock too: a search
/// that adds a series starts its hydration, which would otherwise ask
/// AniList. Under `ENV_LOCK`.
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
    // A 5xx or 429 page has no result rows; it must not read as an empty result
    // ("nothing found").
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

    // The collectors keep only hits, so the list is still empty, but the
    // failure is on record.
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
        &cfs,
        &state.indexers,
    )
    .await;
    assert!(results.is_empty());
    let noted = ryokan::services::nyaa::search_failure_since(started)
        .expect("the failed queries are on record");
    assert!(noted.contains("HTTP 500"), "{noted}");

    // Nyaa answers again, with nothing: a plain empty list.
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
            "[GroupA] Wire Show - 05 (1080p) [ABCD1234].mkv",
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
    // The same outage at the handler, with Nyaa the only source: the modal says
    // Nyaa could not be searched, an API caller gets the upstream error, and
    // the empty list stays out of the 5-minute cache. The indexer half is in
    // the handler tests.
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
    // Smallest happy path: one row sharing the AL title's tokens, for the
    // target episode, comes back with score > 0.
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

    let results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;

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
    // A well-formed page with zero rows gives an empty Vec, with no panic in
    // the SeaDex / extended-alias / group-query fallbacks.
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

    let results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;
    assert!(
        results.is_empty(),
        "no Nyaa rows must produce no candidates: got {results:?}"
    );

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_filters_unrelated_titles_via_alias_match() {
    // The alias-match gate: of two rows, only the one matching the AL title's
    // tokens survives.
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

    let results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;

    // At minimum the matching row is present, and the unrelated one doesn't
    // outrank it.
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
    // `SearchTarget::Episode(N)` drops releases for other episodes unless
    // they're batches.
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

    let results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;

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
    // With `preferred_groups` set and no uploader restriction, a second pass
    // prefixes each query with the group name ("SubsPlease Test Show 01").
    // Counted by Nyaa requests rather than query contents, which are tested
    // elsewhere.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&nyaa_row(
            "6666666666666666666666666666666666666666",
            400,
            "[Group] Test Show - 02 (1080p) [WEB].mkv",
            "1.0 GiB",
            40,
        ))))
        // The canonical pass alone varies in count; at least two hits shows the
        // group pass fired too.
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

    let _results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_skips_group_pass_when_restrict_user_active() {
    // With `restrict_to_uploader` set the group pass is skipped (`?u=<name>`
    // already scopes to one uploader). The canonical pass's request count
    // varies, so this asserts every query goes to `/user/<name>` and none
    // carries a group prefix.
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .expect(0)
        .mount(&server)
        .await;
    // No query may carry the group prefix (`<Group> <alias> - <ep>` or `<Group>
    // <alias> <ep>`).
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

    let _results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;

    unset_nyaa_base();
}

/// Seeds the franchise-alias path for the absolute-offset pass:
/// `series.cumulative_prior_episodes = N` (so `absolute_offset = N`), a
/// `provider_relations_cache` PREQUEL row to a synthetic root, and a
/// `provider_metadata_cache` row giving that root's `title_romaji`.
/// `resolve_franchise_aliases` joins the two caches and returns the root's
/// title.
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
    // The franchise pass: with `absolute_offset = 47` and franchise alias "Test
    // Franchise", episode 9 is searched as "Test Franchise 56". The
    // `.expect(0)` mocks catch a pass run with the canonical aliases ("Test
    // Show 56") or the relative target ("Test Franchise 9").
    let _gate = ENV_LOCK.lock().await;

    let server = MockServer::start().await;
    // Franchise root title with the absolute number (9 + 47).
    Mock::given(method("GET"))
        .and(query_param("q", "Test Franchise 56"))
        .respond_with(Listing(nyaa_results_page("")))
        .expect(1..)
        .mount(&server)
        .await;
    // Wrong aliases or wrong target must not be asked.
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
    // Canonical-pass queries ("Test Show 09" and variants): empty bodies.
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

    let _results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;

    // The `.expect(N)` constraints are checked at server drop.

    unset_nyaa_base();
}

#[tokio::test]
async fn find_all_for_target_dedups_same_info_hash_across_query_passes() {
    // Several queries returning the same info_hash collapse to one entry per
    // (source_tag, info_hash).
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

    let results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;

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
    // Nyaa and the indexers are asked in parallel within a query phase. Nyaa
    // answers after `NYAA_DELAY`, so an indexer request arriving sooner than
    // that after the first Nyaa request was sent while Nyaa was still
    // answering. Checked for both the interactive (`find_all_for_target`) and
    // automatic (`find_best_for_target`) collectors, with both sources'
    // releases coming back.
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
        whole_torrents: false,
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

    let results =
        find_all_for_target(&state.db, &detail, &cfg, &target, &cfs, &state.indexers).await;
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

/// An adult site's upload named like an episode of a TV series is no
/// automatic grab. The interactive list still shows it.
#[tokio::test]
async fn an_adult_upload_is_listed_for_a_person_but_never_taken_by_a_search() {
    use std::sync::Arc;

    let _gate = ENV_LOCK.lock().await;
    let nyaa = MockServer::start().await;
    let empty = nyaa_results_page("");
    for (rss_form, body) in [(false, html_results_page(&empty)), (true, empty)] {
        Mock::given(method("GET"))
            .and(path("/"))
            .and(move |request: &wiremock::Request| asks_for_rss(request) == rss_form)
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&nyaa)
            .await;
    }
    set_nyaa_base(&nyaa.uri());
    let torznab = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><item>
  <title>Shingeki no Kyojin 01 HD.mkv</title>
  <guid>g-adult</guid>
  <enclosure url="http://server/dl/adult" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="4"/>
  <torznab:attr name="infohash" value="8888888888888888888888888888888888888888"/>
  <torznab:attr name="category" value="6000"/>
</item></channel></rss>"#,
        ))
        .mount(&torznab)
        .await;

    let state = build_state().await;
    let row = ryokan::models::indexers::Indexer {
        id: 9102,
        name: "sukebei".to_string(),
        kind: ryokan::models::indexers::KIND_TORZNAB.to_string(),
        url: format!("{}/api", torznab.uri()),
        api_key: "k".to_string(),
        priority: 25,
        enabled: true,
        is_private_tracker: false,
        whole_torrents: false,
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
        caps_json: r#"{"categories":[{"id":6000,"name":"XXX","subcategories":[]}],"search_modes":[],"max_limit":null,"default_limit":null}"#.to_string(),
        caps_refreshed_at: None,
        created_at: 0,
        updated_at: 0,
    };
    *state.indexers.write().await = Arc::new(vec![
        ryokan::services::indexers::torznab::TorznabIndexer::from_row_arc(&row)
            .expect("indexer must build"),
    ]);

    let detail = detail_for(1107, "Shingeki no Kyojin");
    let cfg = default_config();
    let target = SearchTarget::Episode(1);
    let listed = find_all_for_target(&state.db, &detail, &cfg, &target, &[], &state.indexers).await;
    let best = find_best_for_target(
        &state.db,
        &detail,
        &cfg,
        &target,
        true,
        false,
        &[],
        &state.indexers,
        None,
        Asked::Automatically,
    )
    .await;
    unset_nyaa_base();
    assert!(
        listed.iter().any(|r| r.info_hash.starts_with("8888")),
        "{listed:?}"
    );
    assert!(best.is_none(), "{best:?}");
}

// ─── Handler-level coverage ──────────────────────────────────────
//
// The `auto_search_episode` handler resolves the series context, builds the
// SearchTarget, runs `run_auto_search_targets_with_upgrades` (which picks
// with `find_best_for_target` and dispatches to a `DownloadClient`) and
// records a grab row. The happy path needs cache-seeded metadata (no AL), a
// Nyaa wiremock with a matching release, and a recording client as the
// torrent default.

use async_trait::async_trait;
use ryokan::DownloadClientPool;
use ryokan::handlers::library::search::{AutoSearchQuery, auto_search_episode, auto_search_series};
use ryokan::services::download_client::{
    AddOutcome, DownloadClient, DownloadItem, DownloadItemState, SelectiveOutcome,
};
use std::sync::Mutex as StdMutex;

/// Records `add_torrent_returning_id` calls for `add_calls()`. Other
/// methods no-op.
struct AutoSearchRecordingClient {
    add_calls: StdMutex<Vec<(String, String)>>, // (url, info_hash)
    /// Info hashes whose add is answered with an error.
    refused: StdMutex<std::collections::HashMap<String, String>>,
    /// What `list_scoped` answers.
    listed: StdMutex<Vec<DownloadItem>>,
    /// How long an add takes to be answered.
    add_takes: std::time::Duration,
}

impl AutoSearchRecordingClient {
    fn new() -> Self {
        Self {
            add_calls: StdMutex::new(Vec::new()),
            refused: StdMutex::default(),
            listed: StdMutex::default(),
            add_takes: std::time::Duration::ZERO,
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
impl ryokan::test_support::FakeClient for AutoSearchRecordingClient {
    async fn add_torrent(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        if let Some(error) = self.refused.lock().unwrap().get(info_hash) {
            return Err(error.clone());
        }
        self.add_calls
            .lock()
            .unwrap()
            .push((url.to_string(), info_hash.to_string()));
        tokio::time::sleep(self.add_takes).await;
        Ok(AddOutcome::Added)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(self.listed.lock().unwrap().clone())
    }
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        ryokan::test_support::FakeClient::list_scoped(self).await
    }
}

/// Installs one recording client at id 1 as the torrent default and returns
/// it.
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

/// Seeds a series and its AnimeDetail in the metadata cache, so
/// `resolve_series_context` never asks AL.
async fn seed_series_with_cache(state: &AppState, anilist_id: i64, title: &str) -> i64 {
    let series_id = ryokan::test_support::seed_series(&state.db, anilist_id, title).await;
    let detail = detail_for(anilist_id, title);
    // The row carries its entry's status, as a refreshed row does: with no
    // status the default mode can't tell that nothing of a finished series is
    // still ahead.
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

/// The one grab there is: a person asked for it, and picked no release.
async fn assert_found_by_a_persons_search(state: &AppState) {
    let id: i64 = sqlx::query_scalar("SELECT id FROM grabbed_torrents")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert!(!ryokan::models::grabbed_torrents::is_automatic(&state.db, id).await);
    assert!(!ryokan::models::grabbed_torrents::is_picked_by_person(&state.db, id).await);
}

#[tokio::test]
async fn auto_search_episode_handler_grabs_matching_release_end_to_end() {
    // Full happy path: the handler picks the only candidate, dispatches it to
    // the torrent default (via `client_for_grab`), writes the grab row and the
    // quality tag, and reports one grab.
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

    let calls = client.add_calls();
    assert_eq!(calls.len(), 1, "exactly one add_torrent call expected");
    // The url is the magnet, the hash its v1 infohash.
    assert!(calls[0].0.starts_with("magnet:?xt="));
    assert!(calls[0].1.starts_with("fedcba9876543210"));

    let row: (i64, String, String) = sqlx::query_as(
        "SELECT series_id, episode_numbers, hash FROM grabbed_torrents WHERE torrent_name LIKE ?",
    )
    .bind("%Auto Search Show%")
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(row.1, "[3]");
    assert!(row.2.starts_with("fedcba9876543210"));
    assert_found_by_a_persons_search(&state).await;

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

/// Nyaa's own listing for `Rilakkuma 37`, and a Custom Format for one group:
/// its release writes no brackets, so everything after the one-word name
/// stands beside it.
#[tokio::test]
async fn a_one_word_shows_scene_release_wins_by_its_custom_format() {
    let _gate = ENV_LOCK.lock().await;

    let varyg = "RILAKKUMA S01E37 1080p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Dual-Audio, Multi-Subs)";
    let varyg_hash = "df60a1a981326fb997c8cdd0021cc702ea3da724";
    let rows: String = [
        (
            "bead0eb61ef90841bdcde0ec1512555b99906eda",
            2198863,
            "[Erai-raws] Rilakkuma - 37 [1080p CR WEBRip HEVC AAC][MultiSub][C6A3705D]",
            "19.5 MiB",
            15,
        ),
        (varyg_hash, 2198849, varyg, "96.4 MiB", 15),
        (
            "83f77025b860b38d01e62b05ccaebc3a1b88ff61",
            2198840,
            "[Erai-raws] Rilakkuma - 37 [1080p CR WEB-DL AVC AAC][MultiSub][3D8FAF7E]",
            "90.7 MiB",
            18,
        ),
        (
            "83cf7d3061f4e5a0ad2a2c44fb645c9a38a24779",
            2198838,
            "[SubsPlease] Rilakkuma - 37 (1080p) [352CD88B].mkv",
            "93.7 MiB",
            47,
        ),
    ]
    .into_iter()
    .map(|(hash, id, title, size, seeders)| {
        nyaa_row_posted(hash, id, title, size, seeders, "19 Dec 2026")
    })
    .collect();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let anilist_id: i64 = 183231;
    let state = build_state().await;
    seed_series_with_cache(&state, anilist_id, "Rilakkuma").await;
    let client = install_recording_default_torrent_client(&state).await;
    ryokan::models::custom_formats::insert(
        &state.db,
        "VARYG",
        None,
        r#"{"name":"VARYG","specifications":[{"name":"group","implementation":"ReleaseGroupSpecification","fields":{"value":"^VARYG$"}}]}"#,
        1000,
        "manual",
    )
    .await
    .unwrap();
    ryokan::services::custom_formats::rebuild_cf_cache(&state.custom_formats, &state.db).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 37_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    unset_nyaa_base();

    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert_eq!(report.grabbed.len(), 1, "report={report:?}");
    assert_eq!(report.grabbed[0].release_title, varyg);
    let calls = client.add_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, varyg_hash);
}

/// The search buttons while another connection holds the database, for the
/// whole search or only from when the client is asked. With its row written
/// ahead, the release counts as grabbed. With no row at all, the answer says
/// that the grab was not saved, blames no other series, and the button
/// pressed again saves it.
#[tokio::test]
async fn a_search_into_a_locked_database_is_saved_or_can_be_run_again() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let releases = [
        "[Group] Auto Search Show - 03 (1080p) [WEB].mkv",
        "[Group] Auto Search Show - 01-12 (1080p) [WEB] [Batch]",
    ];
    let items: String = (1..)
        .zip(releases)
        .map(|(view, title)| nyaa_row(&format!("{view:040x}"), view, title, "1.4 GiB", 80))
        .collect();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&items)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    set_provider_bases(&server.uri());

    for (batch, whole_search) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("batch {batch}, locked for the whole search {whole_search}");
        let dir = tempfile::TempDir::new().unwrap();
        let db = ryokan::test_support::lockable_pool(dir.path()).await;
        let client = std::sync::Arc::new(AutoSearchRecordingClient {
            add_takes: std::time::Duration::from_millis(300),
            ..AutoSearchRecordingClient::new()
        });
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let series_id = seed_series_with_cache(&state, 9001, "Auto Search Show").await;
        // What the button's answer says went wrong, if anything did.
        let press = || async {
            let state = axum::extract::State(state.clone());
            let query = axum::extract::Query(AutoSearchQuery::default());
            if batch {
                let id = axum::extract::Path(series_id);
                ryokan::handlers::library::search::search_batch_releases(state, id, query)
                    .await
                    .err()
                    .map(|(_, message)| message)
            } else {
                let episode = axum::extract::Path((9001, 3_i32));
                let report = auto_search_episode(state, episode, query).await.unwrap().0;
                assert_eq!(report.grabbed.is_empty(), !report.skipped.is_empty());
                report.skipped.first().cloned()
            }
        };
        let rows = || async {
            sqlx::query_as::<_, (String, String)>(
                "SELECT state, episode_numbers FROM grabbed_torrents",
            )
            .fetch_all(&db)
            .await
            .unwrap()
        };
        let pending = |episodes: &str| [("pending".to_string(), episodes.to_string())];

        if !whole_search {
            let lock = async {
                while client.add_calls().is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                db.begin_with("BEGIN IMMEDIATE").await.unwrap()
            };
            let (wrong, writer) = tokio::join!(press(), lock);
            writer.rollback().await.unwrap();
            assert_eq!(wrong, None, "{case}");
            assert_eq!(rows().await, pending("[]"), "{case}");
            continue;
        }
        let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let wrong = press().await;
        writer.rollback().await.unwrap();
        let wrong = wrong.expect("a release with no grab is not a grab");
        assert!(wrong.contains("could not save the grab"), "{case}: {wrong}");
        assert_eq!(client.add_calls().len(), 1, "{case}");
        assert_eq!(rows().await, [], "{case}");

        assert_eq!(press().await, None, "{case}");
        let episodes = if batch {
            "[1,2,3,4,5,6,7,8,9,10,11,12]"
        } else {
            "[3]"
        };
        assert_eq!(rows().await, pending(episodes), "{case}");
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_handler_returns_empty_grabbed_when_nyaa_has_no_results() {
    // No matching rows: the target is reported skipped and nothing is grabbed.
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
    // With no download client the handler answers 400 "Download client not
    // configured" before any Nyaa request.
    let _gate = ENV_LOCK.lock().await;
    unset_nyaa_base();

    let anilist_id: i64 = 9003;
    let state = build_state().await;
    let _series_id = seed_series_with_cache(&state, anilist_id, "No Client Show").await;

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
    // A reordered title is a fuzzy match, which the automatic path doesn't
    // take: nothing is grabbed, and the report says what it saw and what to do.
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

/// Polls the recording client until it has seen `n` add calls or the budget
/// runs out. The re-search runs detached after the sweep returns.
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

    // The condemned release still tops the page on seeders; the re-search skips
    // it (blocklisted by the remediation) and takes the runner-up.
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

/// The client's failure report for a download.
fn errored_item(hash: &str, name: &str) -> DownloadItem {
    DownloadItem {
        hash: hash.to_string(),
        name: name.to_string(),
        size: 0,
        progress: 0.4,
        dlspeed: 0,
        state: "error".to_string(),
        category: "anime".to_string(),
        eta: 0,
        save_path: String::new(),
        content_path: String::new(),
        state_kind: DownloadItemState::Errored,
        seeding_done: false,
    }
}

/// Pending grabs by episode list and title.
async fn pending_grabs(db: &sqlx::SqlitePool) -> Vec<(Vec<i32>, String)> {
    let mut grabs: Vec<_> = ryokan::models::grabbed_torrents::get_all_pending(db)
        .await
        .unwrap()
        .into_iter()
        .map(|g| (g.episode_numbers, g.torrent_name))
        .collect();
    grabs.sort();
    grabs
}

/// A disk that filled up fails several of a season's downloads at once.
/// They are one failure to the loop breaker, so each episode is searched for
/// again. Post-processing on or off.
#[tokio::test]
async fn every_episode_that_fails_in_one_pass_is_searched_for_again() {
    let _gate = ENV_LOCK.lock().await;
    for post_processing in [true, false] {
        failed_episodes_are_searched_for_again(post_processing).await;
    }
}

async fn failed_episodes_are_searched_for_again(post_processing: bool) {
    let _nyaa = nyaa_listing(&[
        ("[Wrong] Research Show - 03 (1080p) [WEB].mkv", 0x9a03),
        ("[Wrong] Research Show - 04 (1080p) [WEB].mkv", 0x9a04),
        ("[Wrong] Research Show - 05 (1080p) [WEB].mkv", 0x9a05),
        ("[Right] Research Show - 03 (1080p) [WEB].mkv", 0x9b03),
        ("[Right] Research Show - 04 (1080p) [WEB].mkv", 0x9b04),
        ("[Right] Research Show - 05 (1080p) [WEB].mkv", 0x9b05),
    ])
    .await;
    let (state, series_id, client, _root) = series_on_disk(
        9013,
        "Research Show",
        &[],
        Config {
            post_processing_enabled: post_processing,
            auto_redownload_failed: true,
            ..default_config()
        },
    )
    .await;
    for ep in 3..=5 {
        let hash = format!("{:040x}", 0x9a00 + ep);
        let title = format!("[Wrong] Research Show - {ep:02} (1080p) [WEB].mkv");
        ryokan::test_support::seed_grabbed_torrent(&state.db, series_id, &hash, &title, &[ep])
            .await;
        client
            .listed
            .lock()
            .unwrap()
            .push(errored_item(&hash, &title));
    }

    ryokan::services::post_processing::run_once(&state).await;

    assert_eq!(
        wait_for_log_like(
            &state.db,
            "Re-search after a failed download for 3 releases of %grabbed 3 release(s)"
        )
        .await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    let again = pending_grabs(&state.db).await;
    assert_eq!(again.len(), 3, "{again:?}");
    let failed: Vec<(String, String)> =
        sqlx::query_as("SELECT torrent_name, state FROM grabbed_torrents WHERE state = 'failed'")
            .fetch_all(&state.db)
            .await
            .unwrap();
    assert_eq!(failed.len(), 3, "{failed:?}");
    assert!(
        again.iter().all(|(_, title)| title.starts_with("[Right]")),
        "{again:?}"
    );
    unset_nyaa_base();
}

/// The download of an upgrade fails. The file on disk is still there, so
/// the re-search takes nothing that is no upgrade of it: the import would
/// refuse the release after the download and blocklist it.
#[tokio::test]
async fn a_failed_upgrade_is_replaced_by_an_upgrade_only() {
    let _gate = ENV_LOCK.lock().await;
    let failed = "[Bd] Replaced Show - 03 (1080p) [BD].mkv";
    let web = "[One] Replaced Show - 03 (1080p) [WEB].mkv";
    let other_bd = "[Two] Replaced Show - 03 (1080p) [BD].mkv";
    for (listing, taken) in [
        (vec![(failed, 0x7c01), (web, 0x7c02)], None),
        (
            vec![(failed, 0x7c01), (web, 0x7c02), (other_bd, 0x7c03)],
            Some(other_bd),
        ),
    ] {
        let _nyaa = nyaa_listing(&listing).await;
        let (state, series_id, client, _root) = series_on_disk(
            9964,
            "Replaced Show",
            &[(3, "(1080p) [WEB]")],
            Config {
                post_processing_enabled: true,
                auto_redownload_failed: true,
                ..default_config()
            },
        )
        .await;
        let hash = format!("{:040x}", 0x7c01);
        ryokan::test_support::seed_grabbed_torrent(&state.db, series_id, &hash, failed, &[3]).await;
        client
            .listed
            .lock()
            .unwrap()
            .push(errored_item(&hash, failed));

        ryokan::services::post_processing::run_once(&state).await;

        assert_eq!(
            wait_for_log_like(&state.db, "Re-search after a failed download for %").await,
            1,
            "{}",
            dump_logs(&state.db).await
        );
        let grabs = pending_grabs(&state.db).await;
        assert_eq!(
            grabs.iter().map(|(_, title)| title.as_str()).next(),
            taken,
            "{grabs:?}"
        );
        // Its row has the settings it was chosen under, still the same.
        let stamps: Vec<(i64, bool)> = sqlx::query_as(
            "SELECT id, upgrade_settings IS NOT NULL FROM grabbed_torrents WHERE state = 'pending'",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        for (id, stamped) in stamps {
            assert!(stamped);
            assert!(
                !ryokan::models::grabbed_torrents::upgrade_settings_changed(&state.db, id).await
            );
        }
    }
    unset_nyaa_base();
}

/// SABnzbd could not get a release's NZB (the indexer's daily grab limit).
/// The re-search takes the next best release, not the refused one again;
/// a later search, with the limit reset, takes the best one.
#[tokio::test]
async fn a_release_the_client_never_got_is_skipped_by_its_re_search_only() {
    let _gate = ENV_LOCK.lock().await;
    // SABnzbd waits as long as the indexer says, which can be over a day.
    for grabbed in ["-1 hour", "-30 hours"] {
        a_refused_release_is_replaced_once(grabbed).await;
    }
}

async fn a_refused_release_is_replaced_once(grabbed: &str) {
    let best = "[Wrong] Research Show - 03 (1080p) [WEB].mkv";
    let next_best = "[Right] Research Show - 03 (720p) [WEB].mkv";
    let post = (
        "p1",
        "Sun, 20 Dec 2026 05:02:58 +0000",
        "Sun, 20 Dec 2026 05:00:00 +0000",
    );
    let (_nyaa, _usenet, state, series_id, sab) = usenet_only_fixture_serving(
        9012,
        "Research Show",
        newznab_posts(best, &[post]),
        &[(next_best, 0x9012)],
    )
    .await;
    let torrents = RoutedClient::new("torrent", None);
    install_clients(
        &state,
        &[(7, sab.clone()), (8, torrents.clone())],
        Some(8),
        Some(7),
    )
    .await;
    let media_root = tempfile::tempdir().unwrap();
    sqlx::query(
        "UPDATE config SET post_processing_enabled = 1, media_root = ?, \
         auto_redownload_failed = 1",
    )
    .bind(media_root.path().to_string_lossy().into_owned())
    .execute(&state.db)
    .await
    .unwrap();
    let report = search_episode_3(&state, series_id).await;
    assert_eq!(grabbed_titles(&report), [best], "{report:?}");
    let (grab_id, job): (i64, String) = sqlx::query_as("SELECT id, hash FROM grabbed_torrents")
        .fetch_one(&state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', ?)")
        .bind(grabbed)
        .execute(&state.db)
        .await
        .unwrap();
    sab.listed.lock().unwrap().push(DownloadItem {
        hash: job,
        name: "http://indexer/3".to_string(),
        size: 0,
        progress: 1.0,
        dlspeed: 0,
        state: "Failed".to_string(),
        category: "anime".to_string(),
        eta: 0,
        save_path: String::new(),
        content_path: String::new(),
        state_kind: DownloadItemState::NotFetched,
        seeding_done: false,
    });

    ryokan::services::post_processing::run_once(&state).await;

    assert_eq!(
        wait_for_log_like(
            &state.db,
            "Re-search after a failed download for '[Wrong] Research Show%grabbed 1 release(s)"
        )
        .await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(sab.adds().len(), 1, "{grabbed}");
    assert_eq!(torrents.adds().len(), 1, "{grabbed}");
    let old = ryokan::models::grabbed_torrents::get_by_id(&state.db, grab_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.state, "removed");

    // The next day, with the replacement given up on.
    for sql in [
        "DELETE FROM grabbed_torrents WHERE state = 'pending'",
        "DELETE FROM episode_quality_tags",
    ] {
        sqlx::query(sql).execute(&state.db).await.unwrap();
    }
    let report = search_episode_3(&state, series_id).await;
    assert_eq!(grabbed_titles(&report), [best], "{report:?}");
    assert_eq!(sab.adds().len(), 2);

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
    // Leave a stray re-search time to show up.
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

    // The only release names the show as one group does, not as AniList does.
    // With that name as an alternate title, the search asks Nyaa for it and
    // takes the release as an exact match.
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

// ─── A second cour numbered on from the first ────────────────────

/// Answers a search as Nyaa does: the releases whose titles hold every word
/// of the query, a number inside a word included (`17` finds `S02E17`).
struct Index(Vec<(&'static str, &'static str, u64, i32, &'static str)>);

impl wiremock::Respond for Index {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let words = |text: &str| -> Vec<String> {
            text.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect()
        };
        let asked = request
            .url
            .query_pairs()
            .find(|(k, _)| k == "q")
            .map(|(_, v)| words(&v))
            .unwrap_or_default();
        let rows: String = self
            .0
            .iter()
            .filter(|(_, title, ..)| {
                let numbers = title
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|n| !n.is_empty())
                    .map(str::to_string);
                let title: Vec<String> = words(title).into_iter().chain(numbers).collect();
                asked.iter().all(|w| title.contains(w))
            })
            .map(|(hash, title, view_id, seeders, day)| {
                nyaa_row_posted(hash, *view_id, title, "1.4 GiB", *seeders, day)
            })
            .collect();
        Listing(nyaa_results_page(&rows)).respond(request)
    }
}

fn franchise_graph(name: &str) -> ryokan::services::identify::FranchiseGraph {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/franchises")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The entries of a franchise of `tests/fixtures/franchises`, as AniList
/// gives them.
fn franchise_details(graph: &ryokan::services::identify::FranchiseGraph) -> Vec<AnimeDetail> {
    let related = |from: i64| {
        graph
            .edges
            .iter()
            .filter(move |edge| edge.from == from)
            .filter_map(|edge| {
                let node = graph.nodes.iter().find(|n| n.id == edge.to)?;
                Some(ryokan::services::anilist::RelatedEntry {
                    id: node.id,
                    id_mal: node.mal_id,
                    title_romaji: node.title_romaji.clone(),
                    title_english: node.title_english.clone(),
                    title_native: node.title_native.clone(),
                    cover_url: String::new(),
                    format: node.format.clone(),
                    status: "FINISHED".into(),
                    status_display: "Finished".into(),
                    episodes: node.episodes,
                    relation_type: edge.relation.clone(),
                    season_year: node.season_year,
                    media_type: "ANIME".into(),
                })
            })
            .collect()
    };
    graph
        .nodes
        .iter()
        .map(|node| AnimeDetail {
            id_mal: node.mal_id,
            title_romaji: node.title_romaji.clone(),
            title_english: node.title_english.clone(),
            title_native: node.title_native.clone(),
            synonyms: node.synonyms.clone(),
            format: node.format.clone(),
            episodes: node.episodes,
            season_year: node.season_year,
            end_year: node.end_year,
            relations: related(node.id),
            ..detail_for(node.id, "")
        })
        .collect()
}

/// The automatic search for `episode` with `anilist_id` alone of its
/// franchise in the library and `titles` on Nyaa: the grabbed titles, each
/// with its episode list, and the queries sent. `related` caches the
/// entries' relations and TVDB seasons, as the metadata fetch after an add
/// does.
async fn search_one_cour(
    related: bool,
    franchise: &str,
    anilist_id: i64,
    offset: (i32, &str),
    episode: i32,
    titles: &[&'static str],
) -> (Vec<(String, String)>, Vec<String>) {
    let posted: Vec<_> = titles.iter().map(|title| (*title, "01 Apr 2024")).collect();
    search_one_entry(related, franchise, anilist_id, offset, episode, "", &posted).await
}

/// [`search_one_cour`] with the day each release was posted on, and an
/// alternate title of the entry's.
async fn search_one_entry(
    related: bool,
    franchise: &str,
    anilist_id: i64,
    offset: (i32, &str),
    episode: i32,
    alternate: &str,
    titles: &[(&'static str, &'static str)],
) -> (Vec<(String, String)>, Vec<String>) {
    let (server, state, series_id) =
        entry_in_library(related, franchise, anilist_id, offset, alternate, titles).await;
    let _client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, episode)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    assert!(result.is_ok(), "auto-search must succeed");
    let grabs: Vec<(String, String)> =
        sqlx::query_as("SELECT hash, episode_numbers FROM grabbed_torrents WHERE series_id = ?")
            .bind(series_id)
            .fetch_all(&state.db)
            .await
            .unwrap();
    let asked = received_queries(&server).await;
    unset_nyaa_base();
    let grabs = grabs
        .into_iter()
        .map(|(hash, episodes)| {
            let at = (0..titles.len())
                .find(|n| indexed_hash(*n) == hash)
                .unwrap();
            (titles[at].0.to_string(), episodes)
        })
        .collect();
    (grabs, asked)
}

/// The info hash of the `n`th release [`entry_in_library`] puts on Nyaa.
fn indexed_hash(n: usize) -> String {
    format!("{:040x}", n + 1)
}

/// What [`search_one_entry`] searches: `titles` on Nyaa and the entry in the
/// library, with its library id.
async fn entry_in_library(
    related: bool,
    franchise: &str,
    anilist_id: i64,
    offset: (i32, &str),
    alternate: &str,
    titles: &[(&'static str, &'static str)],
) -> (MockServer, AppState, i64) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Index(
            titles
                .iter()
                .enumerate()
                .map(|(n, (title, day))| {
                    let hash = &*indexed_hash(n).leak();
                    (hash, *title, 1_000_000 + n as u64, 50, *day)
                })
                .collect(),
        ))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let state = build_state().await;
    let graph = franchise_graph(franchise);
    let details = franchise_details(&graph);
    let placements: Vec<(i64, i64, i32, Option<i32>)> = graph
        .tvdb
        .iter()
        .filter(|_| related)
        .map(|row| (row.id, row.tvdb_id, row.season, row.episode_offset))
        .collect();
    ryokan::services::anibridge::seed_tvdb_placements_for_tests(&placements).await;
    let tag_season = ryokan::services::anibridge::tag_season(anilist_id, offset.0)
        .await
        .flatten();
    let entry = details.iter().find(|d| d.id == anilist_id).unwrap();
    let series_id =
        ryokan::test_support::seed_series(&state.db, anilist_id, &entry.title_english).await;
    sqlx::query(
        "UPDATE series SET status = 'FINISHED', cumulative_prior_episodes = ?, \
         cumulative_offset_source = ?, cumulative_offset_season = ?, \
         cumulative_offset_season_prior = ?, alternate_titles = ? WHERE id = ?",
    )
    .bind(offset.0)
    .bind(offset.1)
    .bind(tag_season.map(|tag| tag.season))
    .bind(tag_season.map(|tag| tag.prior))
    .bind(alternate)
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    ryokan::models::metadata_cache::upsert(&state.db, series_id, anilist_id, entry.id_mal, entry)
        .await
        .unwrap();
    for detail in &details {
        ryokan::models::metadata_cache::upsert_provider(
            &state.db,
            detail.id,
            detail.id_mal,
            detail,
        )
        .await
        .unwrap();
        if related {
            ryokan::models::local_metadata::replace_relations_for_provider(
                &state.db, detail.id, detail,
            )
            .await
            .unwrap();
        }
    }
    (server, state, series_id)
}

#[tokio::test]
async fn a_second_cours_episode_is_searched_for_and_taken_by_its_number_in_the_season() {
    // DanMachi IV Part 2 alone in the library. Groups number the season
    // through (`S4 - 16` is Part 2's episode 5), and `S4 - 05` is Part 1's.
    let _gate = ENV_LOCK.lock().await;
    let part_1 = "[SubsPlease] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S4 - 05 (1080p) [074A7C5D].mkv";
    let part_2 = "[SubsPlease] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S4 - 16 (1080p) [000072E6].mkv";
    for related in [true, false] {
        let (grabs, asked) = search_one_cour(
            related,
            "danmachi",
            155211,
            (11, "rule"),
            5,
            &[part_1, part_2],
        )
        .await;
        assert_eq!(
            grabs,
            [(part_2.to_string(), "[5]".to_string())],
            "{related}"
        );
        // Part 1's episode was on the list as well: Part 2's own number
        // under the season's tag finds it.
        assert!(
            asked
                .iter()
                .any(|q| q.to_lowercase().ends_with("darou ka s4 05")),
            "{asked:?}"
        );
    }
}

/// The second cour's weekly goes by the show's name and counts on under
/// the season's tag, `S01E16` for the cour's episode 3.
#[tokio::test]
async fn a_second_cours_weekly_under_the_first_seasons_tag_is_taken() {
    let _gate = ENV_LOCK.lock().await;
    let titles = [
        "Chitose Is in the Ramune Bottle S01E14 1080p CR WEB-DL AAC2.0 H.264-VARYG (Chitose-kun wa Ramune Bin no Naka, Multi-Subs)",
        "Chitose Is in the Ramune Bottle S01E16 1080p CR WEB-DL AAC2.0 H.264-VARYG (Chitose-kun wa Ramune Bin no Naka, Multi-Subs)",
        "[Group] Chitose-kun wa Ramune Bin no Naka - 03 (1080p).mkv",
    ];
    let (grabs, asked) = search_one_cour(true, "chitose", 198727, (13, "walk"), 3, &titles).await;
    assert_eq!(
        grabs,
        [(titles[1].to_string(), "[3]".to_string())],
        "{asked:#?}"
    );
}

/// AniList numbers the season in the title ("Bungou Stray Dogs Wan! 2"), and
/// groups write it out (`S2`).
#[tokio::test]
async fn a_season_the_title_only_numbers_is_searched_for_as_groups_write_it() {
    let _gate = ENV_LOCK.lock().await;
    let first_season = "[Erai-raws] Bungou Stray Dogs Wan! - 02 [1080p][Multiple Subtitle].mkv";
    let main_show = "[Group] Bungou Stray Dogs S2 - 12 (1080p).mkv";
    for (episode, title) in [
        (
            3,
            "[ASW] Bungou Stray Dogs Wan! S2 - 03 [1080p HEVC x265 10Bit][AAC]",
        ),
        (
            12,
            "[AnoZu] Bungo Stray Dogs Wan! S02E12 1080p CR WEB-DL Dual-Audio AAC 2.0 H.264",
        ),
    ] {
        for related in [true, false] {
            let on_nyaa = [first_season, main_show, title];
            let (grabs, asked) = search_one_cour(
                related,
                "bungou-stray-dogs",
                201667,
                (0, ""),
                episode,
                &on_nyaa,
            )
            .await;
            assert_eq!(
                grabs,
                [(title.to_string(), format!("[{episode}]"))],
                "{related}: {asked:#?}"
            );
            assert!(
                asked.contains(&format!("Bungou Stray Dogs Wan! S2 {episode:02}")),
                "{asked:#?}"
            );
        }
        // The season's name leads the search for no other entry.
        for (id, episode) in [(120150, 3), (21311, 12)] {
            let (grabs, asked) =
                search_one_cour(true, "bungou-stray-dogs", id, (0, ""), episode, &[title]).await;
            assert!(grabs.is_empty(), "{id}: {grabs:?}");
            assert!(!asked.iter().any(|q| q.contains("S2 ")), "{asked:#?}");
        }
    }
}

/// A first cour with an episode 0: AniList counts 13 episodes, the groups
/// number them 0 to 12, and `- 13` is the second cour's first.
#[tokio::test]
async fn a_cour_with_an_episode_0_ends_where_the_next_one_starts() {
    let _gate = ENV_LOCK.lock().await;
    let mushoku = [
        "[Anime Time] Mushoku Tensei - Jobless Reincarnation II - 04 [1080p][HEVC 10bit x265][AAC][Multi Sub] [Weekly] (Mushoku Tensei: Isekai Ittara Honki Dasu Season 2)",
        "[EMBER] Mushoku Tensei: Jobless Reincarnation S02E05 [1080p] [HEVC WEBRip] (Mushoku Tensei II: Isekai Ittara Honki Dasu)",
        "[SubsPlease] Mushoku Tensei S2 - 05 (1080p) [E691CDB3].mkv",
        "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv",
        "[Anime Time] Mushoku Tensei - Jobless Reincarnation II - 13 [1080p][HEVC 10bit x265][AAC][Multi Sub] [Weekly] (Mushoku Tensei: Isekai Ittara Honki Dasu Season 2)",
        "[SubsPlease] Mushoku Tensei S2 - 16 (1080p) [5D280A0C].mkv",
        "[SubsPlease] Mushoku Tensei S2 - 24 (1080p) [73010A7A].mkv",
    ];
    let fate = [
        "[HorribleSubs] Fate Stay Night - Unlimited Blade Works - 05 [1080p].mkv",
        "[HorribleSubs] Fate Stay Night - Unlimited Blade Works - 13 [1080p].mkv",
    ];
    let zestiria = ["[HorribleSubs] Tales of Zestiria the X - 13 [1080p].mkv"];
    // (franchise, the entry in the library, its offset, episode, on Nyaa,
    // the grab)
    type Case<'a> = (
        &'a str,
        i64,
        (i32, &'a str),
        i32,
        &'a [&'static str],
        Option<&'a str>,
    );
    let cases: &[Case] = &[
        ("mushoku-tensei", 146065, (23, "walk"), 13, &mushoku, None),
        ("fate-zero", 19603, (25, "walk"), 13, &fate, None),
        ("fate-zero", 19603, (25, "walk"), 5, &fate, Some(fate[0])),
        ("tales-of-zestiria", 21221, (0, ""), 13, &zestiria, None),
        // The second cour alone: the first cour's 4 and 5 are not its own.
        (
            "mushoku-tensei",
            166873,
            (12, "rule"),
            4,
            &mushoku,
            Some(mushoku[5]),
        ),
        ("mushoku-tensei", 166873, (12, "rule"), 5, &mushoku, None),
        (
            "mushoku-tensei",
            166873,
            (12, "rule"),
            12,
            &mushoku,
            Some(mushoku[6]),
        ),
        ("fate-zero", 20792, (12, "rule"), 1, &fate, Some(fate[1])),
        // Both second cours have 13 episodes of their own as well.
        ("fate-zero", 20792, (12, "rule"), 13, &fate, None),
        (
            "tales-of-zestiria",
            97645,
            (12, "rule"),
            1,
            &zestiria,
            Some(zestiria[0]),
        ),
        (
            "tales-of-zestiria",
            97645,
            (12, "rule"),
            13,
            &zestiria,
            None,
        ),
    ];
    let mut failures = Vec::new();
    for &(franchise, id, offset, episode, titles, expected) in cases {
        let (grabs, _) = search_one_cour(true, franchise, id, offset, episode, titles).await;
        let expected: Vec<(String, String)> = expected
            .map(|title| (title.to_string(), format!("[{episode}]")))
            .into_iter()
            .collect();
        if grabs != expected {
            failures.push(format!("{id} episode {episode}: {grabs:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// "Mushoku Tensei II" is no name for `Mushoku Tensei - 02`: that is the
/// first season's episode 2, whether or not the second's is listed too.
#[tokio::test]
async fn a_second_seasons_episode_2_is_not_the_first_seasons() {
    let _gate = ENV_LOCK.lock().await;
    let first = "[SubsPlease] Mushoku Tensei - 02 (1080p) [467969E0].mkv";
    let second = "[SubsPlease] Mushoku Tensei S2 - 02 (1080p) [7EA9E789].mkv";
    let listed = [(first, "17 Jan 2021"), (second, "16 Jul 2023")];
    for (listed, expected) in [(&listed[..1], None), (&listed[..], Some(second))] {
        let (grabs, _) =
            search_one_entry(true, "mushoku-tensei", 146065, (23, "walk"), 2, "", listed).await;
        let expected: Vec<_> = expected
            .map(|title| (title.to_string(), "[2]".to_string()))
            .into_iter()
            .collect();
        assert_eq!(grabs, expected);
    }
}

/// An OVA whose release was posted after a spin-off of the show began. The
/// spin-off's own name is nowhere in the title, which says `OVA`. Its short
/// name is the user's: a piece of the entry's title is not searched
/// (`collect_extended_aliases_for_single`).
#[tokio::test]
async fn an_ova_posted_after_a_spin_off_began_is_still_the_ovas() {
    let _gate = ENV_LOCK.lock().await;
    let bluray = "[DrK] Zettai Karen Children - OVA (BDRip 1920x1080 x264 FLAC)";
    let (grabs, _) = search_one_entry(
        true,
        "zettai-karen-children",
        7745,
        (0, "rule"),
        1,
        "Zettai Karen Children OVA",
        &[
            ("[Chihiro]_Zettai_Karen_Children_OVA_[XviD]", "20 Jul 2010"),
            (bluray, "12 Nov 2018"),
        ],
    )
    .await;
    assert_eq!(grabs, [(bluray.to_string(), "[1]".to_string())]);
}

/// Which entry a release is, by what only the franchise's names can say:
/// the number its name ends in, a part, a fraction, a season tag beside a
/// name one season alone has.
#[tokio::test]
async fn a_search_takes_its_own_entrys_release_and_no_relatives() {
    let _gate = ENV_LOCK.lock().await;
    let jjk = [
        "[Group] Jujutsu Kaisen 2 - 01 [1080p].mkv",
        "[Group] Jujutsu Kaisen - 01 [1080p].mkv",
    ];
    let maou = [
        "[Erai-raws] Hataraku Maou-sama!! Part 2 - 05 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][FRE][ITA][RUS]",
        "[Erai-raws] Hataraku Maou-sama!! - 05 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][FRE][RUS]",
    ];
    let detective = [
        "[LoliHouse] 侦探已经，死了。 第二季 / Tantei wa Mou, Shindeiru. S2 - 02 [WebRip 1080p HEVC-10bit AAC][简繁内封字幕]",
    ];
    let witch = [
        "[SubsPlease] Burn the Witch - #0.8 (1080p) [6CE13449].mkv",
        "[SubsPlease] Burn the Witch - 01 (1080p) [18781F30].mkv",
    ];
    // (franchise, the entry in the library, episode, on Nyaa, the grab)
    type Case<'a> = (&'a str, i64, i32, &'a [&'static str], Option<&'a str>);
    let cases: &[Case] = &[
        ("jujutsu-kaisen", 113415, 1, &jjk[..1], None),
        ("jujutsu-kaisen", 113415, 1, &jjk, Some(jjk[1])),
        ("hataraku-maou-sama", 130592, 5, &maou[..1], None),
        ("hataraku-maou-sama", 130592, 5, &maou, Some(maou[1])),
        ("tantei-wa-mou", 152677, 2, &detective, Some(detective[0])),
        ("tantei-wa-mou", 128712, 2, &detective, None),
        ("burn-the-witch", 169362, 1, &witch, Some(witch[0])),
        ("burn-the-witch", 116673, 1, &witch[..1], None),
        ("burn-the-witch", 116673, 1, &witch, Some(witch[1])),
    ];
    let mut failures = Vec::new();
    for &(franchise, id, episode, titles, expected) in cases {
        let (grabs, _) = search_one_cour(true, franchise, id, (0, ""), episode, titles).await;
        let grabbed: Vec<&str> = grabs.iter().map(|(title, _)| title.as_str()).collect();
        if grabbed != expected.into_iter().collect::<Vec<_>>() {
            failures.push(format!("{id} episode {episode}: {grabs:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The number before the dash is the name's own (`Digimon Adventure 02`)
/// or the first episode of a pack, and a search for one episode takes no
/// pack.
#[tokio::test]
async fn a_padded_number_before_the_dash_is_the_names_or_a_packs_first() {
    let _gate = ENV_LOCK.lock().await;
    let fix = "[Rodododgy] Digimon Adventure 02 - 28 (BD 720p) [Dual Audio] FIX";
    let digimon = "[Group] Digimon Adventure 02 - 25 [1080p]";
    let season = "[Group] Digimon Adventure 02 - 50 [1080p] [Batch]";
    let naruto = "[Shippuden.co.il] Naruto 051 - 100";
    let jjk = "[Group] Jujutsu Kaisen 013 - 024 [BD 1080p]";
    let jjk_3 = "[Group] Jujutsu Kaisen 03 - 04 [BD 1080p]";
    let oshi = "[Group] Oshi no Ko 03 - 04 [BD 1080p]";
    // (franchise, the entry in the library, episode, on Nyaa, grabbed)
    let cases: &[(&str, i64, i32, &'static str, bool)] = &[
        ("digimon-adventure", 1313, 25, digimon, true),
        ("digimon-adventure", 1313, 28, fix, true),
        ("digimon-adventure", 1313, 2, digimon, false),
        ("digimon-adventure", 1313, 10, digimon, false),
        ("digimon-adventure", 1313, 50, season, false),
        ("digimon-adventure", 552, 25, digimon, false),
        ("digimon-adventure", 552, 2, digimon, false),
        ("naruto", 20, 100, naruto, false),
        ("naruto", 20, 51, naruto, false),
        ("jujutsu-kaisen", 113415, 24, jjk, false),
        ("jujutsu-kaisen", 172463, 4, jjk_3, false),
        ("oshi-no-ko", 182587, 4, oshi, false),
    ];
    let mut failures = Vec::new();
    for &(franchise, id, episode, title, taken) in cases {
        let expected: Vec<(String, String)> = taken
            .then(|| (title.to_string(), format!("[{episode}]")))
            .into_iter()
            .collect();
        // Right after an add no relations are cached, so no relative
        // claims the title.
        for related in [true, false] {
            let (grabs, _) =
                search_one_cour(related, franchise, id, (0, ""), episode, &[title]).await;
            if grabs != expected {
                failures.push(format!(
                    "{id} episode {episode}, related {related}, {title}: {grabs:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// AniList has "Aoashi 2nd Season", and "Ao Ashi - Playmaker" among the
/// first season's names. Nyaa answers whole words only, and every group
/// writes two.
#[tokio::test]
async fn a_release_spelled_as_a_relatives_name_is_searched_for() {
    let _gate = ENV_LOCK.lock().await;
    let titles = [
        "[Group] Ao Ashi - 12 [1080p].mkv",
        "[SubsPlease] Ao Ashi S2 - 12 (480p) [166B9FF3].mkv",
    ];
    for (id, expected) in [(134732, titles[0]), (191788, titles[1])] {
        let (grabs, asked) = search_one_cour(true, "aoashi", id, (0, ""), 12, &titles).await;
        assert_eq!(
            grabs,
            [(expected.to_string(), "[12]".to_string())],
            "{id}: {asked:?}"
        );
    }
    let (grabs, _) = search_one_cour(true, "aoashi", 191788, (0, ""), 12, &titles[..1]).await;
    assert!(grabs.is_empty(), "{grabs:?}");
}

/// An entry of the Aoashi franchise in the library with `titles` on Nyaa,
/// and its details.
async fn aoashi_in_library(
    anilist_id: i64,
    titles: &[&'static str],
) -> (MockServer, AppState, AnimeDetail) {
    let posted: Vec<_> = titles.iter().map(|title| (*title, "21 Dec 2026")).collect();
    let (server, state, _) =
        entry_in_library(true, "aoashi", anilist_id, (0, ""), "", &posted).await;
    let detail = franchise_details(&franchise_graph("aoashi"))
        .into_iter()
        .find(|d| d.id == anilist_id)
        .unwrap();
    (server, state, detail)
}

/// The queries sent in the spelling of the first season's synonym.
async fn respelled_queries(server: &MockServer) -> Vec<String> {
    let mut asked = received_queries(server).await;
    asked.retain(|q| q.to_lowercase().contains("ao ashi"));
    asked.sort();
    asked
}

fn sorted_titles(rows: &[ryokan::services::nyaa::SearchResult]) -> Vec<&str> {
    let mut titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
    titles.sort_unstable();
    titles
}

/// The releases of Aoashi's second season that write its name as AniList
/// does carry the season as `S02E12`, which matches only loosely.
const AOASHI_2_LOOSE: [&str; 3] = [
    "Aoashi S02E12 Premonition of Complete 1080p CR WEB-DL AAC2.0 H.264-VARYG (Aoashi 2nd Season, Multi-Subs)",
    "[AnoZu] Aoashi S02E12 1080p CR WEB-DL AAC 2.0 H.264 | Ao Ashi Season 2",
    "Aoashi S02E12 Premonition of Complete 1080p NF WEB-DL AAC2.0 H.264-VARYG (Aoashi 2nd Season, Multi-Subs)",
];
const AOASHI_2_APART: [&str; 4] = [
    "[ASW] Ao Ashi S2 - 12 [1080p HEVC x265 10Bit][AAC]",
    "[Erai-raws] Ao Ashi Season 2 - 12 [1080p CR WEB-DL AVC AAC][MultiSub][B95A6696]",
    "[SubsPlease] Ao Ashi S2 - 11 (1080p) [30B4C969].mkv",
    "[SubsPlease] Ao Ashi S2 - 12 (1080p) [D3FD6543].mkv",
];

/// A person's list held only the loose matches, which kept it from asking
/// for the spelling the other groups use.
#[tokio::test]
async fn a_persons_list_asks_for_a_relatives_spelling_beside_loose_matches() {
    let _gate = ENV_LOCK.lock().await;
    let on_nyaa = [&AOASHI_2_LOOSE[..], &AOASHI_2_APART[..]].concat();
    let (server, state, detail) = aoashi_in_library(191788, &on_nyaa).await;
    let cfg = default_config();
    let listed = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Episode(12),
        &[],
        &state.indexers,
    )
    .await;
    let mut expected = on_nyaa.clone();
    expected.retain(|title| !title.contains("S2 - 11"));
    expected.sort_unstable();
    assert_eq!(sorted_titles(&listed), expected);
    let respelled = [
        "ao ashi  02 12",
        "ao ashi 2nd Season 12",
        "ao ashi II 12",
        "ao ashi S02 12",
        "ao ashi S2 12",
        "ao ashi Season 2 12",
    ];
    assert_eq!(respelled_queries(&server).await, respelled);

    // The Wanted page's list of several episodes.
    let hits =
        find_all_for_episodes(&state.db, &detail, &cfg, &[11, 12], &[], &state.indexers).await;
    for title in AOASHI_2_APART {
        assert!(hits.iter().any(|h| h.result.title == title), "{hits:#?}");
    }

    // The first season's list takes none of them.
    let (_server, state, detail) = aoashi_in_library(134732, &on_nyaa).await;
    let listed = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Episode(12),
        &[],
        &state.indexers,
    )
    .await;
    assert_eq!(sorted_titles(&listed), Vec::<&str>::new());
    unset_nyaa_base();
}

/// A few groups do write the first season's name as AniList does. Their
/// releases name the series exactly, and hid every other group's.
#[tokio::test]
async fn a_persons_list_asks_for_a_relatives_spelling_beside_exact_matches() {
    let _gate = ENV_LOCK.lock().await;
    let mut on_nyaa = vec![
        "[LostYears] Aoashi - S01E05 (WEB 1080p x264 AAC E-AC-3) [Dual-Audio] (Ao Ashi)",
        "[mal lu zen] Aoashi - 05 [720p] 10-bit [HEVC]",
        "[Yameii] Ao Ashi - 05 | Aoashi [English Dub] [WEB-DL 1080p] [75A0AE63]",
        "[ASW] Ao Ashi - 05 [1080p HEVC x265 10Bit][AAC]",
        "[Erai-raws] Ao Ashi - 05 [1080p][Multiple Subtitle][94CCACD6].mkv",
        "[SubsPlease] Ao Ashi - 05 (1080p) [5FD23670].mkv",
    ];
    let (server, state, detail) = aoashi_in_library(134732, &on_nyaa).await;
    let cfg = default_config();
    let rows = find_all_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Episode(5),
        &[],
        &state.indexers,
    )
    .await;
    on_nyaa.sort_unstable();
    assert_eq!(sorted_titles(&rows), on_nyaa);
    assert_eq!(respelled_queries(&server).await, ["ao ashi 05"]);

    let hits = find_all_for_episodes(&state.db, &detail, &cfg, &[5, 6], &[], &state.indexers).await;
    let rows: Vec<_> = hits.into_iter().map(|hit| hit.result).collect();
    assert_eq!(sorted_titles(&rows), on_nyaa);
    unset_nyaa_base();
}

/// Search batch and the batch list ask for a pack in a relative's spelling,
/// beside one in the series' own too: that one can be a part of the season.
#[tokio::test]
async fn a_batch_search_asks_for_a_relatives_spelling() {
    use ryokan::services::auto_search::{
        BatchList, IdentityVerdict, collect_scored_batches_for_target,
    };
    let _gate = ENV_LOCK.lock().await;
    let first = "[SubsPlease] Ao Ashi (01-24) (1080p) [Batch]";
    let unnumbered = "[Shiniori-Raws] Ao Ashi (BD 1920x1080 x265 10bit FLAC)";
    let second = "[Group] Ao Ashi S2 (01-24) (1080p) [Batch]";
    let weekly = "[SubsPlease] Ao Ashi S2 - 12 (1080p) [D3FD6543].mkv";
    let loose = AOASHI_2_LOOSE[1];
    let own_part = "[mal lu zen] Aoashi (12-17) [720p] 10-bit [HEVC]";
    let own_first = "[Group] Aoashi (01-24) (1080p) [Batch]";
    let own_second = "[Group] Aoashi 2nd Season (01-24) (1080p) [Batch]";
    let all = [first, unnumbered, second, weekly, loose];
    let with = |own: &'static str| [&all[..], &[own]].concat();
    // (entry, on Nyaa, the button's pack, the list without what it labels
    // as another entry's, queries in the other spelling)
    type Case = (
        i64,
        Vec<&'static str>,
        Option<&'static str>,
        Vec<&'static str>,
        usize,
    );
    let cases: Vec<Case> = vec![
        (
            134732,
            all.to_vec(),
            Some(first),
            vec![unnumbered, first],
            4,
        ),
        (191788, all.to_vec(), Some(second), vec![second], 12),
        // The other season's pack is no better for being found.
        (134732, vec![second, weekly], None, vec![], 4),
        (191788, vec![first, unnumbered], None, vec![], 12),
        (
            134732,
            with(own_part),
            Some(first),
            vec![own_part, unnumbered, first],
            4,
        ),
        (
            134732,
            with(own_first),
            Some(own_first),
            vec![own_first, unnumbered, first],
            4,
        ),
        (
            191788,
            with(own_second),
            Some(own_second),
            vec![own_second, second],
            12,
        ),
    ];
    let cfg = default_config();
    let mut failures = Vec::new();
    for (id, on_nyaa, grabbed, listed, asked) in cases {
        let (server, state, detail) = aoashi_in_library(id, &on_nyaa).await;
        let best = find_best_batch_for_target(
            &state.db,
            &detail,
            &cfg,
            &SearchTarget::Single,
            &[],
            &state.indexers,
        )
        .await
        .0
        .map(|b| b.title);
        let queries = respelled_queries(&server).await;
        if best.as_deref() != grabbed || queries.len() != asked {
            failures.push(format!("{id} button, {on_nyaa:?}: {best:?} {queries:#?}"));
        }

        let (server, state, detail) = aoashi_in_library(id, &on_nyaa).await;
        let mut rows = collect_scored_batches_for_target(
            &state.db,
            &detail,
            &cfg,
            &SearchTarget::Single,
            &[],
            &state.indexers,
            BatchList::Interactive,
        )
        .await;
        rows.retain(|row| {
            let provenance = row.match_provenance.as_ref().unwrap();
            let identity = provenance.identity.as_ref();
            identity.is_none_or(|i| i.verdict != IdentityVerdict::Rival)
        });
        let mut listed = listed;
        listed.sort_unstable();
        let queries = respelled_queries(&server).await;
        if sorted_titles(&rows) != listed || queries.len() != asked {
            failures.push(format!("{id} list, {on_nyaa:?}: {rows:#?} {queries:#?}"));
        }
    }
    unset_nyaa_base();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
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
impl ryokan::test_support::FakeClient for UnreachableClient {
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
    // The client answered the check before the first series, then could not be
    // reached: the later series are not searched.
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
    // `/series/1?by=anilist` is Research Show's page while it is outside the
    // library, and the decoy holds internal id 1. The page's searches post the
    // AniList id with `by=anilist`; read as an internal id they would search
    // the decoy.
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
    // The toolbar search on the page of a series outside the library adds the
    // series and records the grab, so the download is imported.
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
    // A page left open on a removed series: its library id is another library
    // series' AniList id (One Piece is 21), and the series search must not look
    // it up as one.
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
        (1, "[Grp] Test Show [BD][h264-720p AC3]"),
        (2, "[Group] Test Show (01-12) [BD 1080p]"),
        (3, "[Group] Test Show - 05 (1080p) [WEB].mkv"),
        (4, "[Group] Test Show The Movie [BD 1080p]"),
        (5, "[Grp] Test Show Another Story [BD][h264-720p AC3]"),
        // A remake's year: the series aired in 2024.
        (6, "[Grp] Test Show (2009) [BD][h264-720p AC3]"),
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
            "[Grp] Test Show [BD][h264-720p AC3]".to_string(),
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
    // A pack found for an early target doesn't end the series search: it skips
    // the targets it covers and the rest still run.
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
    // Episodes 1, 2 and 5 are on disk below the cutoff, so they are upgrade
    // targets, searched after the missing episode 6. An upgrade target takes a
    // pack.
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
            // Searched after the pack.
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
        "[Group] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 06 (1080p) [ABCD1234].mkv",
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

#[tokio::test]
async fn auto_search_episode_handler_leaves_a_later_shows_release() {
    let _gate = ENV_LOCK.lock().await;

    // The 1997 series' episode 157 is missing, and what Nyaa has under the
    // name is the 2023 series, which no cached relation leads to.
    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "5656565656565656565656565656565656565656",
        99211,
        "[Some-Stuffs] Pocket Monsters (2023) 157 (1080p) v2 [CE2064AE]",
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

    let anilist_id: i64 = 527;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, anilist_id, "Pocket Monsters").await;
    let mut original = detail_for(anilist_id, "Pocket Monsters");
    original.title_english = "Pokémon".into();
    original.episodes = Some(276);
    original.season_year = Some(1997);
    original.end_year = Some(2002);
    ryokan::models::metadata_cache::upsert(&state.db, series_id, anilist_id, None, &original)
        .await
        .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 157_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    assert!(report.grabbed.is_empty(), "report={report:?}");
    assert!(client.add_calls().is_empty());
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.contains("looks like Pocket Monsters (2023)")),
        "report={report:?}"
    );

    unset_nyaa_base();
}

/// One SPY x FAMILY entry, as each provider has it.
struct SpyEntry {
    anilist: i64,
    mal: i64,
    kitsu: &'static str,
    title: &'static str,
    english: &'static str,
    mal_title: &'static str,
    episodes: i32,
    start: &'static str,
    end: &'static str,
    /// MAL's relations: the relation and the related entry's MAL id.
    related: &'static [(&'static str, i64)],
}

const SPY_FIRST: SpyEntry = SpyEntry {
    anilist: 140960,
    mal: 50265,
    kitsu: "45398",
    title: "SPY×FAMILY",
    english: "SPY x FAMILY",
    mal_title: "Spy x Family",
    episodes: 12,
    start: "2022-04-09",
    end: "2022-06-25",
    related: &[("Sequel", 50602)],
};
const SPY_COUR2: SpyEntry = SpyEntry {
    anilist: 142838,
    mal: 50602,
    kitsu: "45613",
    title: "SPY×FAMILY Part 2",
    english: "SPY x FAMILY Cour 2",
    mal_title: "Spy x Family Part 2",
    episodes: 13,
    start: "2022-10-01",
    end: "2022-12-24",
    related: &[("Prequel", 50265), ("Sequel", 53887)],
};
const SPY_SECOND: SpyEntry = SpyEntry {
    anilist: 158927,
    mal: 53887,
    kitsu: "46873",
    title: "SPY×FAMILY Season 2",
    english: "SPY x FAMILY Season 2",
    mal_title: "Spy x Family Season 2",
    episodes: 12,
    start: "2023-10-07",
    end: "2023-12-23",
    related: &[("Prequel", 50602)],
};
const SPY_FAMILY: [&SpyEntry; 3] = [&SPY_FIRST, &SPY_COUR2, &SPY_SECOND];

const SPY_FIRST_SEASON_02: (&str, u64) = (
    "[SubsPlease] Spy x Family - 02 (1080p) [6C0C407E].mkv",
    1515703,
);
const SPY_SECOND_SEASON_02: (&str, u64) = (
    "[Erai-raws] Spy x Family Season 2 - 02 [1080p][Multiple Subtitle]",
    1729078,
);

impl SpyEntry {
    fn year(&self) -> i32 {
        self.start[..4].parse().unwrap()
    }

    fn anilist_detail(&self) -> AnimeDetail {
        let mut d = detail_for(self.anilist, self.title);
        d.id_mal = Some(self.mal);
        d.title_english = self.english.into();
        d.episodes = Some(self.episodes);
        d.season_year = Some(self.year());
        d.end_year = Some(self.year());
        d
    }

    fn mal_answer(&self) -> serde_json::Value {
        let relations: Vec<serde_json::Value> = self
            .related
            .iter()
            .map(|(relation, mal)| {
                serde_json::json!({
                    "relation": relation,
                    "entry": [{ "mal_id": mal, "type": "anime", "name": "", "url": "" }]
                })
            })
            .collect();
        serde_json::json!({ "data": {
            "mal_id": self.mal,
            "title": self.mal_title,
            "title_english": self.mal_title,
            "title_japanese": null,
            "type": "TV",
            "status": "Finished Airing",
            "episodes": self.episodes,
            "year": self.year(),
            "aired": {
                "from": format!("{}T00:00:00+00:00", self.start),
                "to": format!("{}T00:00:00+00:00", self.end)
            },
            "relations": relations
        }})
    }

    /// MAL's answer for the entry, `times` times.
    async fn mount_mal(&self, providers: &MockServer, times: impl Into<Option<u64>>) {
        let mock = Mock::given(method("GET"))
            .and(path(format!("/anime/{}/full", self.mal)))
            .respond_with(ResponseTemplate::new(200).set_body_json(self.mal_answer()));
        match times.into() {
            Some(n) => mock.up_to_n_times(n).mount(providers).await,
            None => mock.mount(providers).await,
        }
    }

    /// Kitsu's record, found by the entry's MAL id. It names no relations.
    async fn mount_kitsu(&self, providers: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/mappings"))
            .and(query_param("filter[externalId]", self.mal.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "id": "1", "type": "mappings" }],
                "included": [{
                    "id": self.kitsu,
                    "type": "anime",
                    "attributes": {
                        "canonicalTitle": self.title,
                        "titles": {
                            "en": self.english,
                            "en_jp": self.title,
                            "ja_jp": self.title
                        },
                        "subtype": "TV",
                        "status": "finished",
                        "episodeCount": self.episodes,
                        "startDate": self.start,
                        "endDate": self.end
                    }
                }]
            })))
            .expect(1..)
            .mount(providers)
            .await;
    }
}

/// 503 for whatever no other mock answers.
async fn mount_outage(providers: &MockServer) {
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(503))
        .mount(providers)
        .await;
}

/// Nyaa listing `releases` (name, id) for every search, the first with
/// the most seeders.
async fn spy_nyaa_listing(releases: &[(&str, u64)]) -> MockServer {
    let nyaa = MockServer::start().await;
    let rows: String = releases
        .iter()
        .enumerate()
        .map(|(i, (name, id))| {
            nyaa_row(
                &format!("{id:040}"),
                *id,
                name,
                "1.4 GiB",
                40 - 31 * i as i32,
            )
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(&nyaa)
        .await;
    set_nyaa_base(&nyaa.uri());
    nyaa
}

/// SPY x FAMILY Season 2 in the library as a healthy AniList refresh left
/// it, with its two earlier entries cached.
async fn seed_spy_second_season(state: &AppState) {
    let [first, cour2, second] = SPY_FAMILY.map(SpyEntry::anilist_detail);
    let series_id = seed_series_with_cache(state, second.id, &second.title_romaji).await;
    sqlx::query(
        "UPDATE series SET mal_id = 53887, episodes = 12, cumulative_prior_episodes = 25, \
         cumulative_offset_source = 'walk', cumulative_offset_known = 1 WHERE id = ?",
    )
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    ryokan::models::metadata_cache::upsert(&state.db, series_id, second.id, second.id_mal, &second)
        .await
        .unwrap();
    seed_relatives_in_caches(&state.db, &first, &[(&cour2, "SEQUEL")]).await;
    seed_relatives_in_caches(&state.db, &second, &[(&cour2, "PREQUEL")]).await;
}

/// What the automatic search grabs for episode 2 of the series `id`.
async fn grabbed_for_episode_two(state: &AppState, id: i64) -> Vec<String> {
    let result = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((id, 2_i32)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    let axum::response::Json(report) = result.expect("auto-search must succeed");
    report
        .grabbed
        .into_iter()
        .map(|hit| hit.release_title)
        .collect()
}

/// The scheduled metadata refresh.
async fn refresh_metadata(state: &AppState) {
    ryokan::services::metadata_sync::refresh_all_series_metadata(&state.db)
        .await
        .expect("no other sweep holds the lock");
}

/// The automatic search for SPY x FAMILY Season 2 episode 2 when Nyaa
/// lists only the first season's `- 02`, before and after "Rebuild
/// metadata cache" is pressed with AniList and MAL down and Kitsu up.
/// Kitsu's record names no other season. Written over the series' own, it
/// left the search nothing to turn the first season's release away with.
#[tokio::test]
async fn a_rebuild_only_kitsu_answers_leaves_another_season_s_release_refused() {
    let _gate = ENV_LOCK.lock().await;
    ryokan::services::anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let _nyaa = spy_nyaa_listing(&[SPY_FIRST_SEASON_02]).await;
    let providers = MockServer::start().await;
    SPY_SECOND.mount_kitsu(&providers).await;
    mount_outage(&providers).await;
    set_provider_bases(&providers.uri());

    let state = build_state().await;
    seed_spy_second_season(&state).await;
    let client = install_recording_default_torrent_client(&state).await;

    let before = grabbed_for_episode_two(&state, SPY_SECOND.anilist).await;
    let counts = ryokan::services::metadata_sync::rebuild_cached_metadata_for_all(&state.db)
        .await
        .expect("no other sweep holds the lock");
    let after = grabbed_for_episode_two(&state, SPY_SECOND.anilist).await;
    unset_nyaa_base();
    unset_provider_bases();

    assert!(before.is_empty(), "{before:?}");
    assert!(after.is_empty(), "{after:?}");
    assert!(client.add_calls().is_empty());
    assert_eq!(counts, (0, 1, 0));
    ryokan::services::anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

/// What is grabbed for the second season after a metadata sweep in which
/// AniList is down and MAL starts refusing partway: it answers for the
/// second season, and Kitsu for the cour before it. Kitsu's record of that
/// cour, cached, deleted the link through which the second season's search
/// finds the first season, and the first season's better-seeded `- 02`
/// was grabbed.
async fn grabbed_after_kitsu_answers_for_the_prequel(rebuild: bool) -> Vec<String> {
    let _gate = ENV_LOCK.lock().await;
    ryokan::services::anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let _nyaa = spy_nyaa_listing(&[SPY_FIRST_SEASON_02, SPY_SECOND_SEASON_02]).await;
    let providers = MockServer::start().await;
    SPY_SECOND.mount_mal(&providers, None).await;
    // Once, for the second season's relation card.
    SPY_COUR2.mount_mal(&providers, 1).await;
    Mock::given(method("GET"))
        .and(path(format!("/anime/{}/full", SPY_COUR2.mal)))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
        .mount(&providers)
        .await;
    SPY_COUR2.mount_kitsu(&providers).await;
    mount_outage(&providers).await;
    set_provider_bases(&providers.uri());

    let state = build_state().await;
    seed_spy_second_season(&state).await;
    let _client = install_recording_default_torrent_client(&state).await;
    if rebuild {
        let counts = ryokan::services::metadata_sync::rebuild_cached_metadata_for_all(&state.db)
            .await
            .expect("no other sweep holds the lock");
        assert_eq!(counts, (1, 0, 0));
    } else {
        refresh_metadata(&state).await;
    }
    let grabbed = grabbed_for_episode_two(&state, SPY_SECOND.anilist).await;
    unset_nyaa_base();
    unset_provider_bases();
    ryokan::services::anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
    grabbed
}

#[tokio::test]
async fn a_rebuild_keeps_the_links_of_a_prequel_only_kitsu_answers_for() {
    assert_eq!(
        grabbed_after_kitsu_answers_for_the_prequel(true).await,
        [SPY_SECOND_SEASON_02.0]
    );
}

#[tokio::test]
async fn a_refresh_keeps_the_links_of_a_prequel_only_kitsu_answers_for() {
    assert_eq!(
        grabbed_after_kitsu_answers_for_the_prequel(false).await,
        [SPY_SECOND_SEASON_02.0]
    );
}

/// SPY x FAMILY added while AniList was down, so its entries are held
/// under their MAL ids. MAL answered one refresh and fails the next, which
/// Kitsu answers. Taking Kitsu's record as each series' own deleted every
/// link between them, and the second season's search grabbed the first
/// season's `- 02`.
#[tokio::test]
async fn mal_sourced_series_only_kitsu_answers_for_keep_their_links() {
    let _gate = ENV_LOCK.lock().await;
    ryokan::services::anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let _nyaa = spy_nyaa_listing(&[SPY_FIRST_SEASON_02, SPY_SECOND_SEASON_02]).await;
    let healthy = MockServer::start().await;
    for entry in SPY_FAMILY {
        entry.mount_mal(&healthy, None).await;
    }
    mount_outage(&healthy).await;
    set_provider_bases(&healthy.uri());

    let state = build_state().await;
    let mut second = 0;
    for entry in SPY_FAMILY {
        second = ryokan::test_support::seed_series(&state.db, -entry.mal, entry.mal_title).await;
        sqlx::query("UPDATE series SET mal_id = ?, status = 'FINISHED' WHERE id = ?")
            .bind(entry.mal)
            .bind(second)
            .execute(&state.db)
            .await
            .unwrap();
    }
    let _client = install_recording_default_torrent_client(&state).await;
    refresh_metadata(&state).await;

    ryokan::services::jikan::reset_state_for_tests().await;
    let outage = MockServer::start().await;
    for entry in SPY_FAMILY {
        entry.mount_kitsu(&outage).await;
    }
    mount_outage(&outage).await;
    set_provider_bases(&outage.uri());
    refresh_metadata(&state).await;

    let grabbed = grabbed_for_episode_two(&state, second).await;
    unset_nyaa_base();
    unset_provider_bases();
    assert_eq!(grabbed, [SPY_SECOND_SEASON_02.0]);
    ryokan::services::anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

/// An entry of a franchise as AniList describes it.
fn entry(
    id: i64,
    romaji: &str,
    english: &str,
    format: &str,
    episodes: i32,
    years: (i32, i32),
) -> AnimeDetail {
    let mut detail = detail_for(id, romaji);
    detail.title_english = english.into();
    detail.format = format.into();
    detail.episodes = Some(episodes);
    detail.season_year = Some(years.0);
    detail.end_year = Some(years.1);
    detail
}

/// The first of `entries` in the library, with the franchise cached as the
/// add's hydration leaves it. `links`: an entry's place, how the other one
/// relates to it, the other's place.
async fn seed_franchise(
    state: &AppState,
    mut entries: Vec<AnimeDetail>,
    links: &[(usize, &str, usize)],
) {
    for &(from, relation, to) in links {
        let to = entries[to].clone();
        entries[from]
            .relations
            .push(ryokan::services::anilist::RelatedEntry {
                id: to.id,
                id_mal: None,
                title_romaji: to.title_romaji,
                title_english: to.title_english,
                title_native: to.title_native,
                cover_url: String::new(),
                format: to.format,
                status: to.status,
                status_display: String::new(),
                episodes: to.episodes,
                relation_type: relation.into(),
                season_year: to.season_year,
                media_type: "ANIME".into(),
            });
    }
    let own = &entries[0];
    let series_id = seed_series_with_cache(state, own.id, &own.title_romaji).await;
    ryokan::models::metadata_cache::upsert(&state.db, series_id, own.id, None, own)
        .await
        .unwrap();
    for detail in &entries {
        ryokan::models::local_metadata::replace_relations_for_provider(
            &state.db, detail.id, detail,
        )
        .await
        .unwrap();
        ryokan::models::metadata_cache::upsert_provider(&state.db, detail.id, None, detail)
            .await
            .unwrap();
    }
}

/// The 1997 Berserk in the library: AniList leads to the 2016 series only
/// through the films that retell the 1997 one, and to the 2017 season
/// through that.
async fn seed_berserk_1997(state: &AppState) {
    let film = "Berserk: Ougon Jidai-hen III - Kourin";
    let entries = vec![
        entry(
            33,
            "Kenpuu Denki Berserk",
            "Berserk",
            "TV",
            25,
            (1997, 1998),
        ),
        entry(12115, film, "", "MOVIE", 1, (2013, 2013)),
        entry(21560, "Berserk", "Berserk (2016)", "TV", 12, (2016, 2016)),
        entry(97643, "Berserk 2", "Berserk 2", "TV", 12, (2017, 2017)),
    ];
    let links = [(0, "ALTERNATIVE", 1), (1, "SEQUEL", 2), (2, "SEQUEL", 3)];
    seed_franchise(state, entries, &links).await;
}

/// A Nyaa answering every search with `releases`, each a title and the day
/// it was posted.
async fn nyaa_with(releases: &[(&str, &str)]) -> MockServer {
    let rows: String = releases
        .iter()
        .enumerate()
        .map(|(n, (title, posted))| {
            let row = nyaa_row(
                &format!("{:040x}", n + 1),
                1 + n as u64,
                title,
                "1.4 GiB",
                50,
            );
            assert!(row.contains("01 Apr 2024"));
            row.replace("01 Apr 2024", posted)
        })
        .collect();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn searches_leave_a_remake_only_the_originals_films_lead_to() {
    let _gate = ENV_LOCK.lock().await;
    let state = build_state().await;
    seed_berserk_1997(&state).await;
    let client = install_recording_default_torrent_client(&state).await;

    // The 2016 series' episode 5, and the 2017 season's fifth episode as
    // two groups number it.
    for (episode, releases) in [
        (
            5,
            &[
                ("[HorribleSubs] Berserk - 05 [1080p].mkv", "29 Jul 2016"),
                ("Berserk - 05 (1280x720 HEVC2 AAC).mkv", "30 Jul 2016"),
                (
                    "[DeadFish] Berserk (2016) - 05 [720p][AAC].mp4",
                    "08 Sep 2016",
                ),
                (
                    "[BakedFish] Berserk (2017) - 05 [720p][AAC].mp4",
                    "28 Apr 2017",
                ),
                (
                    "[Erai-raws] Berserk - 05 [1080p][Multiple Subtitle][10B2A837].mkv",
                    "29 Apr 2017",
                ),
            ][..],
        ),
        (
            17,
            &[("[HorribleSubs] Berserk - 17 [720p].mkv", "28 Apr 2017")][..],
        ),
    ] {
        let server = nyaa_with(releases).await;
        set_nyaa_base(&server.uri());
        let result = auto_search_episode(
            axum::extract::State(state.clone()),
            axum::extract::Path((33, episode)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await;
        let axum::response::Json(report) = result.expect("auto-search must succeed");
        assert!(report.grabbed.is_empty(), "report={report:?}");
        assert!(client.add_calls().is_empty());
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.contains("could be a later show of the same name")
                    && s.contains("(or Berserk (2016))")),
            "report={report:?}"
        );
    }
    unset_nyaa_base();
}

/// What the Search batch button on series `id` grabs.
async fn batch_grabs(state: &AppState, id: i64) -> Vec<String> {
    let result = ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    match result {
        Ok(axum::response::Json(report)) => report
            .grabbed
            .into_iter()
            .map(|g| g.release_title)
            .collect(),
        Err((status, message)) => {
            assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{message}");
            Vec::new()
        }
    }
}

#[tokio::test]
async fn a_batch_search_takes_the_originals_pack_and_not_the_remakes() {
    let _gate = ENV_LOCK.lock().await;
    let state = build_state().await;
    seed_berserk_1997(&state).await;
    let client = install_recording_default_torrent_client(&state).await;
    let own =
        "[Erai-raws] Kenpuu Denki Berserk - 01 ~ 25 [1080p NF WEBRip HEVC AAC][MultiSub] [BATCH]";
    let releases = [
        (
            "[AnimeRG] Berserk (2016) Season 01 (EP 01-12) [1080p] [Dual-Audio] [Multi-Sub] [HEVC] [x265] [Batch] [pseudo]",
            "27 Apr 2018",
        ),
        (
            "[NewbSubs] Berserk 2016 01-12 (1080p Blu-ray Dual Audio x265 AAC) [NoobSubs]",
            "02 Jun 2018",
        ),
        ("Berserk 01-12 (1280x720 HEVC2 AAC) (Batch)", "17 Sep 2016"),
        (own, "04 Apr 2025"),
    ];
    // The remake's packs alone, then the original's among them.
    for (listed, expected) in [(&releases[..3], &[][..]), (&releases[..], &[own][..])] {
        let server = nyaa_with(listed).await;
        set_nyaa_base(&server.uri());
        let grabbed = batch_grabs(&state, 33).await;
        assert_eq!(grabbed, expected);
        assert_eq!(client.add_calls().len(), expected.len());
    }
    assert_found_by_a_persons_search(&state).await;
    unset_nyaa_base();
}

/// The 1993 JoJo OVA in the library, and the pack of the two Stardust
/// Crusaders cours, whose numbers the OVA's six overlap.
#[tokio::test]
async fn a_batch_search_takes_no_pack_that_holds_none_of_the_series() {
    let _gate = ENV_LOCK.lock().await;
    let state = build_state().await;
    let name = "JoJo no Kimyou na Bouken";
    let english = "JoJo's Bizarre Adventure";
    let arc = "Stardust Crusaders";
    let entries = vec![
        entry(666, name, english, "OVA", 6, (1993, 1994)),
        entry(
            20474,
            &format!("{name}: {arc}"),
            &format!("{english}: {arc}"),
            "TV",
            24,
            (2014, 2014),
        ),
        entry(
            20799,
            &format!("{name}: {arc} - Egypt-hen"),
            &format!("{english}: {arc} - Battle in Egypt"),
            "TV",
            24,
            (2015, 2015),
        ),
    ];
    let links = [
        (0, "ALTERNATIVE", 1),
        (0, "ALTERNATIVE", 2),
        (1, "SEQUEL", 2),
    ];
    seed_franchise(&state, entries, &links).await;
    let client = install_recording_default_torrent_client(&state).await;
    let pack = "[HorribleSubs] JoJo's Bizarre Adventure - Stardust Crusaders (1-48) [720p] (Unofficial Batch)";
    let own = "[Group] JoJo's Bizarre Adventure (1993) 1-6 [720p] (Batch)";
    for (listed, expected) in [
        (&[(pack, "20 Jun 2015")][..], &[][..]),
        (
            &[(pack, "20 Jun 2015"), (own, "21 Jun 2015")][..],
            &[own][..],
        ),
    ] {
        let server = nyaa_with(listed).await;
        set_nyaa_base(&server.uri());
        let grabbed = batch_grabs(&state, 666).await;
        assert_eq!(grabbed, expected);
        assert_eq!(client.add_calls().len(), expected.len());
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn auto_search_episode_handler_tells_a_series_from_the_one_that_ended_as_it_began() {
    let _gate = ENV_LOCK.lock().await;

    // The 1979 series ended in 2005 with 1,787 episodes, and the one that
    // began that year is past 900: both can miss an episode 946.
    let title = "[Ommex] Doraemon (2005) Episode 946 [ENG SUB][1080p x265 AAC]";
    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "5757575757575757575757575757575757575757",
        99212,
        title,
        "343.8 MiB",
        200,
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(html))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let mut original = detail_for(2471, "Doraemon (1979)");
    original.title_english = "Doraemon".into();
    original.format = "TV_SHORT".into();
    original.episodes = Some(1787);
    original.season_year = Some(1979);
    original.end_year = Some(2005);
    let mut current = detail_for(8687, "Doraemon (2005)");
    current.status = "RELEASING".into();
    current.episodes = None;
    current.season_year = Some(2005);
    current.end_year = None;

    for (wanted, other, relation, grabs) in [
        (&original, &current, "SEQUEL", false),
        (&current, &original, "PREQUEL", true),
    ] {
        let state = build_state().await;
        let series_id = seed_series_with_cache(&state, wanted.id, &wanted.title_romaji).await;
        ryokan::models::metadata_cache::upsert(&state.db, series_id, wanted.id, None, wanted)
            .await
            .unwrap();
        seed_relatives_in_caches(&state.db, wanted, &[(other, relation)]).await;
        let client = install_recording_default_torrent_client(&state).await;

        let result = auto_search_episode(
            axum::extract::State(state.clone()),
            axum::extract::Path((wanted.id, 946_i32)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await;
        let axum::response::Json(report) = result.expect("auto-search must succeed");
        assert_eq!(report.grabbed.len(), usize::from(grabs), "{report:?}");
        assert_eq!(client.add_calls().len(), usize::from(grabs));
        let named = report
            .skipped
            .iter()
            .any(|s| s.contains("looks like Doraemon (2005)"));
        assert_eq!(named, !grabs, "{report:?}");
    }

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
        "[DP] Hunter x Hunter - 003 [Multi Subs][Tri Audio][BDRip][1080p][Hi10][FLAC/EAC3]",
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

    // From the sequel's side: `Jujutsu Kaisen - 18` is past the first season's
    // twelve, so it is the sequel's sixth, and identify keeps it.
    let server = MockServer::start().await;
    let html = nyaa_results_page(&nyaa_row(
        "3434343434343434343434343434343434343434",
        99202,
        "[Group] Jujutsu Kaisen - 18 (1080p) [ABCD1234].mkv",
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

    // For the 2001 series: its own release, the 2019 remake's (the year fits
    // only the remake: kept, labeled, scored below), and a sequel named by its
    // subtitle (dropped).
    let server = MockServer::start().await;
    let html = nyaa_results_page(&format!(
        "{}{}{}",
        nyaa_row(
            "5656565656565656565656565656565656565656",
            99301,
            "[Group] Fruits Basket (2019) - 05 (TX 1280x720 x264 AAC).mp4",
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
    assert!(
        titles[1].starts_with("[Group] Fruits Basket (2019) - 05"),
        "{titles:?}"
    );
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

/// The 1996 Rurouni Kenshin with episodes 3 and 24 on disk, and what the caches
/// know of its franchise: the 2023 remake from the series' own relations,
/// and once `hydrated` the remake's second season from the remake's.
async fn kenshin_1996(
    hydrated: bool,
) -> (
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    let name = "Rurouni Kenshin: Meiji Kenkaku Romantan";
    let entry = |id: i64, romaji: &str, english: &str, episodes: i32, years: (i32, i32)| {
        let mut detail = detail_for(id, romaji);
        detail.title_english = english.into();
        detail.title_native = String::new();
        detail.episodes = Some(episodes);
        detail.season_year = Some(years.0);
        detail.end_year = Some(years.1);
        detail
    };
    let mut original = entry(45, name, "Rurouni Kenshin", 94, (1996, 1998));
    original.synonyms = vec!["Rurouni Kenshin: Meiji Swordsman Romantic Story".into()];
    let remake = entry(
        142877,
        &format!("{name} (2023)"),
        "Rurouni Kenshin (2023)",
        24,
        (2023, 2023),
    );
    let kyoto = entry(
        171637,
        &format!("{name} - Kyoto Douran"),
        "Rurouni Kenshin -Kyoto Disturbance-",
        23,
        (2024, 2025),
    );
    let (state, series_id, client, root) = series_on_disk(
        45,
        name,
        &[(3, "[DVD 480p]"), (24, "[DVD 480p]")],
        default_config(),
    )
    .await;
    ryokan::models::metadata_cache::upsert(&state.db, series_id, 45, None, &original)
        .await
        .unwrap();
    seed_relatives_in_caches(&state.db, &original, &[(&remake, "ALTERNATIVE")]).await;
    if hydrated {
        seed_relatives_in_caches(&state.db, &remake, &[(&kyoto, "SEQUEL")]).await;
        // Writing the remake's relations dropped the row the original's
        // wrote into them, as the metadata walk's order does.
        seed_relatives_in_caches(&state.db, &original, &[(&remake, "ALTERNATIVE")]).await;
    }
    (state, series_id, client, root)
}

/// The remake's second season is titled with the 1996 series' whole name
/// and a plain episode number. Episode 21 is missing, and episode 3 a file
/// a better copy may replace.
#[tokio::test]
async fn a_remakes_second_season_is_not_grabbed_for_the_original() {
    let _gate = ENV_LOCK.lock().await;
    let kyoto_douran = |tail: &str| {
        format!("[Erai-raws] Rurouni Kenshin: Meiji Kenkaku Romantan - Kyoto Douran - {tail}")
    };
    let _nyaa = nyaa_listing(&[
        (
            &kyoto_douran("21 [1080p CR WEBRip HEVC EAC3][MultiSub][00FB19D1]"),
            0x8301,
        ),
        (
            "[Erai-raws] Rurouni Kenshin - Kyoto Douran - 03 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
            0x8302,
        ),
    ])
    .await;
    for hydrated in [false, true] {
        for episode in [21, 3] {
            let (state, series_id, client, _root) = kenshin_1996(hydrated).await;
            let axum::Json(report) = auto_search_episode(
                axum::extract::State(state.clone()),
                axum::extract::Path((series_id, episode)),
                axum::extract::Query(AutoSearchQuery::default()),
            )
            .await
            .expect("episode search");
            assert!(
                report.grabbed.is_empty() && client.add_calls().is_empty(),
                "hydrated {hydrated}, episode {episode}: {:?}",
                report.grabbed
            );
            let why = if hydrated {
                "fit another entry of it better"
            } else {
                "none named the series exactly"
            };
            assert!(
                report
                    .skipped
                    .iter()
                    .any(|line| line.contains(why) && line.contains("Kyoto Douran")),
                "hydrated {hydrated}, episode {episode}: {report:?}"
            );
        }
    }
    unset_nyaa_base();

    // The original's own release is still taken, with the remake outside
    // the library.
    let own = "[AHSH] Rurouni Kenshin - 02 [480p].mkv";
    let _nyaa = nyaa_listing_posted(&[(own, 0x8303, "02 Jan 2014")]).await;
    for hydrated in [false, true] {
        let (state, series_id, _client, _root) = kenshin_1996(hydrated).await;
        let axum::Json(report) = auto_search_episode(
            axum::extract::State(state.clone()),
            axum::extract::Path((series_id, 2)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await
        .expect("episode search");
        assert_eq!(report.grabbed.len(), 1, "hydrated {hydrated}: {report:?}");
    }
    unset_nyaa_base();
}

/// Two groups post the remake's first season with no year, one under the
/// original's name and one under a synonym only the original has. Episodes
/// 20, 21 and 23 are missing, and episode 24 a file a better copy may
/// replace.
#[tokio::test]
async fn a_remakes_first_season_is_not_grabbed_for_the_original() {
    let _gate = ENV_LOCK.lock().await;
    let varyg = |tail: &str| {
        format!(
            "Rurouni Kenshin {tail} 1080p CR WEB-DL AAC2.0 H 264-VARYG (Rurouni Kenshin: Meiji Kenkaku Romantan, Dual-Audio, Multi-Subs)"
        )
    };
    let _nyaa = nyaa_listing_posted(&[
        (
            &varyg("S01E20 Meiji Swordsman Romantic Story Act Zero Part One"),
            0x8311,
            "25 Feb 2024",
        ),
        (
            &varyg("S01E21 Meiji Swordsman Romantic Story Act Zero Part Two"),
            0x8312,
            "03 Mar 2024",
        ),
        (
            "Rurouni Kenshin - Meiji Kenkaku Romantan - S01E23 - MULTi 1080p WEB x264 -NanDesuKa (CR).mkv (Japanese, Spanish, English, Portuguese, Hindi Dubs)",
            0x8313,
            "17 Mar 2024",
        ),
        (
            "Rurouni Kenshin - Meiji Kenkaku Romantan - S01E24 - MULTi 1080p WEB x264 -NanDesuKa (CR).mkv (Japanese, Spanish, Portuguese, English, Hindi Dubs)",
            0x8314,
            "24 Mar 2024",
        ),
    ])
    .await;
    for hydrated in [false, true] {
        for episode in [20, 21, 23, 24] {
            let (state, series_id, client, _root) = kenshin_1996(hydrated).await;
            let axum::Json(report) = auto_search_episode(
                axum::extract::State(state.clone()),
                axum::extract::Path((series_id, episode)),
                axum::extract::Query(AutoSearchQuery::default()),
            )
            .await
            .expect("episode search");
            assert!(
                report.grabbed.is_empty() && client.add_calls().is_empty(),
                "hydrated {hydrated}, episode {episode}: {:?}",
                report.grabbed
            );
            assert!(
                report.skipped.iter().any(|line| {
                    line.contains("could be a later show of the same name")
                        && line.contains("Meiji Kenkaku Romantan (2023)")
                }),
                "hydrated {hydrated}, episode {episode}: {report:?}"
            );
        }
    }
    unset_nyaa_base();
}

/// A split part (Steel Ball Run 2nd - 3rd STAGE, offset 1 from 1st STAGE,
/// absolute only) queries the number its releases carry, and the list keeps
/// only the release that is really the episode. Every pass that names an
/// episode uses it: `Steel Ball Run 06` would fetch episode 5's release.
#[tokio::test]
async fn find_all_for_target_queries_a_split_part_by_its_absolute_number() {
    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let rows = [
        nyaa_row(
            "1111111111111111111111111111111111111111",
            7007,
            "[Group] Steel Ball Run - 07 [1080p NF WEB-DL AVC AAC]",
            "1.3 GiB",
            50,
        ),
        nyaa_row(
            "2222222222222222222222222222222222222222",
            6006,
            "[Group] Steel Ball Run - 06 [1080p NF WEB-DL AVC AAC]",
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
        &cfs,
        &state.indexers,
    )
    .await;
    let titles: Vec<&str> = results.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(
        titles,
        vec!["[Group] Steel Ball Run - 07 [1080p NF WEB-DL AVC AAC]"],
        "{titles:?}"
    );

    unset_nyaa_base();
}

// ─── The release group filter ───────────────────────────────────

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

    let (best, diag) = find_best_for_target_with_diag(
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

    let (best, diag) = find_best_for_target_with_diag(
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

#[tokio::test]
async fn auto_search_leaves_a_dub_alone_when_subs_are_preferred() {
    // The dub is the only release of the episode: nothing is taken and the
    // report names it, a person's list still shows it, and with dubs
    // preferred it is grabbed.
    let _gate = ENV_LOCK.lock().await;
    const DUB: &str =
        "[Yameii] Magical Explorer - S01E13 [English Dub] [CR WEB-DL 1080p H264 AAC] [FAFD333F]";
    let (_server, state) = mock_every_query(
        &nyaa_row(
            "a340a340a340a340a340a340a340a340a340a340",
            342,
            DUB,
            "1.0 GiB",
            500,
        ),
        3320,
        "Magical Explorer",
        "",
    )
    .await;
    let detail = detail_for(3320, "Magical Explorer");
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let find = async |cfg: &Config| {
        find_best_for_target_with_diag(
            &state.db,
            &detail,
            cfg,
            &SearchTarget::Episode(13),
            false,
            false,
            &cfs,
            &state.indexers,
            None,
            Asked::Automatically,
        )
        .await
    };

    let subs = default_config();
    assert!(subs.prefer_subs, "the default");
    let (best, diag) = find(&subs).await;
    assert!(best.is_none(), "got {best:?}");
    assert_eq!(diag.dub_only, [DUB], "{diag:?}");
    let message = diag.describe("release").expect("a report line");
    assert!(
        message.contains("dubs without the original audio") && message.contains(DUB),
        "{message}"
    );

    let listed = find_all_for_target(
        &state.db,
        &detail,
        &subs,
        &SearchTarget::Episode(13),
        &cfs,
        &state.indexers,
    )
    .await;
    assert_eq!(release_summary(&listed).len(), 1, "{listed:?}");

    let dubs = Config {
        prefer_subs: false,
        ..default_config()
    };
    let (best, diag) = find(&dubs).await;
    assert_eq!(best.expect("the dub is taken").title, DUB, "{diag:?}");
    unset_nyaa_base();
}

/// The preview is the only release of the episode: nothing is taken and
/// the report names it. A person's list still shows it.
#[tokio::test]
async fn auto_search_leaves_a_release_too_small_for_an_episode() {
    let _gate = ENV_LOCK.lock().await;
    const PREVIEW: &str = "[CCS-PV] One Piece 492(720p)[25B4E223]";
    let row = |size: &str| {
        nyaa_row(
            "a341a341a341a341a341a341a341a341a341a341",
            203018,
            PREVIEW,
            size,
            5,
        )
    };
    let mut detail = detail_for(21, "One Piece");
    detail.episodes = None;
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    for (size, taken) in [("5.0 MiB", false), ("300.0 MiB", true)] {
        let (_server, state) = mock_every_query(&row(size), 21, "One Piece", "").await;
        let (best, diag) = find_best_for_target_with_diag(
            &state.db,
            &detail,
            &default_config(),
            &SearchTarget::Episode(492),
            false,
            false,
            &cfs,
            &state.indexers,
            None,
            Asked::Automatically,
        )
        .await;
        assert_eq!(best.is_some(), taken, "{size}: {diag:?}");
        let report = diag.describe("release").unwrap_or_default();
        assert_eq!(
            report.contains("too small to hold an episode"),
            !taken,
            "{size}: {report}"
        );
        let listed = find_all_for_target(
            &state.db,
            &detail,
            &default_config(),
            &SearchTarget::Episode(492),
            &cfs,
            &state.indexers,
        )
        .await;
        assert_eq!(listed.len(), 1, "{size}: {listed:?}");
    }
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
    // The BD probe runs only when no BluRay candidate was found, and an
    // unlisted group's BluRay doesn't count as one.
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
        "Group",
    )
    .await;
    Mock::given(method("GET"))
        .and(query_param("q", "Probe Show bluray"))
        .and(query_param("page", "rss"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(nyaa_results_page(&nyaa_row(
                "d330d330d330d330d330d330d330d330d330d330",
                341,
                "[Group] Probe Show - 03 (BluRay 1080p).mkv",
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

    let best = find_best_for_target(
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
        Some("Group"),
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

    let (best, diag) = find_best_batch_for_target(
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

    // Its pack failed before (Mark failed, or a misgrab).
    const PACK: &str = "[Group] Pack Show 01-12 (1080p) [Batch]";
    const HASH: &str = "f330f330f330f330f330f330f330f330f330f330";
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series")
        .fetch_one(&state.db)
        .await
        .unwrap();
    let grab =
        ryokan::test_support::seed_grabbed_torrent(&state.db, series_id, HASH, PACK, &[1]).await;
    ryokan::test_support::mark_failed(&state.db, grab, "misgrab")
        .await
        .unwrap();
    let (best, _) = find_best_batch_for_target(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
    )
    .await;
    assert_eq!(best.map(|b| b.title), None);
    unset_nyaa_base();
}

/// The settings that keep a release out of an automatic search, however it
/// ranks: a Custom Format minimum (there is no format here, so every
/// release totals 0), and BluRay only for a finished series.
#[tokio::test]
async fn an_automatic_search_takes_nothing_the_settings_rule_out() {
    const EPISODE: &str = "[Group] Rule Show - 03 (1080p) [WEB-DL].mkv";
    const PACK: &str = "[Group] Rule Show 01-12 (1080p WEB-DL) [Batch]";
    let _gate = ENV_LOCK.lock().await;
    let rows = [
        ("0a30a30a30a30a30a30a30a30a30a30a30a30a30", EPISODE),
        ("0b30b30b30b30b30b30b30b30b30b30b30b30b30", PACK),
    ]
    .map(|(hash, title)| nyaa_row(hash, 360, title, "4.0 GiB", 50))
    .concat();
    let (_server, state) = mock_every_query(&rows, 3313, "Rule Show", "").await;
    let detail = detail_for(3313, "Rule Show");
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    for (minimum, finished, taken) in [
        (0, "same_as_airing", true),
        (600, "same_as_airing", false),
        (0, "bd_only", false),
    ] {
        let cfg = Config {
            custom_format_minimum_score: minimum,
            finished_series_quality: finished.into(),
            ..default_config()
        };
        let episode = find_best_for_target(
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
        let (pack, _) = find_best_batch_for_target(
            &state.db,
            &detail,
            &cfg,
            &SearchTarget::Single,
            &cfs,
            &state.indexers,
        )
        .await;
        assert_eq!(
            [episode, pack].map(|best| best.map(|b| b.title)),
            [EPISODE, PACK].map(|title| taken.then(|| title.to_string())),
            "minimum {minimum}, {finished}"
        );
    }
    unset_nyaa_base();
}

/// A relation card of `detail`.
fn relation_card(detail: &AnimeDetail, relation: &str) -> ryokan::services::anilist::RelatedEntry {
    ryokan::services::anilist::RelatedEntry {
        id: detail.id,
        id_mal: detail.id_mal,
        title_romaji: detail.title_romaji.clone(),
        title_english: detail.title_english.clone(),
        title_native: detail.title_native.clone(),
        cover_url: String::new(),
        format: detail.format.clone(),
        status: detail.status.clone(),
        status_display: detail.status_display.clone(),
        episodes: detail.episodes,
        relation_type: relation.into(),
        season_year: detail.season_year,
        media_type: "ANIME".into(),
    }
}

#[tokio::test]
async fn the_batch_auto_grab_leaves_a_season_the_series_is_not() {
    // A series just added knows its sequel and nothing further, so no entry
    // of the franchise is the third season and none claims its pack.
    use ryokan::services::auto_search::{BatchList, collect_scored_batches_for_target};
    const THIRD: &str =
        "[Judas] Sousou no Frieren (Season 3) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)";
    const FIRST: &str =
        "[Judas] Sousou no Frieren (Season 1) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)";
    let _gate = ENV_LOCK.lock().await;
    let third = nyaa_row(
        "0820082008200820082008200820082008200820",
        820,
        THIRD,
        "20.0 GiB",
        900,
    );
    let first = nyaa_row(
        "0821082108210821082108210821082108210821",
        821,
        FIRST,
        "20.0 GiB",
        10,
    );
    let mut detail = detail_for(154587, "Sousou no Frieren");
    detail.episodes = Some(28);
    let second = detail_for(182255, "Sousou no Frieren 2nd Season");
    detail.relations = vec![relation_card(&second, "SEQUEL")];
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let cfg = default_config();

    let (_server, state) = mock_every_query(&third, 154587, "Sousou no Frieren", "").await;
    let (best, diag) = find_best_batch_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
    )
    .await;
    assert_eq!(best.map(|b| b.title), None);
    assert_eq!(
        diag.other_season,
        vec![(THIRD.to_string(), "names another season")]
    );

    let both = format!("{third}{first}");
    let (_server, state) = mock_every_query(&both, 154587, "Sousou no Frieren", "").await;
    let (best, _) = find_best_batch_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
    )
    .await;
    assert_eq!(best.map(|b| b.title).as_deref(), Some(FIRST));
    // A person's list still offers both.
    let listed = collect_scored_batches_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
        BatchList::Interactive,
    )
    .await;
    assert_eq!(listed.len(), 2, "{listed:?}");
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

    let hits = find_all_for_episodes(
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
    // The series' "Upgrades from private trackers" box governs every upgrade
    // search, not just the daily sweep: the series page's and Wanted's searches
    // reach the same on-disk episodes through this handler.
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
            whole_torrents: false,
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
        find_best_for_target(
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
    // The BD probe never names the episode, so every target of a series would
    // send the same probe queries (13 times for a 13-episode upgrade sweep). A
    // memo the targets share sends each once, to Nyaa and to the indexers.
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
        whole_torrents: false,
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

/// A torznab indexer that holds `titles`, each with its seeders: it answers
/// a search with those that hold every word of it, the first `page` of
/// them, and notes each query and when it came.
struct TorznabIndex {
    titles: Vec<(String, i32)>,
    page: usize,
    asked: std::sync::Arc<StdMutex<Vec<(std::time::Instant, String)>>>,
}

impl wiremock::Respond for TorznabIndex {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let words = |text: &str| -> std::collections::HashSet<String> {
            text.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect()
        };
        let q = request
            .url
            .query_pairs()
            .find(|(k, _)| k == "q")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        let items: String = self
            .titles
            .iter()
            .enumerate()
            .filter(|(_, (title, _))| words(&q).is_subset(&words(title)))
            .take(self.page)
            .map(|(n, (title, seeders))| {
                format!(
                    r#"<item><title>{title}</title><guid>g{n}</guid><enclosure url="http://tracker.example/dl/{n}" length="1400000000" type="application/x-bittorrent"/><torznab:attr name="seeders" value="{seeders}"/><torznab:attr name="infohash" value="{n:040x}"/><torznab:attr name="category" value="5070"/></item>"#
                )
            })
            .collect();
        self.asked
            .lock()
            .unwrap()
            .push((std::time::Instant::now(), q));
        ResponseTemplate::new(200).set_body_string(format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>{items}</channel></rss>"#
        ))
    }
}

/// A search of several episodes asks an indexer for each title once, and
/// for a title's episodes only when it has something under the title and
/// that doesn't hold the episode: one form of each, spaced out, in no
/// foreign script. Nyaa's own list is not narrowed.
#[tokio::test]
async fn a_series_search_does_not_flood_an_indexer() {
    use ryokan::services::indexers::pacing;
    use std::sync::Arc;
    let _gate = ENV_LOCK.lock().await;
    let nyaa = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&nyaa)
        .await;
    set_nyaa_base(&nyaa.uri());
    let torznab = MockServer::start().await;
    let asked = Arc::new(StdMutex::new(Vec::new()));
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(TorznabIndex {
            // Episode 4's number is no word of its own.
            titles: vec![
                (
                    "[SubsPlease] Sousou no Frieren - 03 (1080p) [77EB1D8E].mkv".into(),
                    12,
                ),
                ("[Group] Sousou no Frieren S01E04 (1080p).mkv".into(), 12),
            ],
            page: 100,
            asked: asked.clone(),
        })
        .mount(&torznab)
        .await;
    let state = build_state().await;
    let row = ryokan::models::indexers::Indexer {
        id: 9403,
        name: "flood-indexer".to_string(),
        kind: ryokan::models::indexers::KIND_TORZNAB.to_string(),
        url: format!("{}/api", torznab.uri()),
        api_key: "k".to_string(),
        priority: 25,
        enabled: true,
        is_private_tracker: false,
        whole_torrents: false,
        seed_ratio: None,
        seed_time_minutes: None,
        min_seeders: 1,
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
    *state.indexers.write().await = Arc::new(vec![
        ryokan::services::indexers::torznab::TorznabIndexer::from_row_arc(&row)
            .expect("indexer must build"),
    ]);
    pacing::keep_gap_for(row.id);

    let mut detail = detail_for(154587, "Sousou no Frieren");
    detail.title_english = "Frieren: Beyond Journey’s End".into();
    detail.title_native = "葬送のフリーレン".into();
    detail.episodes = Some(28);
    detail.synonyms = [
        "Frieren at the Funeral",
        "장송의 프리렌",
        "Frieren: Oltre la Fine del Viaggio",
        "คำอธิษฐานในวันที่จากลา Frieren",
        "Frieren e a Jornada para o Além",
        "Frieren – Nach dem Ende der Reise",
        "葬送的芙莉蓮",
        "Frieren: Más allá del final del viaje",
        "Frieren en de reis na het einde",
        "Pháp sư tiễn táng",
        "Фрирен, провожающая в последний путь",
        "Frieren. U kresu drogi",
        "فريرن: ما وراء نهاية الرحلة",
    ]
    .map(String::from)
    .to_vec();
    let memo = ryokan::services::auto_search::SearchMemo::default();
    let mut found = Vec::new();
    for episode in 3..=8 {
        let best = find_best_for_target(
            &state.db,
            &detail,
            &default_config(),
            &SearchTarget::Episode(episode),
            false,
            false,
            &[],
            &state.indexers,
            Some(&memo),
            Asked::Automatically,
        )
        .await;
        found.extend(best.map(|best| (episode, best.title)));
    }
    let nyaa_asked = received_searches(&nyaa).await;
    unset_nyaa_base();

    let asked = asked.lock().unwrap().clone();
    let queries: Vec<&str> = asked.iter().map(|(_, q)| q.as_str()).collect();
    // The titles once each, and the numbers of the few it has.
    assert!(queries.len() <= 40, "{} {queries:#?}", queries.len());
    let mut seen = std::collections::HashSet::new();
    for query in &queries {
        let words: Vec<String> = query
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.trim_start_matches('0').to_string())
            .collect();
        assert!(seen.insert(words), "asked twice: {query} in {queries:#?}");
        assert!(
            !query
                .chars()
                .any(|c| c.is_alphabetic()
                    && (c > '\u{1EFF}' || ('\u{0370}'..'\u{1E00}').contains(&c))),
            "{query}"
        );
    }
    assert!(queries.contains(&"Sousou no Frieren 05"), "{queries:#?}");
    assert!(
        !queries
            .iter()
            .any(|q| q.ends_with(" 03") || q.ends_with(" 04")),
        "asked for an episode it listed: {queries:#?}"
    );
    let span = asked[asked.len() - 1].0 - asked[0].0;
    assert!(
        span >= pacing::GAP * (asked.len() as u32 - 1) - pacing::GAP,
        "{} requests in {span:?}",
        asked.len()
    );
    assert_eq!(
        found,
        [
            (
                3,
                "[SubsPlease] Sousou no Frieren - 03 (1080p) [77EB1D8E].mkv".to_string()
            ),
            (
                4,
                "[Group] Sousou no Frieren S01E04 (1080p).mkv".to_string()
            ),
        ]
    );
    // Nyaa is asked as before, native titles included.
    assert!(
        nyaa_asked.iter().any(|(_, q)| q == "葬送のフリーレン 05"),
        "{nyaa_asked:#?}"
    );
}

/// Episodes 3 and 4 of `Sousou no Frieren`, searched as a series search
/// does over an indexer (minimum seeders 1) that holds `titles` and cuts
/// its pages at 25: the releases taken.
async fn taken_from_a_cut_page(indexer_id: i64, titles: Vec<(String, i32)>) -> Vec<String> {
    use std::sync::Arc;
    let nyaa = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page("")))
        .mount(&nyaa)
        .await;
    set_nyaa_base(&nyaa.uri());
    let torznab = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(TorznabIndex {
            titles,
            page: 25,
            asked: Arc::default(),
        })
        .mount(&torznab)
        .await;
    let state = build_state().await;
    let row = ryokan::models::indexers::Indexer {
        id: indexer_id,
        name: "cut-page-indexer".to_string(),
        kind: ryokan::models::indexers::KIND_TORZNAB.to_string(),
        url: format!("{}/api", torznab.uri()),
        api_key: "k".to_string(),
        priority: 25,
        enabled: true,
        is_private_tracker: false,
        whole_torrents: false,
        seed_ratio: None,
        seed_time_minutes: None,
        min_seeders: 1,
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
    *state.indexers.write().await = Arc::new(vec![
        ryokan::services::indexers::torznab::TorznabIndexer::from_row_arc(&row)
            .expect("indexer must build"),
    ]);
    let mut detail = detail_for(154587, "Sousou no Frieren");
    detail.episodes = Some(28);
    let memo = ryokan::services::auto_search::SearchMemo::default();
    let mut taken = Vec::new();
    for episode in [3, 4] {
        let best = find_best_for_target(
            &state.db,
            &detail,
            &default_config(),
            &SearchTarget::Episode(episode),
            false,
            false,
            &[],
            &state.indexers,
            Some(&memo),
            Asked::Automatically,
        )
        .await;
        taken.extend(best.map(|best| best.title));
    }
    unset_nyaa_base();
    taken
}

/// Newest first, the title's page holds releases no one seeds any more.
/// The episode that is seeded is past its end.
#[tokio::test]
async fn an_indexer_whose_page_is_all_dead_is_still_asked_for_the_episode() {
    let _gate = ENV_LOCK.lock().await;
    let seeded = "[SubsPlease] Sousou no Frieren - 03 (1080p) [77EB1D8E].mkv";
    let titles = (4..=28)
        .rev()
        .map(|n| (format!("[Group] Sousou no Frieren - {n:02} (1080p).mkv"), 0))
        .chain([(seeded.to_string(), 12)])
        .collect();
    assert_eq!(taken_from_a_cut_page(9404, titles).await, [seeded]);
}

/// A copy of the episode on a page that is cut does not stand for all the
/// indexer has: the better one is past the end.
#[tokio::test]
async fn an_episode_listed_on_a_cut_page_is_still_asked_for() {
    let _gate = ENV_LOCK.lock().await;
    let better = "[SubsPlease] Sousou no Frieren - 03 (1080p) [77EB1D8E].mkv";
    let titles = [("[Group] Sousou no Frieren - 03 (480p).mkv".to_string(), 12)]
        .into_iter()
        .chain((5..=28).rev().map(|n| {
            (
                format!("[Group] Sousou no Frieren - {n:02} (1080p).mkv"),
                12,
            )
        }))
        .chain([(better.to_string(), 12)])
        .collect();
    assert_eq!(taken_from_a_cut_page(9405, titles).await, [better]);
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
            find_best_for_target(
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
    use ryokan::services::auto_search::{BatchList, collect_scored_batches_for_target};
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

    let results =
        find_all_for_target(&state.db, &detail, &cfg, &episode, &cfs, &state.indexers).await;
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
    let rows: Vec<_> = rows
        .iter()
        .map(|&(title, n)| (title, n, "01 Apr 2024"))
        .collect();
    nyaa_listing_posted(&rows).await
}

/// [`nyaa_listing`] with the day each release was posted.
async fn nyaa_listing_posted(rows: &[(&str, u64, &str)]) -> MockServer {
    let server = MockServer::start().await;
    let items: String = rows
        .iter()
        .map(|(title, n, day)| nyaa_row_posted(&format!("{n:040x}"), *n, title, "2.0 GiB", 40, day))
        .collect();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&items)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    server
}

/// The season header's button grabs a pack for the missing episodes, and its
/// import leaves the better files there alone. A pack that could land no
/// file at all is not downloaded.
#[tokio::test]
async fn the_batch_button_grabs_no_pack_that_brings_nothing() {
    let _gate = ENV_LOCK.lock().await;
    let pack = "[Grp] Whole Show - 01-03 [BD 1080p][Batch]";
    let better = "(2160p) [BD]";
    let worse = "(480p) [WEB]";
    let whole = &[(1, better), (2, better), (3, better)][..];
    for (files, imports, brings) in [
        (whole, true, false),
        (&[(1, better), (2, better)][..], true, true),
        (&[(1, better), (2, better), (3, worse)][..], true, true),
        // With post-processing off nothing in the library is replaced.
        (whole, false, true),
    ] {
        let _nyaa = nyaa_listing(&[(pack, 0x9409)]).await;
        let cfg = Config {
            post_processing_enabled: imports,
            ..default_config()
        };
        let (state, series_id, client, _root) =
            series_on_disk(9409, "Whole Show", files, cfg).await;
        let pressed = ryokan::handlers::library::search::search_batch_releases(
            axum::extract::State(state.clone()),
            axum::extract::Path(series_id),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await;
        let logs = dump_logs(&state.db).await;
        assert_eq!(
            client.add_calls().len(),
            usize::from(brings),
            "{files:?}\n{logs}"
        );
        let grabs: Vec<i64> = sqlx::query_scalar("SELECT id FROM grabbed_torrents")
            .fetch_all(&state.db)
            .await
            .unwrap();
        if brings {
            assert!(pressed.is_ok(), "{files:?}");
            assert!(
                ryokan::models::grabbed_torrents::is_found_by_batch_search(&state.db, grabs[0])
                    .await
            );
            continue;
        }
        let (status, message) = pressed.map(|_| ()).unwrap_err();
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(
            message,
            format!(
                "The best batch found is {pack}. It has no episode you're missing and no upgrade \
                 for the ones you have. To take it anyway, use Pick a batch release."
            )
        );
        assert_eq!(grabs, Vec::<i64>::new());
        assert!(logs.contains("it would also replace episode 1"), "{logs}");
    }
    unset_nyaa_base();
}

/// Press the series' "Search batch".
async fn press_batch_button(
    state: &AppState,
    series_id: i64,
) -> Result<ryokan::services::auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .map(|axum::response::Json(report)| report)
}

/// The packs of `nyaa_listing` below, best first.
const FOUR_PACKS: [(&str, u64); 4] = [
    ("[Grp] Taken Show - 01-03 [BD 1080p][Batch]", 0x9501),
    ("[Grp] Taken Show - 01-03 [BD 720p][Batch]", 0x9502),
    ("[Grp] Taken Show - 01-03 [WEB 720p][Batch]", 0x9503),
    ("[Grp] Taken Show - 01-03 [WEB 480p][Batch]", 0x9504),
];

/// A dead link of the best pack says nothing of the next one, and a client
/// that is down has said it for them all.
#[tokio::test]
async fn the_batch_button_goes_on_past_a_pack_the_client_refuses() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&FOUR_PACKS).await;
    let down = "error sending request for url (http://qbit:8080/)";
    for (refusals, taken) in [
        (&["Fails."][..], Some(1)),
        (&["Fails.", "Fails too."], Some(2)),
        (&["Fails.", "Fails too.", "Fails."], None),
        (&[down], None),
    ] {
        let (state, series_id, client, _root) =
            series_on_disk(9412, "Taken Show", &[], default_config()).await;
        for ((_, n), error) in FOUR_PACKS.iter().zip(refusals) {
            client.refuse(&format!("{n:040x}"), error);
        }
        let pressed = press_batch_button(&state, series_id).await;
        let grabbed: Vec<String> = client
            .add_calls()
            .into_iter()
            .map(|(_, hash)| hash)
            .collect();
        let logs = dump_logs(&state.db).await;
        let asked = logs.matches("Failed to add batch").count();
        assert_eq!(asked, refusals.len(), "{logs}");
        match taken {
            Some(place) => {
                assert_eq!(
                    pressed.unwrap().grabbed[0].release_title,
                    FOUR_PACKS[place].0
                );
                assert_eq!(grabbed, [format!("{:040x}", FOUR_PACKS[place].1)], "{logs}");
            }
            None => {
                let (status, message) = pressed.map(|_| ()).unwrap_err();
                assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
                assert_eq!(message, refusals[0]);
                assert_eq!(grabbed, Vec::<String>::new(), "{logs}");
            }
        }
        let rows = ryokan::test_support::count_grabs_for_series(&state.db, series_id).await;
        assert_eq!(
            rows,
            i64::from(taken.is_some()),
            "a refused pack leaves no row"
        );
    }
    unset_nyaa_base();
}

/// The next pack would bring nothing: what the client said of the best one
/// is the answer, not that there is no better pack.
#[tokio::test]
async fn the_batch_button_answers_with_the_refusal_when_the_next_pack_brings_nothing() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&FOUR_PACKS[..2]).await;
    let on_disk = "(720p) [BD]";
    let files = [(1, on_disk), (2, on_disk), (3, on_disk)];
    let cfg = Config {
        post_processing_enabled: true,
        ..default_config()
    };
    let (state, series_id, client, _root) = series_on_disk(9413, "Taken Show", &files, cfg).await;
    client.refuse(&format!("{:040x}", FOUR_PACKS[0].1), "Fails.");
    let refused = press_batch_button(&state, series_id).await.map(|_| ());
    assert_eq!(
        refused,
        Err((axum::http::StatusCode::BAD_GATEWAY, "Fails.".to_string()))
    );
    assert!(client.add_calls().is_empty());
    unset_nyaa_base();
}

/// With "Upgrades from private trackers" off, the button names that setting
/// only for a pack that would be an upgrade without it. With the series'
/// Upgrades off, no pack is one.
#[tokio::test]
async fn the_batch_button_says_when_only_the_private_tracker_is_in_the_way() {
    let _gate = ENV_LOCK.lock().await;
    let pack = "[Grp] Guarded Show - 01-03 [BD 1080p][Batch]";
    let _nyaa = nyaa_listing(&[]).await;
    let tracker = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(torznab_feed(pack, &format!("{:040x}", 0x940b))),
        )
        .mount(&tracker)
        .await;
    let better = "(2160p) [BD]";
    let worse = "(480p) [WEB]";
    let no_upgrade = "It has no episode you're missing and no upgrade for the ones you have.";
    let private = "It has no episode you're missing. It has an upgrade for the ones you have, but \
                   it is from a private tracker, and Upgrades from private trackers is off for \
                   this series.";
    for (on_disk, upgrades, private_upgrades, refused) in [
        (worse, true, false, Some(private)),
        (better, true, false, Some(no_upgrade)),
        (worse, false, true, Some(no_upgrade)),
        (worse, true, true, None),
    ] {
        let files = [(1, on_disk), (2, on_disk), (3, on_disk)];
        let cfg = Config {
            post_processing_enabled: true,
            ..default_config()
        };
        let (state, series_id, client, _root) =
            series_on_disk(9411, "Guarded Show", &files, cfg).await;
        ryokan::models::indexers::insert(
            &state.db,
            ryokan::models::indexers::IndexerForm {
                name: "Tracker",
                kind: ryokan::models::indexers::KIND_TORZNAB,
                url: &format!("{}/api", tracker.uri()),
                api_key: "key",
                priority: 25,
                enabled: true,
                is_private_tracker: true,
                whole_torrents: false,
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
        ryokan::models::series::update_allow_upgrades(&state.db, series_id, upgrades)
            .await
            .unwrap();
        ryokan::models::series::update_allow_pt_upgrades(&state.db, series_id, private_upgrades)
            .await
            .unwrap();
        let pressed = ryokan::handlers::library::search::search_batch_releases(
            axum::extract::State(state.clone()),
            axum::extract::Path(series_id),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await;
        let message = pressed.err().map(|(_, message)| message);
        let expected = refused.map(|why| {
            format!(
                "The best batch found is {pack}. {why} To take it anyway, use Pick a batch release."
            )
        });
        assert_eq!(message, expected, "{}", dump_logs(&state.db).await);
        assert_eq!(client.add_calls().len(), usize::from(refused.is_none()));
    }
    unset_nyaa_base();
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
    // Episode 1 is a pinned Remux and episode 2 is under the cutoff. A pack
    // found for episode 2 is judged against every episode it covers, so it is
    // not taken over the pinned file.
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

// ─── A pack beside what is already downloading ─────────────────────

const ERAI_PACK: (&str, u64) = (
    "[Erai-raws] 86 Eighty-Six Part 2 - 01 ~ 12 [1080p][Multiple Subtitle]",
    0x9501,
);
/// Part 2's episodes 1, 2 and 11, as the season counts them.
const SUBSPLEASE_12: (&str, u64) = (
    "[SubsPlease] 86 - Eighty Six - 12 (1080p) [5D1A3C41].mkv",
    0x9502,
);
const SUBSPLEASE_13: (&str, u64) = (
    "[SubsPlease] 86 - Eighty Six - 13 (1080p) [87C492A3].mkv",
    0x9503,
);
const SUBSPLEASE_22: (&str, u64) = (
    "[SubsPlease] 86 - Eighty Six - 22 (1080p) [7AD00548].mkv",
    0x9504,
);

/// 86 EIGHTY-SIX Part 2 with `files` on disk, the first its episode 1, and
/// episodes 1, 2 and 11 monitored. The pack's group outranks the others.
async fn eighty_six_part_2(
    files: &[&str],
) -> (
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    let titles = |id: i64, romaji: &str, english: &str, episodes: i32| AnimeDetail {
        title_romaji: romaji.into(),
        title_english: english.into(),
        title_native: String::new(),
        episodes: Some(episodes),
        season_year: Some(2021),
        end_year: Some(2021 + i32::from(episodes == 12)),
        ..detail_for(id, "")
    };
    let first = titles(116589, "86: Eighty Six", "86 EIGHTY-SIX", 11);
    let mut part_2 = titles(131586, "86: Eighty Six Part 2", "86 EIGHTY-SIX Part 2", 12);
    part_2.relations = vec![ryokan::services::anilist::RelatedEntry {
        id: first.id,
        id_mal: None,
        title_romaji: first.title_romaji.clone(),
        title_english: first.title_english.clone(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: String::new(),
        episodes: first.episodes,
        relation_type: "PREQUEL".into(),
        season_year: first.season_year,
        media_type: "ANIME".into(),
    }];
    ryokan::services::anibridge::seed_tvdb_ranges_for_tests(&[
        (first.id, 378609, 1, 1, 11),
        (part_2.id, 378609, 1, 12, 23),
    ])
    .await;
    let (state, series_id, client, root) = series_on_disk(
        part_2.id,
        &part_2.title_english,
        &[],
        Config {
            preferred_groups: "Erai-raws".into(),
            ..default_config()
        },
    )
    .await;
    sqlx::query(
        "UPDATE series SET episodes = 12, season_year = 2021, end_year = 2022, \
         cumulative_prior_episodes = 11, cumulative_offset_source = 'rule', \
         cumulative_offset_season = 1, cumulative_offset_known = 1 WHERE id = ?",
    )
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    ryokan::models::metadata_cache::upsert(&state.db, series_id, part_2.id, None, &part_2)
        .await
        .unwrap();
    seed_sequel_in_caches(&state.db, &first, &part_2).await;
    for file in files {
        std::fs::write(root.path().join(&part_2.title_english).join(file), b"x").unwrap();
    }
    for episode in [1, 2, 11] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }
    (state, series_id, client, root)
}

#[tokio::test]
async fn a_held_file_of_unknown_source_brings_no_pack_after_the_singles() {
    // Trix numbers the season through (episodes 1 and 4 here) and its files
    // name no source, so the held one may be as good as the pack.
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let (state, series_id, _client, _root) = eighty_six_part_2(&[
        "[Trix] 86 (Eighty-Six) S01E12 (AV1 1080p Opus).mkv",
        "[Trix] 86 (Eighty-Six) S01E15 (AV1 1080p Opus).mkv",
    ])
    .await;
    let kept = "Episode 1: Existing file's source is not known, so it may already be a BluRay";

    // The pack alone, with nothing downloading: the file decides.
    let nyaa = nyaa_listing_with_blank_pages(&state.db, &[ERAI_PACK]).await;
    let report = search_series(&state, series_id).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert!(report.skipped.contains(&kept.to_string()), "{report:?}");
    drop(nyaa);

    let _nyaa =
        nyaa_listing_with_blank_pages(&state.db, &[ERAI_PACK, SUBSPLEASE_13, SUBSPLEASE_22]).await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [SUBSPLEASE_13.0, SUBSPLEASE_22.0],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(report.skipped, [kept]);
    unset_nyaa_base();
}

#[tokio::test]
async fn a_series_search_takes_no_pack_over_the_singles_it_sent() {
    // Episode 1 is in 720p, so the pack is a better release of it. It also
    // holds the two missing episodes, which the search has sent by then.
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let (state, series_id, _client, _root) =
        eighty_six_part_2(&["86 EIGHTY-SIX Part 2 - S01E01 (720p) [WEB].mkv"]).await;
    let without_a_single = [ERAI_PACK, SUBSPLEASE_13, SUBSPLEASE_22];
    let nyaa = nyaa_listing_with_blank_pages(&state.db, &without_a_single).await;
    let refused = "Episode 1: skipped a release that also holds episode 2, \
                   which is already downloading";

    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [SUBSPLEASE_13.0, SUBSPLEASE_22.0],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(report.skipped, [refused]);

    // The same while they download.
    let report = search_series(&state, series_id).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert_eq!(report.skipped, [refused]);
    drop(nyaa);

    // Episode 1's own release, ranked behind the pack, is taken.
    let _nyaa = nyaa_listing_with_blank_pages(
        &state.db,
        &[ERAI_PACK, SUBSPLEASE_12, SUBSPLEASE_13, SUBSPLEASE_22],
    )
    .await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [SUBSPLEASE_12.0],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn the_pack_is_taken_when_nothing_it_holds_is_downloading() {
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let (state, series_id, _client, _root) =
        eighty_six_part_2(&["86 EIGHTY-SIX Part 2 - S01E01 (720p) [WEB].mkv"]).await;
    let _nyaa = nyaa_listing_with_blank_pages(&state.db, &[ERAI_PACK, SUBSPLEASE_12]).await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [ERAI_PACK.0],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn the_sweep_takes_no_pack_over_a_single_it_sent() {
    // Episode 1's own release outranks the pack, which is all there is for
    // episode 2.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[Packers] Cover Show - 01-03 [BD 1080p]", 0x8021),
        ("[Other] Cover Show - 01 [BD 1080p].mkv", 0x8022),
    ])
    .await;
    let (state, _series_id, client, _root) = series_on_disk(
        9803,
        "Cover Show",
        &[(1, "(720p) [WEB]"), (2, "(720p) [WEB]")],
        Config {
            preferred_groups: "Other".into(),
            ..default_config()
        },
    )
    .await;
    // The second pass finds episode 1 still downloading.
    for _ in 0..2 {
        ryokan::services::upgrade::run_once(&state)
            .await
            .expect("the sweep runs");
        let added: Vec<String> = client.add_calls().into_iter().map(|(_, h)| h).collect();
        assert_eq!(
            added,
            [format!("{:040x}", 0x8022)],
            "{}",
            dump_logs(&state.db).await
        );
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn the_sweep_takes_no_single_after_a_file_that_holds_its_episode() {
    // Only the file of two has episode 1. Episode 2's own release outranks
    // it, and is taken only when the client did not take the file.
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let _nyaa = nyaa_listing(&[
        ("[Pairs] Cover Show - 01-02 [BD 1080p].mkv", 0x8041),
        ("[Other] Cover Show - 02 [BD 1080p].mkv", 0x8042),
        ("[Other] Cover Show - 03 [BD 1080p].mkv", 0x8043),
    ])
    .await;
    for (refused, expected) in [(false, [0x8041, 0x8043]), (true, [0x8042, 0x8043])] {
        let (state, series_id, client, _root) = series_on_disk(
            9805,
            "Cover Show",
            &[
                (1, "(720p) [WEB]"),
                (2, "(720p) [WEB]"),
                (3, "(720p) [WEB]"),
            ],
            Config {
                preferred_groups: "Other".into(),
                ..default_config()
            },
        )
        .await;
        if refused {
            client.refuse(&format!("{:040x}", 0x8041), "Fails.");
        }
        ryokan::services::upgrade::run_once(&state)
            .await
            .expect("the sweep runs");
        let added: Vec<String> = client.add_calls().into_iter().map(|(_, h)| h).collect();
        assert_eq!(
            added,
            expected.map(|n| format!("{n:040x}")),
            "refused: {refused}\n{}",
            dump_logs(&state.db).await
        );
        // Each episode is on its way once.
        let history: Vec<(i32, i64)> = sqlx::query_as(
            "SELECT episode_number, COUNT(*) FROM episode_grab_history WHERE series_id = ? \
             GROUP BY episode_number ORDER BY episode_number",
        )
        .bind(series_id)
        .fetch_all(&state.db)
        .await
        .unwrap();
        let grabbed: &[(i32, i64)] = if refused {
            &[(2, 1), (3, 1)]
        } else {
            &[(1, 1), (2, 1), (3, 1)]
        };
        assert_eq!(history, grabbed, "refused: {refused}");
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn a_missing_episode_takes_a_file_that_also_holds_a_sent_one() {
    // Nothing else has episode 2. An upgrade can wait, a missing episode is
    // worth downloading its neighbor twice.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[Other] Span Show - 01 [BD 1080p].mkv", 0x8031),
        ("[Pairs] Span Show - 01-02 [BD 1080p].mkv", 0x8032),
    ])
    .await;
    let (state, series_id, _client, _root) = series_on_disk(
        9804,
        "Span Show",
        &[(3, "(1080p) [BD Remux]")],
        Config {
            preferred_groups: "Other".into(),
            ..default_config()
        },
    )
    .await;
    for episode in [1, 2] {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [
            "[Other] Span Show - 01 [BD 1080p].mkv",
            "[Pairs] Span Show - 01-02 [BD 1080p].mkv",
        ],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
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
    // The film is on disk, pinned, unmonitored, with upgrades off. "Nothing
    // monitored" doesn't mean "search the whole entry": a 720p WEB-DL must not
    // replace the pinned BluRay.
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
    // Missing targets are monitored, aired, not on disk and not downloading:
    // episode 2 (downloading) and episode 4 (a week from airing) are not
    // searched.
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
    // The Missing row lists episode 3 alone (1 is on disk, 2 is downloading, 4
    // has not aired), and its search takes only that, no upgrade targets.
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
    // The cutoff row lists episode 1 alone, and its search doesn't take the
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
    // `- 01-02 (...).mkv` is one file holding both episodes, so episode 2 is
    // covered and the same file is not sent to the client again.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Grp] Twin Show - 01-02 (WEB-DL 1080p).mkv", 0x8051)]).await;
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
    /// What `list_scoped` answers.
    listed: StdMutex<Vec<DownloadItem>>,
}

impl RoutedClient {
    fn new(protocol: &'static str, answers: Option<&'static str>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            protocol,
            answers,
            adds: StdMutex::new(Vec::new()),
            listed: StdMutex::new(Vec::new()),
        })
    }
    fn adds(&self) -> Vec<String> {
        self.adds.lock().unwrap().clone()
    }
}

#[async_trait]
impl ryokan::test_support::FakeClient for RoutedClient {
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
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(self.listed.lock().unwrap().clone())
    }
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        ryokan::test_support::FakeClient::list_scoped(self).await
    }
    fn protocol(&self) -> &'static str {
        self.protocol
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
    // Client 1 is the torrent default; the Nyaa card names client 2. Every
    // automatic grab goes to 2, as the interactive one does.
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

/// The Nyaa card names client 2, which is turned off. Nothing goes to the
/// default instead: the client was picked for these releases, and the one in
/// its place can be the wrong machine. The answer says why.
#[tokio::test]
async fn a_grab_waits_while_the_nyaa_cards_client_is_turned_off() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[Grp] Pin Off - 03 (1080p) [WEB].mkv", 0x8063),
        ("[Grp] Pin Off (01-12) [BD 1080p]", 0x8064),
    ])
    .await;
    let state = build_state().await;
    let series_id = seed_series_with_cache(&state, 9812, "Pin Off").await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    for sql in [
        "INSERT INTO download_clients (id, name, kind, url, enabled, is_default) VALUES \
         (1, 'Main', 'qbittorrent', 'http://main', 1, 1), \
         (2, 'Seedbox', 'qbittorrent', 'http://seedbox', 0, 0)",
        "UPDATE config SET nyaa_download_client_id = 2 WHERE id = 1",
    ] {
        sqlx::query(sql).execute(&state.db).await.unwrap();
    }
    let main = RoutedClient::new("torrent", None);
    install_clients(&state, &[(1, main.clone())], Some(1), None).await;
    let refused = "Download client turned off: releases from Nyaa go only to Seedbox.";
    let episode = || {
        auto_search_episode(
            axum::extract::State(state.clone()),
            axum::extract::Path((series_id, 3)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
    };
    let batch = || {
        ryokan::handlers::library::search::search_batch_releases(
            axum::extract::State(state.clone()),
            axum::extract::Path(series_id),
            axum::extract::Query(AutoSearchQuery::default()),
        )
    };

    // Nyaa is the only source, so neither search starts.
    let (_, why) = episode().await.map(|_| ()).unwrap_err();
    assert!(why.starts_with(refused), "{why}");
    let (_, why) = batch().await.map(|_| ()).unwrap_err();
    assert!(why.starts_with(refused), "{why}");

    // With an indexer that has a client, the search runs and Nyaa's release
    // is passed over.
    ryokan::models::indexers::insert(
        &state.db,
        ryokan::models::indexers::IndexerForm {
            name: "Tracker",
            kind: ryokan::models::indexers::KIND_TORZNAB,
            url: "http://127.0.0.1:9/api",
            api_key: "key",
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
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
    let axum::response::Json(report) = episode().await.expect("the search runs");
    let report = serde_json::to_string(&report).unwrap();
    assert!(report.contains(refused), "{report}");
    let (_, why) = batch().await.map(|_| ()).unwrap_err();
    assert!(why.starts_with(refused), "{why}");

    assert_eq!(main.adds(), Vec::<String>::new());
    let grabs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(grabs, 0);
    unset_nyaa_base();
}

// ── The batch button on a later part of a season ─────────────────────

/// One AniList entry of a chain, and where TVDB keeps it: the season, and
/// how many of its episodes come before the entry.
struct Part {
    id: i64,
    romaji: &'static str,
    english: &'static str,
    episodes: i32,
    year: i32,
    season: (i32, i32),
}

const fn part(
    id: i64,
    romaji: &'static str,
    english: &'static str,
    episodes: i32,
    year: i32,
    season: (i32, i32),
) -> Part {
    Part {
        id,
        romaji,
        english,
        episodes,
        year,
        season,
    }
}

const TITAN: [Part; 4] = [
    part(
        16498,
        "Shingeki no Kyojin",
        "Attack on Titan",
        25,
        2013,
        (1, 0),
    ),
    part(
        20958,
        "Shingeki no Kyojin Season 2",
        "Attack on Titan Season 2",
        12,
        2017,
        (2, 0),
    ),
    part(
        99147,
        "Shingeki no Kyojin Season 3",
        "Attack on Titan Season 3",
        12,
        2018,
        (3, 0),
    ),
    part(
        104578,
        "Shingeki no Kyojin Season 3 Part 2",
        "Attack on Titan Season 3 Part 2",
        10,
        2019,
        (3, 12),
    ),
];

const SLIME: [Part; 3] = [
    part(
        101280,
        "Tensei Shitara Slime Datta Ken",
        "That Time I Got Reincarnated as a Slime",
        24,
        2018,
        (1, 0),
    ),
    part(
        108511,
        "Tensei Shitara Slime Datta Ken 2nd Season",
        "That Time I Got Reincarnated as a Slime Season 2",
        12,
        2021,
        (2, 0),
    ),
    part(
        116742,
        "Tensei Shitara Slime Datta Ken 2nd Season Part 2",
        "That Time I Got Reincarnated as a Slime Season 2 Part 2",
        12,
        2021,
        (2, 12),
    ),
];

const MUSHOKU: [Part; 4] = [
    part(
        108465,
        "Mushoku Tensei: Isekai Ittara Honki Dasu",
        "Mushoku Tensei: Jobless Reincarnation",
        11,
        2021,
        (1, 0),
    ),
    part(
        127720,
        "Mushoku Tensei: Isekai Ittara Honki Dasu Part 2",
        "Mushoku Tensei: Jobless Reincarnation Cour 2",
        12,
        2021,
        (1, 11),
    ),
    part(
        146065,
        "Mushoku Tensei II: Isekai Ittara Honki Dasu",
        "Mushoku Tensei: Jobless Reincarnation Season 2",
        12,
        2023,
        (2, 0),
    ),
    part(
        166873,
        "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
        "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
        12,
        2024,
        (2, 12),
    ),
];

/// The entry `chain[at]` in the library with nothing on disk, and the whole
/// chain in the caches, as a finished refresh leaves them.
async fn part_in_library(state: &AppState, chain: &[Part], at: usize) -> i64 {
    use ryokan::models::{local_metadata, metadata_cache};
    use ryokan::services::anilist::RelatedEntry;
    let related = |entry: &Part, relation: &str| RelatedEntry {
        id: entry.id,
        id_mal: None,
        title_romaji: entry.romaji.into(),
        title_english: entry.english.into(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: String::new(),
        episodes: Some(entry.episodes),
        relation_type: relation.into(),
        season_year: Some(entry.year),
        media_type: "ANIME".into(),
    };
    let own = &chain[at];
    let series_id = ryokan::test_support::seed_series(&state.db, own.id, own.romaji).await;
    let before: i32 = chain[..at].iter().map(|entry| entry.episodes).sum();
    sqlx::query(
        "UPDATE series SET title_romaji = ?, title_english = ?, format = 'TV', \
         status = 'FINISHED', episodes = ?, season_year = ?, end_year = ?, \
         cumulative_prior_episodes = ?, cumulative_offset_source = 'walk', \
         cumulative_offset_season = ?, cumulative_offset_season_prior = ? WHERE id = ?",
    )
    .bind(own.romaji)
    .bind(own.english)
    .bind(own.episodes)
    .bind(own.year)
    .bind(own.year)
    .bind(before)
    .bind(own.season.0)
    .bind(own.season.1)
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    for (n, entry) in chain.iter().enumerate() {
        let mut detail = detail_for(entry.id, entry.romaji);
        detail.title_english = entry.english.into();
        detail.title_native = String::new();
        detail.episodes = Some(entry.episodes);
        detail.season_year = Some(entry.year);
        detail.end_year = Some(entry.year);
        if n > 0 {
            detail.relations.push(related(&chain[n - 1], "PREQUEL"));
        }
        if let Some(next) = chain.get(n + 1) {
            detail.relations.push(related(next, "SEQUEL"));
        }
        if n == at {
            metadata_cache::upsert(&state.db, series_id, entry.id, None, &detail)
                .await
                .unwrap();
        }
        metadata_cache::upsert_provider(&state.db, entry.id, None, &detail)
            .await
            .unwrap();
        local_metadata::replace_relations_for_provider(&state.db, entry.id, &detail)
            .await
            .unwrap();
    }
    let placements: Vec<_> = chain
        .iter()
        .map(|entry| (entry.id, 1, entry.season.0, Some(entry.season.1)))
        .collect();
    ryokan::services::anibridge::seed_tvdb_placements_for_tests(&placements).await;
    series_id
}

/// A pack Nyaa lists. `files` is what its `.torrent` says, `None` for a
/// link that answers 404.
struct Pack {
    title: &'static str,
    seeders: i32,
    files: Option<Vec<String>>,
}

/// `{before}{number}{after}` for each number, two digits.
fn numbered(before: &str, numbers: std::ops::RangeInclusive<i32>, after: &str) -> Vec<String> {
    numbers.map(|n| format!("{before}{n:02}{after}")).collect()
}

/// What the batch button did.
struct Pressed {
    /// The toast of a search that grabbed nothing.
    refused: Option<String>,
    /// The packs grabbed, by their place in the list.
    grabbed: Vec<usize>,
    /// The packs whose `.torrent` was asked for.
    read: Vec<usize>,
}

/// Press "Search batch" for the entry `chain[at]` while Nyaa lists `packs`.
async fn press_search_batch(chain: &[Part], at: usize, packs: &[Pack]) -> Pressed {
    let state = build_state().await;
    let series_id = part_in_library(&state, chain, at).await;
    press_search_batch_for(&state, series_id, packs).await
}

/// Nyaa listing `packs`, each link answering with its file list. The packs'
/// info hashes count up from the number returned.
async fn nyaa_with_packs(packs: &[Pack]) -> (MockServer, u64) {
    // File lists are kept by hash for the whole process: no two packs share one.
    static PACKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0xf363_0000);
    let first = PACKS.fetch_add(packs.len() as u64, std::sync::atomic::Ordering::Relaxed);
    let server = MockServer::start().await;
    let mut items = String::new();
    for (view, pack) in (first..).zip(packs) {
        items.push_str(
            &nyaa_row(
                &format!("{view:040x}"),
                view,
                pack.title,
                "20.0 GiB",
                pack.seeders,
            )
            .replace(
                "https://nyaa.si/download",
                &format!("{}/download", server.uri()),
            ),
        );
        let Some(files) = &pack.files else { continue };
        let files: String = files
            .iter()
            .map(|file| format!("d6:lengthi5e4:pathl{}:{file}ee", file.len()))
            .collect();
        let torrent = format!(
            "d8:announce9:http://t/4:infod5:filesl{files}e4:name4:pack12:piece lengthi16384e6:pieces0:ee"
        );
        Mock::given(method("GET"))
            .and(path(format!("/download/{view}.torrent")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&items)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    set_provider_bases(&server.uri());
    (server, first)
}

/// What a search did with the packs of [`nyaa_with_packs`], which this ends.
async fn pressed(
    state: &AppState,
    (server, first): (MockServer, u64),
    packs: &[Pack],
    refused: Option<String>,
) -> Pressed {
    let hashes: Vec<String> = sqlx::query_scalar("SELECT hash FROM grabbed_torrents")
        .fetch_all(&state.db)
        .await
        .unwrap();
    let asked = server.received_requests().await.unwrap();
    let places = |found: &dyn Fn(usize) -> bool| (0..packs.len()).filter(|n| found(*n)).collect();
    unset_nyaa_base();
    unset_provider_bases();
    Pressed {
        refused,
        grabbed: places(&|n| hashes.contains(&format!("{:040x}", first + n as u64))),
        read: places(&|n| {
            let route = format!("/download/{}.torrent", first + n as u64);
            asked.iter().any(|request| request.url.path() == route)
        }),
    }
}

async fn press_search_batch_for(state: &AppState, series_id: i64, packs: &[Pack]) -> Pressed {
    let nyaa = nyaa_with_packs(packs).await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    install_clients(
        state,
        &[(1, RoutedClient::new("torrent", None))],
        Some(1),
        None,
    )
    .await;
    let refused = ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .err()
    .map(|(_, message)| message);
    pressed(state, nyaa, packs, refused).await
}

/// The two searches that look for better files than the ones on disk.
#[derive(Clone, Copy, Debug)]
enum OverFiles {
    /// The daily upgrade search.
    Sweep,
    /// The series page's search.
    Series,
}

impl OverFiles {
    /// Run it with `episode` alone on disk and monitored, in a 720p WEB file.
    async fn run(self, state: &AppState, series_id: i64, episode: i32, cfg: Config) {
        let root = tempfile::tempdir().unwrap();
        let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
        let dir = root.path().join(&folder);
        std::fs::create_dir_all(&dir).unwrap();
        let name = format!("{folder} - {episode:02} (720p) [WEB].mkv");
        std::fs::write(dir.join(name), b"x").unwrap();
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
        let cfg = Config {
            media_root: root.path().to_string_lossy().into_owned(),
            cutoff_source: "bluray".into(),
            cutoff_resolution: "1080".into(),
            ..cfg
        };
        ryokan::models::config::save_config(&state.db, &cfg)
            .await
            .unwrap();
        match self {
            Self::Sweep => {
                ryokan::services::upgrade::run_once(state)
                    .await
                    .expect("the sweep runs");
            }
            Self::Series => {
                search_series(state, series_id).await;
            }
        }
    }
}

/// The first part's 12 episodes, named by the season alone.
fn the_first_part() -> Pack {
    Pack {
        title: "[Group] Attack on Titan S03 (1080p BluRay HEVC FLAC 2.0)",
        seeders: 900,
        files: Some(numbered("Attack on Titan - S03E", 1..=12, ".mkv")),
    }
}

/// All 22 episodes of TVDB's season 3.
fn the_whole_season() -> Pack {
    Pack {
        title: "[GapMoe] Attack on Titan (2013) S03 (1080p BluRay HEVC Dual-Audio FLAC 2.0)",
        seeders: 3,
        files: Some(numbered(
            "Attack.on.Titan.S03E",
            1..=22,
            ".1080p.BluRay.x265.FLAC.2.0-GapMoe.mkv",
        )),
    }
}

#[tokio::test]
async fn the_batch_button_leaves_a_first_parts_pack_for_the_second_part() {
    // TVDB and the groups keep both parts in one season, so the season
    // alone, or "Part 1" beside it, was enough for the title gate.
    let _gate = ENV_LOCK.lock().await;
    let vodes = Pack {
        title: "[Vodes] Tensei Shitara Slime Datta Ken S2 Part 1 [BD 1080p HEVC 10bit FLAC]",
        seeders: 40,
        files: Some(numbered(
            "Tensei Shitara Slime Datta Ken S02E",
            1..=12,
            ".mkv",
        )),
    };
    // The first says its part. Only the files tell the second apart.
    for (chain, pack, says_its_part) in [
        (&SLIME[..], vodes, true),
        (&TITAN[..], the_first_part(), false),
    ] {
        let title = pack.title;
        let pressed = press_search_batch(chain, chain.len() - 1, &[pack]).await;
        assert_eq!(pressed.grabbed, Vec::<usize>::new(), "{title}");
        let refused = if says_its_part {
            format!(
                "1 batch release(s) named the series but fit another entry of it better, for \
                 example \"{title}\" (looks like Tensei Shitara Slime Datta Ken 2nd Season)."
            )
        } else {
            format!(
                "1 batch release(s) could be another part of the season, for example \
                 \"{title}\" (its files don't hold this series' episodes). Interactive search \
                 still lists them."
            )
        };
        assert_eq!(pressed.refused, Some(refused));
    }
}

#[tokio::test]
async fn the_batch_button_goes_on_to_the_pack_that_holds_the_second_part() {
    let _gate = ENV_LOCK.lock().await;
    let packs = [the_first_part(), the_whole_season()];
    let pressed = press_search_batch(&TITAN, 3, &packs).await;
    assert_eq!(pressed.refused, None);
    assert_eq!(pressed.read, [0, 1], "the first part ranks first");
    assert_eq!(pressed.grabbed, [1]);
}

/// With both parts in the library the season's pack is the first one's, and
/// only when its files are both parts' episodes.
#[tokio::test]
async fn the_batch_button_takes_a_pack_of_both_parts_for_the_first() {
    let _gate = ENV_LOCK.lock().await;
    for (at, grabbed) in [(2, vec![1]), (3, vec![])] {
        let state = build_state().await;
        let mut ids = [0; 4];
        for part in [3, 2] {
            ids[part] = part_in_library(&state, &TITAN, part).await;
        }
        let packs = [the_first_part(), the_whole_season()];
        let pressed = press_search_batch_for(&state, ids[at], &packs).await;
        assert_eq!(pressed.grabbed, grabbed, "{at}: {:?}", pressed.refused);
    }
}

/// MiniMTBB's third season, numbered through the show: `38` to `49` are the
/// first part's, `50` to `59` the second's.
fn numbered_through_the_show(numbers: std::ops::RangeInclusive<i32>) -> Pack {
    Pack {
        title: "[MiniMTBB] Shingeki no Kyojin S3 (BD 1080p) | Attack on Titan S3",
        seeders: 40,
        files: Some(numbered(
            "[MiniMTBB] Shingeki no Kyojin - ",
            numbers,
            " (BD 1080p).mkv",
        )),
    }
}

#[tokio::test]
async fn the_batch_button_takes_a_season_numbered_through_the_show() {
    let _gate = ENV_LOCK.lock().await;
    let pressed = press_search_batch(&TITAN, 3, &[numbered_through_the_show(38..=59)]).await;
    assert_eq!(pressed.refused, None);
    assert_eq!(pressed.read, [0]);
    assert_eq!(pressed.grabbed, [0]);
    // The first part alone, one episode short, and a run the import reads
    // the first part's `01` to `10` of as the second's own.
    for numbers in [38..=49, 38..=58, 1..=59] {
        let pack = numbered_through_the_show(numbers.clone());
        let pressed = press_search_batch(&TITAN, 3, &[pack]).await;
        assert_eq!(pressed.grabbed, Vec::<usize>::new(), "{numbers:?}");
        let refused = pressed.refused.expect("nothing was grabbed");
        assert!(
            refused.contains("(its files don't hold this series' episodes)"),
            "{numbers:?}: {refused}"
        );
    }
}

#[tokio::test]
async fn the_batch_button_leaves_a_season_pack_whose_files_nobody_can_list() {
    let _gate = ENV_LOCK.lock().await;
    let packs = [Pack {
        files: None,
        ..the_whole_season()
    }];
    let pressed = press_search_batch(&TITAN, 3, &packs).await;
    assert_eq!(pressed.grabbed, Vec::<usize>::new());
    let message = pressed.refused.expect("nothing was grabbed");
    assert!(
        message.contains("(its file list can't be read)"),
        "{message}"
    );
}

#[tokio::test]
async fn the_batch_button_reads_no_files_where_the_name_is_enough() {
    let _gate = ENV_LOCK.lock().await;
    for (chain, at, title) in [
        // It names the part.
        (
            &TITAN[..],
            3,
            "[Erai-raws] Shingeki no Kyojin Season 3 Part 2 - 01 ~ 10 [1080p][BATCH][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
        ),
        // Its range runs past the first part.
        (
            &SLIME[..],
            2,
            "[Group] Tensei Shitara Slime Datta Ken S2 (01-24) [BD 1080p]",
        ),
        // The season starts with this entry, and the sequel's files are
        // the import's to sort.
        (
            &MUSHOKU[..],
            2,
            "[SubsPlease] Mushoku Tensei S2 (01-24) (1080p) [Batch]",
        ),
        (
            &TITAN[..],
            2,
            "[GapMoe] Attack on Titan (2013) S03 (1080p BluRay HEVC Dual-Audio FLAC 2.0)",
        ),
    ] {
        let packs = [Pack {
            title,
            seeders: 40,
            files: None,
        }];
        let pressed = press_search_batch(chain, at, &packs).await;
        assert_eq!(pressed.refused, None, "{title}");
        assert_eq!(pressed.grabbed, [0], "{title}");
        assert_eq!(pressed.read, Vec::<usize>::new(), "{title}");
    }
}

#[tokio::test]
async fn the_batch_button_does_not_ask_what_a_films_pack_holds() {
    // The second film of three is no later part of a season.
    let _gate = ENV_LOCK.lock().await;
    let state = build_state().await;
    let title = "Kizumonogatari Part 2: Nekketsu";
    let series_id = seed_series_with_cache(&state, 21399, title).await;
    let mut detail = detail_for(21399, title);
    detail.format = "MOVIE".into();
    detail.episodes = Some(1);
    ryokan::models::metadata_cache::upsert(&state.db, series_id, 21399, None, &detail)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', episodes = 1, \
         alternate_titles = 'Kizumonogatari' WHERE id = ?",
    )
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    let packs = [Pack {
        title: "[DB] Kizumonogatari (Complete Movie Pack) [10bit BD1080p][HEVC-x265]",
        seeders: 40,
        files: None,
    }];
    let pressed = press_search_batch_for(&state, series_id, &packs).await;
    assert_eq!(pressed.refused, None);
    assert_eq!(pressed.grabbed, [0]);
}

/// Groups count a first part's twelve as `00-12` or `01-13` with a prologue
/// or a recap. The episode 0 is left out, so the name alone gives the first
/// to the first part. No entry has thirteen: only its files tell the second.
#[tokio::test]
async fn the_batch_button_reads_a_first_parts_range_that_is_one_off() {
    let _gate = ENV_LOCK.lock().await;
    let show = "Tensei Shitara Slime Datta Ken";
    for (title, numbers, read) in [
        (
            "[Group] Tensei Shitara Slime Datta Ken S2 (00-12) [BD 1080p]",
            0..=12,
            vec![],
        ),
        (
            "[Group] Tensei Shitara Slime Datta Ken S2 (01-13) [BD 1080p]",
            1..=13,
            vec![0],
        ),
    ] {
        let packs = [Pack {
            title,
            seeders: 40,
            files: Some(numbered(&format!("{show} S02E"), numbers, ".mkv")),
        }];
        let pressed = press_search_batch(&SLIME, 2, &packs).await;
        assert_eq!(pressed.grabbed, Vec::<usize>::new(), "{title}");
        assert_eq!(pressed.read, read, "{title}");
    }
    // It names the second part.
    let packs = [Pack {
        title: "[Group] Tensei Shitara Slime Datta Ken S2 Part 2 (00-12) [BD 1080p]",
        seeders: 40,
        files: None,
    }];
    let pressed = press_search_batch(&SLIME, 2, &packs).await;
    assert_eq!(pressed.grabbed, [0], "{:?}", pressed.refused);
    assert_eq!(pressed.read, Vec::<usize>::new());
}

/// Both searches took the first part's pack over the second part's files.
#[tokio::test]
async fn a_search_over_files_leaves_a_first_parts_pack_for_the_second_part() {
    let _gate = ENV_LOCK.lock().await;
    let first_part = |title| Pack {
        title,
        seeders: 900,
        files: Some(numbered(
            "Tensei Shitara Slime Datta Ken S02E",
            1..=12,
            ".mkv",
        )),
    };
    let second_part = Pack {
        title: "[Group] Tensei Shitara Slime Datta Ken S2 Part 2 (01-12) [BD 1080p]",
        seeders: 3,
        files: None,
    };
    let packs = [
        first_part("[Group] Tensei Shitara Slime Datta Ken S2 Part 1 (01-12) [BD 1080p]"),
        first_part("[Group] Tensei Shitara Slime Datta Ken S2 (00-12) [BD 1080p]"),
        // Only its files tell this one apart.
        first_part("[Group] Tensei Shitara Slime Datta Ken S2 (01-13) [BD 1080p]"),
        second_part,
    ];
    for search in [OverFiles::Sweep, OverFiles::Series] {
        for (packs, grabbed) in [(&packs[..3], vec![]), (&packs[..], vec![3])] {
            let state = build_state().await;
            let series_id = part_in_library(&state, &SLIME, 2).await;
            install_recording_default_torrent_client(&state).await;
            let nyaa = nyaa_with_packs(packs).await;
            search.run(&state, series_id, 1, default_config()).await;
            let logs = dump_logs(&state.db).await;
            let pressed = pressed(&state, nyaa, packs, None).await;
            assert_eq!(pressed.grabbed, grabbed, "{search:?}\n{logs}");
            assert!(pressed.read.contains(&2), "{search:?}\n{logs}");
        }
    }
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
    usenet_only_fixture_serving(anilist_id, show, newznab_feed(title), nyaa_rows).await
}

/// [`usenet_only_fixture`] with the indexer's whole answer.
async fn usenet_only_fixture_serving(
    anilist_id: i64,
    show: &str,
    feed: String,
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
        .respond_with(ResponseTemplate::new(200).set_body_string(feed))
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
            whole_torrents: false,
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
    // Only SABnzbd is configured. The search is not refused for lack of a
    // torrent default, since the result goes to SABnzbd. Nyaa's torrent of the
    // same episode can't be sent anywhere and is passed over.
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
async fn a_usenet_mirror_of_a_torrent_is_grabbed_as_its_nzb() {
    // AnimeTosho's items name the torrent they mirror: its hash, its magnet
    // and, on one of its two addresses, its `.torrent` before the NZB. A
    // title with a subtitle used to take the narrowing add, which kept the
    // torrent's hash as the grab's id, and a plain one sent the magnet.
    let _gate = ENV_LOCK.lock().await;
    const HASH: &str = "bff4afebcd50c21949ed6a06323d2120c649bd82";
    let torrent = r#"<enclosure url="https://usenet.test/1.torrent" type="application/x-bittorrent" length="0"/>
  <enclosure url"#;
    let mut anilist_id = 9813;
    for show in ["Mirror Show: Second Journey", "Mirror Show"] {
        for torrent_first in [true, false] {
            let title = format!("[Grp] {} - 03 (WEB-DL 1080p).mkv", show.replace(':', ""));
            let mut feed = newznab_feed(&title).replace(
                "</item>",
                &format!(
                    r#"<torznab:attr name="infohash" value="{HASH}"/>
  <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:{HASH}"/>
</item>"#
                ),
            );
            if torrent_first {
                feed = feed.replace("<enclosure url", torrent);
            }
            let (_nyaa, _usenet, state, series_id, sab) =
                usenet_only_fixture_serving(anilist_id, show, feed, &[]).await;
            anilist_id += 1;

            let axum::response::Json(report) = auto_search_episode(
                axum::extract::State(state.clone()),
                axum::extract::Path((series_id, 3)),
                axum::extract::Query(AutoSearchQuery::default()),
            )
            .await
            .expect("search");

            assert_eq!(
                grabbed_titles(&report),
                [title.as_str()],
                "{report:?}\n{}",
                dump_logs(&state.db).await
            );
            assert_eq!(
                sab.adds(),
                ["https://usenet.test/nzb/1.nzb"],
                "{show} torrent_first={torrent_first}"
            );
            let hash: String = sqlx::query_scalar("SELECT hash FROM grabbed_torrents")
                .fetch_one(&state.db)
                .await
                .unwrap();
            assert_eq!(
                hash, "SABnzbd_nzo_abc123",
                "{show} torrent_first={torrent_first}"
            );
            unset_nyaa_base();
        }
    }
}

/// A newznab answer listing posts of `title`: (guid, posted, usenetdate).
fn newznab_posts(title: &str, posts: &[(&str, &str, &str)]) -> String {
    let items: String = posts
        .iter()
        .map(|(guid, listed, posted)| {
            format!(
                r#"<item>
  <title>{title}</title>
  <guid>{guid}</guid>
  <pubDate>{listed}</pubDate>
  <enclosure url="https://usenet.test/nzb/{guid}.nzb" length="1468006400" type="application/x-nzb"/>
  <newznab:attr name="usenetdate" value="{posted}"/>
</item>"#
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">
<channel>{items}</channel></rss>"#
    )
}

async fn serve_usenet(indexer: &MockServer, feed: String) {
    indexer.reset().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed))
        .mount(indexer)
        .await;
}

async fn search_episode_3(
    state: &AppState,
    series_id: i64,
) -> ryokan::services::auto_search::AutoSearchReport {
    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("search");
    report
}

/// What post-processing makes of a job SABnzbd reports as failed.
async fn fail_the_download(state: &AppState) {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed', failure_reason = 'client_error' \
         WHERE state = 'pending'",
    )
    .execute(&state.db)
    .await
    .unwrap();
    sqlx::query("UPDATE episode_quality_tags SET state = 'failed'")
        .execute(&state.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_repost_replaces_a_usenet_post_that_failed() {
    // The first post's articles were taken down. The indexer lists it
    // beside the repost, same title and same size, and still does once the
    // repost has failed as well.
    let _gate = ENV_LOCK.lock().await;
    let title = "[SubsPlease] Repost Show - 03 (1080p) [C0DE0003]";
    let first = (
        "p1",
        "Sun, 20 Dec 2026 05:02:58 +0000",
        "Sun, 20 Dec 2026 05:00:00 +0000",
    );
    let repost = (
        "p2",
        "Mon, 21 Dec 2026 09:02:58 +0000",
        "Mon, 21 Dec 2026 09:00:00 +0000",
    );
    let (_nyaa, usenet, state, series_id, sab) =
        usenet_only_fixture_serving(9830, "Repost Show", newznab_posts(title, &[first]), &[]).await;

    let report = search_episode_3(&state, series_id).await;
    assert_eq!(grabbed_titles(&report), [title], "{report:?}");
    fail_the_download(&state).await;

    let report = search_episode_3(&state, series_id).await;
    assert_eq!(grabbed_titles(&report), Vec::<String>::new(), "{report:?}");

    serve_usenet(&usenet, newznab_posts(title, &[first, repost])).await;
    let report = search_episode_3(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [title],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(
        sab.adds(),
        [
            "https://usenet.test/nzb/p1.nzb",
            "https://usenet.test/nzb/p2.nzb"
        ]
    );
    fail_the_download(&state).await;

    let report = search_episode_3(&state, series_id).await;
    assert_eq!(grabbed_titles(&report), Vec::<String>::new(), "{report:?}");
    unset_nyaa_base();
}

#[tokio::test]
async fn the_torrent_of_a_failed_usenet_post_is_grabbed_before_a_worse_release() {
    // AnimeTosho posts every Nyaa release to usenet under its own title.
    let _gate = ENV_LOCK.lock().await;
    let best = "[SubsPlease] Mirrored Show - 03 (1080p) [31F231BC].mkv";
    let post = (
        "p1",
        "Sun, 20 Dec 2026 05:02:58 +0000",
        "Sun, 20 Dec 2026 05:00:00 +0000",
    );
    let (_nyaa, _usenet, state, series_id, sab) = usenet_only_fixture_serving(
        9831,
        "Mirrored Show",
        newznab_posts(best, &[post]),
        &[
            (best, 0x8301),
            (
                "[SubsPlease] Mirrored Show - 03 (720p) [35689A56].mkv",
                0x8302,
            ),
        ],
    )
    .await;
    let report = search_episode_3(&state, series_id).await;
    assert_eq!(sab.adds(), ["https://usenet.test/nzb/p1.nzb"], "{report:?}");
    fail_the_download(&state).await;

    let torrents = RoutedClient::new("torrent", None);
    install_clients(
        &state,
        &[(7, sab.clone()), (8, torrents.clone())],
        Some(8),
        Some(7),
    )
    .await;
    let report = search_episode_3(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [best],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(sab.adds().len(), 1);
    assert_eq!(torrents.adds().len(), 1);
    unset_nyaa_base();
}

#[tokio::test]
async fn an_interactive_pick_of_a_usenet_post_is_remembered_as_that_post() {
    // Both posts are listed, and the one picked goes back with the grab as
    // the page sends it.
    let _gate = ENV_LOCK.lock().await;
    let title = "[SubsPlease] Picked Show - 03 (1080p) [C0DE0003]";
    let feed = newznab_posts(
        title,
        &[
            (
                "p1",
                "Sun, 20 Dec 2026 05:02:58 +0000",
                "Sun, 20 Dec 2026 05:00:00 +0000",
            ),
            (
                "p2",
                "Mon, 21 Dec 2026 09:02:58 +0000",
                "Mon, 21 Dec 2026 09:00:00 +0000",
            ),
        ],
    );
    let (_nyaa, _usenet, state, series_id, _sab) =
        usenet_only_fixture_serving(9832, "Picked Show", feed, &[]).await;
    let listed = find_all_for_target(
        &state.db,
        &detail_for(9832, "Picked Show"),
        &default_config(),
        &SearchTarget::Episode(3),
        &[],
        &state.indexers,
    )
    .await;
    let mut posts: Vec<_> = listed.iter().map(|r| r.usenet.clone().unwrap()).collect();
    posts.sort_by_key(|post| post.posted_at);
    assert_eq!(
        posts.iter().map(|p| p.guid.as_str()).collect::<Vec<_>>(),
        ["p1", "p2"]
    );
    assert_eq!(posts[1].posted_at - posts[0].posted_at, 28 * 3600);

    let result = serde_json::to_value(
        listed
            .iter()
            .find(|r| r.usenet.as_ref().is_some_and(|p| p.guid == "p2")),
    )
    .unwrap();
    let mut body = result.clone();
    body["url"] = result["torrent"].clone();
    let _ = ryokan::handlers::library::search::grab_interactive_result(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::response::Json(body),
    )
    .await
    .expect("grab");
    let grab: i64 = sqlx::query_scalar("SELECT id FROM grabbed_torrents")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(
        ryokan::models::grabbed_torrents::usenet_post_of(&state.db, grab).await,
        Some(posts[1].clone())
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn a_usenet_batch_grab_records_the_id_sabnzbd_gave() {
    // The batch grab keeps the id SABnzbd answers with, rather than the
    // release's empty info hash (which would be marked removed 30 s later).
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
    // The film is on disk as WEB 720p under a BluRay 1080p cutoff. Its upgrade
    // target is searched as one release, not "episode 1", which no film release
    // names. The find still has to be an upgrade: a WEB 480p is not taken.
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
        usenet: None,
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
    // A SeaDex pick skips the title gate but not the episode check: a pick
    // titled `- 01` is not grabbed for episode 2 over the episode 2 on offer.
    let _gate = ENV_LOCK.lock().await;
    const PICK: &str = "[nks] Dex Show - 01 (BD 1280x720 10bit AC3) [3D832691].mkv";
    for (anilist_id, seeded) in [(9830_i64, true), (9831, false)] {
        let hash = format!("{:040x}", 0x8200 + anilist_id);
        // Seeded from its Nyaa page, or found by the search itself.
        let mut rows = vec![(
            "[Grp] Dex Show - 02 (WEB-DL 1080p).mkv",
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
            ["[Grp] Dex Show - 02 (WEB-DL 1080p).mkv"],
            "seeded={seeded} {report:?}\n{}",
            dump_logs(&state.db).await
        );
        assert_eq!(client.add_calls().len(), 1);
        unset_nyaa_base();
    }
}

#[tokio::test]
async fn an_episode_search_takes_no_pack_of_seadexs_or_an_indexers() {
    let _gate = ENV_LOCK.lock().await;
    const PACK: &str = "[Grp] Dex Show - 02-03 [BD 1080p][Batch]";
    let tracker = MockServer::start().await;
    let listed = torznab_items(&[(PACK, format!("{:040x}", 0x8210))]);
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(listed))
        .mount(&tracker)
        .await;
    for (anilist_id, curated) in [(9832, true), (9833, false)] {
        let _nyaa = nyaa_listing(&[]).await;
        let cfg = Config {
            seadex_enabled: curated,
            ..default_config()
        };
        let (state, series_id, client, _root) =
            series_on_disk(anilist_id, "Dex Show", &[], cfg).await;
        if curated {
            let hash = format!("{:040x}", 0x8211);
            let mut pick = seadex_pick(PACK, &hash);
            pick.is_batch = true;
            warm_seadex(&state.db, anilist_id, &hash, &[pick]).await;
        } else {
            add_torznab(&state, "Prowlarr", &tracker.uri()).await;
        }

        let axum::response::Json(report) = auto_search_episode(
            axum::extract::State(state.clone()),
            axum::extract::Path((series_id, 2)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await
        .expect("episode search");
        assert!(
            report.grabbed.is_empty(),
            "curated={curated} {report:?}\n{}",
            dump_logs(&state.db).await
        );
        assert!(client.add_calls().is_empty());
    }
    unset_nyaa_base();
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
    // A torznab result gets the base score (seeders, preferred resolution,
    // revision), so a `v1` doesn't tie with its `v2`.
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
            whole_torrents: false,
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
    // Prefer subs is off, so a dual-audio release gets the bonus: the series
    // searches read the saved setting.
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
    // No count, no next episode, and episode 3's slot has passed.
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
    // started", and Kitsu has three of its own. Each is read, or the series
    // reads as aired in full and is searched episode by episode (for a remake,
    // finding the older show's release).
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
    // Missing Episodes writes no row for an episode until it has aired, and the
    // row comes from an RSS pass or a view of the series. A search started
    // before either (a Seerr request made as the episode airs) still finds the
    // newly aired episode.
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
    // `Season 02/... S02E03` in the folder of a first season: the search looks
    // for episode 3, and the sweep doesn't try to upgrade the sequel's file.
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
    // "Season 2" with its files named `S02Exx`, by Sonarr or by its owner: they
    // are its own episodes, not missing ones to download again.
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
            whole_torrents: false,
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

/// Prowlarr's Nyaa ("Improve Sonarr compatibility") and AnimeBytes write
/// `S01` after a sequel's name. Search batch for the first season, by the
/// sequel's packs alone and then with one of its own beside them.
#[tokio::test]
async fn a_batch_search_takes_no_sequels_pack_an_indexer_tagged_s01() {
    const SEQUELS: [&str; 4] = [
        "[Nep_Blanc] A Certain Scientific Railgun S S01  - Toaru Kagaku no Railgun S [1080p] [x265] [10Bit] [Dual Audio] [Subbed]",
        "[MK] A Certain Scientific Railgun S S01 [BD 1080p][Hi10][Dual Audio]",
        "[UQW] Toaru Kagaku no Railgun T S01 [BDRip 1080p AVC-YUV420P10 FLAC]",
        "[Erai-raws] Toaru Kagaku no Railgun T S01  - 01 ~ 25 [1080p][BATCH][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
    ];
    const OWN: &str = "[Exiled-Destiny] A Certain Scientific Railgun S01 [Dual Audio]";
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[]).await;

    for own in [None, Some(OWN)] {
        let titles: Vec<(&str, String)> = SEQUELS
            .into_iter()
            .chain(own)
            .zip(0x2240..)
            .map(|(title, n)| (title, format!("{n:040x}")))
            .collect();
        let tracker = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(ResponseTemplate::new(200).set_body_string(torznab_items(&titles)))
            .mount(&tracker)
            .await;

        let entry = |id: i64, romaji: &str, english: &str, episodes: i32, year: i32| {
            let mut d = detail_for(id, romaji);
            d.title_english = english.into();
            d.episodes = Some(episodes);
            d.season_year = Some(year);
            d.end_year = Some(year);
            d
        };
        let first = entry(
            6213,
            "Toaru Kagaku no Railgun",
            "A Certain Scientific Railgun",
            24,
            2009,
        );
        let railgun_s = entry(
            16049,
            "Toaru Kagaku no Railgun S",
            "A Certain Scientific Railgun S",
            24,
            2013,
        );
        let railgun_t = entry(
            104462,
            "Toaru Kagaku no Railgun T",
            "A Certain Scientific Railgun T",
            25,
            2020,
        );
        let state = build_state().await;
        let series_id =
            ryokan::test_support::seed_series(&state.db, first.id, &first.title_romaji).await;
        ryokan::models::metadata_cache::upsert(&state.db, series_id, first.id, None, &first)
            .await
            .unwrap();
        seed_relatives_in_caches(
            &state.db,
            &first,
            &[(&railgun_s, "SEQUEL"), (&railgun_t, "SEQUEL")],
        )
        .await;
        ryokan::models::config::save_config(&state.db, &default_config())
            .await
            .unwrap();
        add_torznab(&state, "Prowlarr", &tracker.uri()).await;
        let client = install_recording_default_torrent_client(&state).await;

        let searched = ryokan::handlers::library::search::search_batch_releases(
            axum::extract::State(state.clone()),
            axum::extract::Path(series_id),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await;
        match own {
            None => {
                let (status, message) = searched.expect_err("only the sequels' packs");
                assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{message}");
                assert!(client.add_calls().is_empty());
            }
            Some(own) => {
                let axum::response::Json(report) = searched.expect("its own pack");
                let grabbed: Vec<&str> = report
                    .grabbed
                    .iter()
                    .map(|g| g.release_title.as_str())
                    .collect();
                assert_eq!(grabbed, [own], "{report:?}");
                assert_eq!(client.add_calls().len(), 1);
            }
        }
    }
    unset_nyaa_base();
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
    // With Nyaa off and Prowlarr not answering, the search reports the failure,
    // not "no matching release found".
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
    // A season the Sonarr shim's fan-out added has no offset yet. The series
    // search looks it up first, so one episode's button finds the
    // absolute-numbered release.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[(
        "[SubsPlease] Jujutsu Kaisen - 55 (1080p) [95E735A7].mkv",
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
        axum::extract::Path((series_id, 8)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(
        grabbed_titles(&report),
        ["[SubsPlease] Jujutsu Kaisen - 55 (1080p) [95E735A7].mkv"],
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
    // The upgrade sweep, Wanted's search and RSS each go by what they read
    // before searching, so two could take an upgrade of one episode. Here RSS
    // has sent its release of episode 2 and its client hasn't answered yet: the
    // row is there, with no episode list.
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
                usenet_post: None,
                hash: &other_hash,
                torrent_name: "[RSS] Race Show - 02 [BD 1080p].mkv",
                series_id,
                is_batch: false,
                download_client_id: Some(1),
                source_url: "magnet:",
                chosen_by: ryokan::models::grabbed_torrents::ChosenBy::Person,
                indexer_id: None,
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

/// Nothing could record the download, so it is not begun.
#[tokio::test]
async fn a_release_chosen_for_a_series_removed_meanwhile_is_not_sent() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Grp] Gone Show - 02 [BD 1080p].mkv", 0x8821)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9886, "Gone Show", &[(2, "(720p) [WEB]")], default_config()).await;
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 2, true)
        .await
        .unwrap();
    // The removal comes between the choice, which is logged, and the grab.
    sqlx::query(
        "CREATE TRIGGER removed AFTER INSERT ON logs WHEN NEW.message LIKE '%: upgrading (%' \
         BEGIN DELETE FROM series; END",
    )
    .execute(&state.db)
    .await
    .unwrap();

    let report = search_series(&state, series_id).await;

    assert!(
        report.cancelled && report.grabbed.is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert!(client.add_calls().is_empty());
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

#[tokio::test]
async fn a_sequel_named_only_by_a_note_replaces_no_first_season_episode() {
    // Erai-raws names the second season `(Zoku-hen)`, "sequel", a word none
    // of AniList's names hold, and numbers it from 1 as the first season is.
    const SEQUEL: &str = "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 02 [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]";
    const OWN: &str = "[SubsPlease] Houkago Shounen Hanako-kun - 02 (1080p) [2CA9D193].mkv";
    let _gate = ENV_LOCK.lock().await;
    let only_the_sequel = nyaa_listing(&[(SEQUEL, 0x8821)]).await;
    let (state, series_id, client, _root) = series_on_disk(
        159074,
        "Houkago Shounen Hanako-kun",
        &[(2, "(720p) [WEB]")],
        default_config(),
    )
    .await;
    let mut sequel = detail_for(170893, "Houkago Shounen Hanako-kun 2");
    sequel.title_english = "After-school Hanako-kun Season 2".into();
    seed_sequel_in_caches(
        &state.db,
        &detail_for(159074, "Houkago Shounen Hanako-kun"),
        &sequel,
    )
    .await;

    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(
        summary.upgrades_grabbed,
        0,
        "{}",
        dump_logs(&state.db).await
    );
    let report = search_series(&state, series_id).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert!(client.add_calls().is_empty());
    drop(only_the_sequel);

    // The first season's own release is still an upgrade.
    let _both = nyaa_listing(&[(SEQUEL, 0x8821), (OWN, 0x8822)]).await;
    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(
        summary.upgrades_grabbed,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    let calls = client.add_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, format!("{:040x}", 0x8822));
    unset_nyaa_base();
}

#[tokio::test]
async fn a_2160p_release_ranked_first_does_not_hide_the_upgrade_behind_it() {
    // [GroupA] is the preferred group, so its 2160p release scores best. Neither
    // the series search nor the sweep takes it over the 720p file, and both
    // go on to the BluRay the cutoff asks for.
    const UHD: &str = "[GroupA] Ceiling Show - 02 [WEB-DL 2160p].mkv";
    const BD: &str = "[GroupB] Ceiling Show - 02 [BD 1080p].mkv";
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[(UHD, 0x8831), (BD, 0x8832)]).await;
    let cfg = Config {
        preferred_groups: "GroupA".into(),
        ..default_config()
    };
    let bd_hash = format!("{:040x}", 0x8832);

    let (state, series_id, client, _root) =
        series_on_disk(9882, "Ceiling Show", &[(2, "(720p) [WEB]")], cfg.clone()).await;
    let detail = detail_for(9882, "Ceiling Show");
    let saved = ryokan::models::config::get_config(&state.db)
        .await
        .unwrap()
        .unwrap();
    let (ranked, _) = ryokan::services::auto_search::find_ranked_for_target(
        &state.db,
        &detail,
        &saved,
        &SearchTarget::Episode(2),
        true,
        true,
        &[],
        &state.indexers,
        None,
        Asked::Automatically,
    )
    .await;
    assert_eq!(ranked[0].title, UHD, "the case under test: {ranked:?}");
    let summary = ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    assert_eq!(
        summary.upgrades_grabbed,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls()[0].1, bd_hash);

    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM episode_quality_tags")
        .execute(&state.db)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 2, true)
        .await
        .unwrap();
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [BD],
        "{report:?}\n{}",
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
    // One pack covers two library series. The sweep grabs it for the first and
    // finds it again for the second; it must not write `grabbed` tags there
    // with no grab behind them, which every search would then skip forever.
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
    // Episode 5's best release sits in qBittorrent under another app's
    // category, so its add answers with an error. The search goes on to episode
    // 6.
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
    // `... 01-02.ass` is a torrent of one subtitle file. Its extension is cut
    // before the title is read, so it would read as a pack of episodes 1-2; it
    // is not grabbed and doesn't end the series search.
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Grp] Sub Show 01-02.ass", 0x8601)]).await;
    let tracker = MockServer::start().await;
    let listed = torznab_items(&[("[Grp2] Sub Show 01-02.srt", format!("{:040x}", 0x8602))]);
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(listed))
        .mount(&tracker)
        .await;
    let (state, series_id, client, _root) =
        series_on_disk(9860, "Sub Show", &[], default_config()).await;
    add_torznab(&state, "Prowlarr", &tracker.uri()).await;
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

/// Mark failed asks for another release, which is Ryokan's pick: the import
/// replaces the file on disk with it only as an upgrade. The row says so
/// from the moment it is written, so a grab cut off before the search ends
/// doesn't read as a person's.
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
    // Asked for by the person, though they picked no release.
    assert_eq!(first[0].1, 2);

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

/// Mark failed on `title`'s grab of episode 3, the newest in its history.
async fn mark_episode_three_failed(
    state: &AppState,
    series_id: i64,
) -> ryokan::services::auto_search::AutoSearchReport {
    let history = ryokan::models::episode_tags::get_grab_history(&state.db, series_id, 3)
        .await
        .unwrap();
    let form = serde_json::from_value(serde_json::json!({ "history_id": history[0].id })).unwrap();
    ryokan::handlers::library::episodes::mark_episode_failed(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::Json(form),
    )
    .await
    .expect("mark failed")
    .0
}

/// Mark failed on an upgrade over a WEB 1080p file. What is left is
/// another WEB 1080p, which the import would refuse once it had
/// downloaded. Nothing is taken, and the answer says why.
#[tokio::test]
async fn mark_failed_takes_no_release_the_import_would_refuse() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        ("[Bd] Replaced Show - 03 (1080p) [BD].mkv", 0x7b01),
        ("[One] Replaced Show - 03 (1080p) [WEB].mkv", 0x7b02),
    ])
    .await;
    let (state, series_id, client, _root) = series_on_disk(
        9963,
        "Replaced Show",
        &[(3, "(1080p) [WEB]")],
        default_config(),
    )
    .await;
    let axum::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    let first = pending_grabs(&state.db).await;
    assert!(first[0].1.contains("[BD]"), "{first:?}");

    let report = mark_episode_three_failed(&state, series_id).await;

    unset_nyaa_base();
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert!(
        report.skipped[0].contains("Existing file"),
        "the reason is the file on disk: {report:?}"
    );
    assert!(pending_grabs(&state.db).await.is_empty());
    assert_eq!(client.add_calls().len(), 1);
}

/// A second download of the episode is under way beside the one marked
/// failed. That is the replacement: a third is not started.
#[tokio::test]
async fn mark_failed_leaves_the_episode_to_its_other_download() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[("[Two] Replaced Show - 03 (1080p) [WEB].mkv", 0x7d02)]).await;
    let (state, series_id, client, _root) =
        series_on_disk(9965, "Replaced Show", &[], default_config()).await;
    let axum::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, 3)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    let other = "[One] Replaced Show - 03v2 (1080p) [WEB].mkv";
    ryokan::test_support::seed_grabbed_torrent(
        &state.db,
        series_id,
        &format!("{:040x}", 0x7d09),
        other,
        &[3],
    )
    .await;

    let report = mark_episode_three_failed(&state, series_id).await;

    unset_nyaa_base();
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert_eq!(
        report.skipped,
        ["Episode 3: another download of it is already under way"]
    );
    let pending = pending_grabs(&state.db).await;
    assert_eq!(pending, [(vec![3], other.to_string())]);
    assert_eq!(client.add_calls().len(), 1);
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
const FILM_BD: &str = "[Grp] Little Witch Academia (2013) [BD 1080p AAC]";

/// A series' disc release names no episode, like a film's one release. The
/// film's series search doesn't take the 25-episode series' BD, titled
/// plainly or as a pack, but still takes the film's own release, which
/// names its year.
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
        report.skipped.iter().any(|line| line.contains(
            "2 release(s) could be a whole series, or another show or film of the same name"
        ) && line.contains("(also Little Witch Academia (TV))")),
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

/// AniList titles an announced sequel `<Show> (Zoku-hen)` until it has a
/// name. Its own releases stay on its interactive list.
#[tokio::test]
async fn a_sequel_named_zoku_hen_by_anilist_lists_its_own_releases() {
    const OWN: &str = "[Group] Fate/strange Fake (Zoku-hen) - 01 [1080p]";
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[(OWN, 0x9984)]).await;
    let state = build_state().await;
    let sequel = detail_for(209984, "Fate/strange Fake (Zoku-hen)");
    seed_sequel_in_caches(&state.db, &detail_for(166617, "Fate/strange Fake"), &sequel).await;
    let cfs: Vec<ryokan::services::custom_formats::CompiledCustomFormat> = vec![];
    let results = find_all_for_target(
        &state.db,
        &sequel,
        &default_config(),
        &SearchTarget::Episode(1),
        &cfs,
        &state.indexers,
    )
    .await;
    assert_eq!(results.len(), 1, "the entry's own release is not listed");
    unset_nyaa_base();
}

/// The Search page asks AniList for the name without its note, and the
/// first hit is the entry the note rules out. Real titles, and AniList's
/// real first hits.
#[tokio::test]
async fn a_release_noted_as_another_entry_is_not_linked_to_the_first() {
    use ryokan::services::library_link::{
        LibraryLinkOutcome, ReleaseFiles, resolve_or_add_series_for_grab,
    };
    let _gate = ENV_LOCK.lock().await;
    let entry = |id: i64, romaji: &str, english: &str| {
        let mut detail = detail_for(id, romaji);
        detail.title_english = english.into();
        detail
    };
    let cases = [
        (
            "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 02 [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
            entry(
                159074,
                "Houkago Shounen Hanako-kun",
                "After-school Hanako-kun",
            ),
            entry(
                170893,
                "Houkago Shounen Hanako-kun 2",
                "After-school Hanako-kun Season 2",
            ),
        ),
        (
            "[AnimeSkulls] Jojo's Bizarre Adventure Stardust Crusaders (Battle In Egypt) Episode 01 [1080p] [Dual.Audio] [x265] [RD]",
            entry(
                20474,
                "JoJo no Kimyou na Bouken: Stardust Crusaders",
                "JoJo's Bizarre Adventure: Stardust Crusaders",
            ),
            entry(
                20799,
                "JoJo no Kimyou na Bouken: Stardust Crusaders - Egypt-hen",
                "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt",
            ),
        ),
    ];
    let mut wrong = Vec::new();
    for (release, first, second) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "Page": { "media": [{
                    "id": first.id, "idMal": null,
                    "title": {
                        "romaji": first.title_romaji,
                        "english": first.title_english,
                        "native": "",
                    },
                    "coverImage": { "large": "" },
                    "format": "TV", "status": "FINISHED", "episodes": 12,
                    "seasonYear": 2024, "averageScore": 80,
                }] } }
            })))
            .mount(&server)
            .await;
        ryokan::services::anilist::reset_state_for_tests();
        set_provider_bases(&server.uri());
        let state = build_state().await;
        for detail in [&first, &second] {
            let row =
                ryokan::test_support::seed_series(&state.db, detail.id, &detail.title_romaji).await;
            ryokan::models::metadata_cache::upsert(&state.db, row, detail.id, None, detail)
                .await
                .unwrap();
        }
        seed_sequel_in_caches(&state.db, &first, &second).await;
        let outcome =
            resolve_or_add_series_for_grab(&state, release, false, ReleaseFiles::Listed(vec![]))
                .await;
        if let LibraryLinkOutcome::LinkedExisting {
            series,
            episode_numbers,
        }
        | LibraryLinkOutcome::LinkedByAnilist {
            series,
            episode_numbers,
        } = &outcome
            && series.anilist_id == first.id
        {
            wrong.push(format!(
                "{release}\n    linked to {} {episode_numbers:?}",
                series.title
            ));
        }
        unset_provider_bases();
        ryokan::services::anilist::reset_state_for_tests();
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ─── A match on less than the series' own title ───────────────────

/// Code Geass's first season with `on_disk` in its folder and AniList
/// relating the first of its five Akito the Exiled films as `relation`.
async fn code_geass_beside_akito(
    relation: &str,
    on_disk: &[(i32, &str)],
) -> (AppState, i64, tempfile::TempDir) {
    let title = "Code Geass: Hangyaku no Lelouch";
    let (state, series_id, _client, root) =
        series_on_disk(1575, title, on_disk, default_config()).await;
    let mut season = detail_for(1575, title);
    season.title_english = "Code Geass: Lelouch of the Rebellion".into();
    season.title_native = "コードギアス 反逆のルルーシュ".into();
    season.episodes = Some(25);
    season.season_year = Some(2006);
    season.end_year = Some(2007);
    ryokan::models::metadata_cache::upsert(&state.db, series_id, 1575, None, &season)
        .await
        .unwrap();
    let mut akito = detail_for(
        8888,
        "Code Geass: Boukoku no Akito 1 - Yokuryuu wa Maiorita",
    );
    akito.title_english = "Code Geass: Akito the Exiled - The Wyvern Arrives".into();
    akito.title_native = "コードギアス 亡国のアキト 第1章 翼竜は舞い降りた".into();
    akito.format = "MOVIE".into();
    akito.episodes = Some(1);
    akito.season_year = Some(2012);
    akito.end_year = Some(2012);
    seed_relatives_in_caches(&state.db, &season, &[(&akito, relation)]).await;
    (state, series_id, root)
}

async fn search_episode(
    state: &AppState,
    series_id: i64,
    episode: i32,
) -> ryokan::services::auto_search::AutoSearchReport {
    let axum::response::Json(report) = auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((series_id, episode)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .expect("episode search");
    report
}

/// Nyaa holds almost no single episode of the first season under its own
/// titles, so the search falls back to "Code Geass", which names the
/// films as well.
#[tokio::test]
async fn a_spin_off_named_after_the_franchises_name_is_not_the_first_season() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[
        (
            "[Kogami] Code Geass - Akito the Exiled - 05 [BD][720p][MULTI : VOSTFR / VF / English Sub][10bits]",
            0x8201,
        ),
        (
            "[NOTSUBSXRAWS] Code Geass - Boukoku no Akito - 05 [720p].mkv",
            0x8202,
        ),
        (
            "[LNS] Code Geass - Boukoku no Akito (Akito the Exiled) - 01 [BD 1080p]",
            0x8203,
        ),
    ])
    .await;

    // Episode 5 is missing, episode 1 a DVD rip a better copy may replace.
    // `OTHER` is how AniList relates the two, which keeps the films out of
    // the franchise `identify` reads. With them in it (`SIDE_STORY`),
    // `identify` refuses the release itself.
    let (inexact, rival) = (
        "none named the series exactly",
        "fit another entry of it better",
    );
    for (relation, episode, reason) in [
        ("OTHER", 5, inexact),
        ("OTHER", 1, inexact),
        ("SIDE_STORY", 5, rival),
    ] {
        let (state, series_id, _root) =
            code_geass_beside_akito(relation, &[(1, "[DVD 480p]")]).await;
        let report = search_episode(&state, series_id, episode).await;
        assert!(
            report.grabbed.is_empty(),
            "{relation}, episode {episode}: {report:?}"
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|s| s.contains(reason) && s.contains("Akito")),
            "{relation}, episode {episode}: {report:?}"
        );
    }
    unset_nyaa_base();
}

/// `SD` in a show's name is a chibi spin-off, not standard definition.
/// AniList relates this one to Shippuuden alone, and as `OTHER`, so
/// `identify` never hears of it.
#[tokio::test]
async fn an_sd_spin_off_is_not_the_series() {
    let _gate = ENV_LOCK.lock().await;
    // Nyaa's rows for `Naruto 1`, and the shape that writes no brackets.
    let spin_off = [
        ("[NARUTO-BASE.RU] Naruto SD - 01 [720p][ENG].mkv", 0x8231),
        ("[NARUTO-BASE.RU] Naruto SD - 01 [480p][ENG].mkv", 0x8232),
        (
            "[HorribleSubs] Naruto SD - Rock Lee no Seishun Full-Power Ninden - 01 [720p].mkv",
            0x8233,
        ),
        ("Naruto SD S01E01 1080p WEB-DL AAC2.0 H.264-GRP", 0x8234),
    ];
    let nyaa = nyaa_listing(&spin_off).await;
    let (state, naruto, _client, _root) = series_on_disk(20, "NARUTO", &[], default_config()).await;
    let report = search_episode(&state, naruto, 1).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.contains("none named the series exactly") && s.contains("Naruto SD")),
        "{report:?}"
    );

    // Shippuuden falls back to the bare name, which the spin-off has too.
    let title = "NARUTO: Shippuuden";
    let (state, shippuuden, _client, _root) =
        series_on_disk(1735, title, &[], default_config()).await;
    let rock_lee = detail_for(12979, "NARUTO SD Rock Lee no Seishun Full-Power Ninden");
    seed_relatives_in_caches(&state.db, &detail_for(1735, title), &[(&rock_lee, "OTHER")]).await;
    let report = search_episode(&state, shippuuden, 1).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    drop(nyaa);

    // The series' own episode beside them is taken.
    let own = "[Group] Naruto - 01 [480p].mkv";
    let mut rows = spin_off.to_vec();
    rows.push((own, 0x8235));
    let _nyaa = nyaa_listing(&rows).await;
    let (state, naruto, _client, _root) = series_on_disk(20, "NARUTO", &[], default_config()).await;
    let report = search_episode(&state, naruto, 1).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    assert_eq!(report.grabbed[0].release_title, own);
    unset_nyaa_base();
}

/// The franchise's name is still the first season's short name, and a
/// subtitle of the series' own may follow it.
#[tokio::test]
async fn a_short_name_still_finds_the_series() {
    let _gate = ENV_LOCK.lock().await;
    let nyaa = nyaa_listing(&[(r"[\ɐ\] Code Geass - 01 [720p].mkv", 0x8211)]).await;
    let (state, series_id, _root) = code_geass_beside_akito("OTHER", &[]).await;
    let report = search_episode(&state, series_id, 1).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    drop(nyaa);

    // AniList spells it "Fatalité", so no primary title is in the release's.
    let _nyaa = nyaa_listing(&[(
        "[AE] Seisen Cerberus - Ryuukoku no Fatalite - 01 [720p].mp4",
        0x8212,
    )])
    .await;
    let title = "Seisen Cerberus: Ryuukoku no Fatalité";
    let (state, series_id, _client, _root) =
        series_on_disk(21608, title, &[], default_config()).await;
    let report = search_episode(&state, series_id, 1).await;
    assert_eq!(report.grabbed.len(), 1, "{report:?}");
    unset_nyaa_base();
}

/// The franchise pass matches an earlier entry's name and the absolute
/// number, which a later entry's own numbering reaches too: `Ryushu no
/// Youjo - 24` is the fourth season's, not the second's tenth.
#[tokio::test]
async fn an_absolute_number_after_another_entrys_subtitle_is_not_the_sequels() {
    let _gate = ENV_LOCK.lock().await;
    let first = "Honzuki no Gekokujou: Shisho ni Naru Tame ni wa Shudan wo Erandeiraremasen";
    let _nyaa = nyaa_listing(&[(
        "[Erai-raws] Honzuki no Gekokujou: Shisho ni Naru Tame ni wa Shudan wo Erandeiraremasen - Ryushu no Youjo - 24 [1080p CR WEB-DL AVC AAC][MultiSub]",
        0x8221,
    )])
    .await;
    let title = format!("{first} 2nd Season");
    let (state, series_id, _client, _root) =
        series_on_disk(113693, &title, &[], default_config()).await;
    sqlx::query("UPDATE series SET cumulative_prior_episodes = 14 WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let mut season_1 = detail_for(108268, first);
    season_1.episodes = Some(14);
    season_1.season_year = Some(2019);
    let mut season_2 = detail_for(113693, &title);
    season_2.season_year = Some(2020);
    seed_relatives_in_caches(&state.db, &season_2, &[(&season_1, "PREQUEL")]).await;

    let report = search_episode(&state, series_id, 10).await;
    assert!(report.grabbed.is_empty(), "{report:?}");
    unset_nyaa_base();
}

/// Oshi no Ko's second season (AniList 166531) as the library holds it: 13
/// episodes after the first season's 11, the first of them out on
/// 2024-07-03 and the twelfth on 2024-09-25.
async fn seed_oshi_no_ko_2(db: &sqlx::SqlitePool, dated: bool) -> (i64, AnimeDetail) {
    use ryokan::models::local_metadata::{CachedEpisodeMetadata, replace_episode_metadata};
    let series_id = seed_franchise_chain(
        db,
        166531,
        "[Oshi no Ko] 2nd Season",
        150672,
        "[Oshi no Ko]",
        11,
    )
    .await;
    sqlx::query("UPDATE series SET episodes = 13, title_english = ? WHERE id = ?")
        .bind("Oshi no Ko Season 2")
        .bind(series_id)
        .execute(db)
        .await
        .unwrap();
    // The first season has 11 episodes, so no 12 is one of its own.
    sqlx::query("UPDATE provider_relations_cache SET episodes = 11 WHERE related_provider_id = ?")
        .bind(150672_i64)
        .execute(db)
        .await
        .unwrap();
    if dated {
        let rows: Vec<CachedEpisodeMetadata> = [(1, "2024-07-03"), (12, "2024-09-25")]
            .map(|(episode_number, aired)| CachedEpisodeMetadata {
                episode_number,
                title: String::new(),
                title_romaji: String::new(),
                title_english: String::new(),
                title_native: String::new(),
                aired: aired.to_string(),
                source: "jikan".to_string(),
            })
            .into();
        replace_episode_metadata(db, series_id, &rows)
            .await
            .unwrap();
    }
    let mut detail = detail_for(166531, "[Oshi no Ko] 2nd Season");
    detail.title_english = "Oshi no Ko Season 2".into();
    detail.title_native = String::new();
    detail.episodes = Some(13);
    (series_id, detail)
}

/// The automatic search's pick for one episode of `detail`, and what its
/// gate turned away. `packs`: a pack that holds the episode counts, as in
/// the upgrade search.
async fn best_episode(
    state: &AppState,
    detail: &AnimeDetail,
    episode: i32,
    packs: bool,
) -> (
    Option<String>,
    ryokan::services::auto_search::GateDiagnostics,
) {
    let (best, diag) = find_best_for_target_with_diag(
        &state.db,
        detail,
        &Config {
            finished_series_quality: "prefer_bd".into(),
            ..default_config()
        },
        &SearchTarget::Episode(episode),
        packs,
        packs,
        &[],
        &state.indexers,
        None,
        Asked::Automatically,
    )
    .await;
    (best.map(|r| r.title), diag)
}

/// The import reads `01` and `13` of a pack of both seasons as the second
/// one's episode 1 and refuses the whole of it, so an upgrade search does
/// not send it.
#[tokio::test]
async fn a_pack_numbered_through_both_seasons_upgrades_no_episode_of_the_second() {
    let _gate = ENV_LOCK.lock().await;
    const BOTH: &str =
        "[SubsPlease] Sono Bisque Doll wa Koi wo Suru (01-24) (1080p) [Unofficial Batch]";
    const SECOND: &str = "[Group] Sono Bisque Doll wa Koi wo Suru (13-24) (1080p) [Batch]";
    let server = MockServer::start().await;
    set_nyaa_base(&server.uri());
    let state = build_state().await;
    let title = "Sono Bisque Doll wa Koi wo Suru Season 2";
    let series_id = seed_franchise_chain(
        &state.db,
        154768,
        title,
        132405,
        "Sono Bisque Doll wa Koi wo Suru",
        12,
    )
    .await;
    sqlx::query("UPDATE series SET episodes = 12 WHERE id = ?")
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE provider_relations_cache SET episodes = 12 WHERE provider_id = 154768")
        .execute(&state.db)
        .await
        .unwrap();
    let detail = detail_for(154768, title);
    let both = nyaa_row(
        "1540154015401540154015401540154015401540",
        1540,
        BOTH,
        "32.3 GiB",
        90,
    );
    let second = nyaa_row(
        "1541154115411541154115411541154115411541",
        1541,
        SECOND,
        "16.0 GiB",
        10,
    );
    for (rows, expect) in [
        (both.clone(), None),
        (format!("{both}{second}"), Some(SECOND)),
    ] {
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(Listing(nyaa_results_page(&rows)))
            .mount(&server)
            .await;
        let (best, diag) = best_episode(&state, &detail, 12, true).await;
        assert_eq!(best.as_deref(), expect);
        assert_eq!(
            diag.other_season,
            vec![(BOTH.to_string(), "holds earlier seasons too")]
        );
    }
    unset_nyaa_base();
}

/// AniList has these seasons as two entries, so a pack of the whole
/// season has the numbers of one that holds the season before it. The first
/// entry takes it, and the import gives the next one the rest. Grabbed for
/// the next one, its `01` and `13` would both be episode 1.
#[tokio::test]
async fn a_pack_of_a_season_in_two_entries_is_taken_for_the_first() {
    let _gate = ENV_LOCK.lock().await;
    let mushoku = (
        "[SubsPlease] Mushoku Tensei S2 (01-24) (1080p) [Batch]",
        (146065, "Mushoku Tensei: Jobless Reincarnation Season 2", 12),
        (
            166873,
            "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
            12,
        ),
    );
    let jojo = (
        "[NoobSubs] JoJo's Bizarre Adventure Stardust Crusaders 01-48 (1080p Blu-ray 8bit AAC MP4)",
        (20474, "JoJo's Bizarre Adventure: Stardust Crusaders", 24),
        (
            20799,
            "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt",
            24,
        ),
    );
    let mushoku_before = (127720, "Mushoku Tensei: Jobless Reincarnation Cour 2", 12);
    let jojo_before = (14719, "JoJo's Bizarre Adventure (TV)", 26);
    for ((pack, first, second), before, offset) in
        [(mushoku, mushoku_before, 23), (jojo, jojo_before, 26)]
    {
        for (own, before, offset, after, expect) in [
            (first, before, offset, Some(second), Some(pack)),
            (second, first, first.2, None, None),
        ] {
            let server = MockServer::start().await;
            set_nyaa_base(&server.uri());
            let state = build_state().await;
            let (id, title, episodes) = own;
            let series_id =
                seed_franchise_chain(&state.db, id, title, before.0, before.1, offset).await;
            sqlx::query("UPDATE series SET episodes = ? WHERE id = ?")
                .bind(episodes)
                .bind(series_id)
                .execute(&state.db)
                .await
                .unwrap();
            sqlx::query("UPDATE provider_relations_cache SET episodes = ? WHERE provider_id = ?")
                .bind(before.2)
                .bind(id)
                .execute(&state.db)
                .await
                .unwrap();
            if let Some((next, title, episodes)) = after {
                sqlx::query(
                    "INSERT INTO provider_relations_cache \
                     (provider_id, related_provider_id, related_mal_id, title_romaji, \
                      title_english, title_native, cover_url, format, status, episodes, \
                      relation_type, season_year, media_type) \
                     VALUES (?, ?, NULL, ?, '', '', '', 'TV', 'FINISHED', ?, 'SEQUEL', 2025, 'ANIME')",
                )
                .bind(id)
                .bind(next)
                .bind(title)
                .bind(episodes)
                .execute(&state.db)
                .await
                .unwrap();
            }
            let row = nyaa_row(&"7e".repeat(20), 2179199, pack, "32.4 GiB", 79);
            Mock::given(method("GET"))
                .and(path("/"))
                .respond_with(Listing(nyaa_results_page(&row)))
                .mount(&server)
                .await;
            let mut detail = detail_for(id, title);
            detail.episodes = Some(episodes);
            let (best, diag) = best_episode(&state, &detail, 1, true).await;
            assert_eq!(best.as_deref(), expect, "{title}: {diag:?}");
        }
    }
    unset_nyaa_base();
}

/// Most groups number Oshi no Ko's second season from 1. New-raws writes
/// `S2` too and counts on from the first season's 11, so its `S2 - 12` is
/// episode 1, out the day that aired. The search for episode 12 took it
/// over the real one and filed it as episode 12.
#[tokio::test]
async fn a_number_counted_on_from_season_1_is_not_the_sequels_own_episode() {
    let _gate = ENV_LOCK.lock().await;
    const COUNTED_ON: &str = "[New-raws] Oshi No Ko S2 - 12 [1080p] [ENG].mkv";
    const EPISODE_12: &str = "[Erai-raws] Oshi no Ko 2nd Season - 12 (REPACK) [1080p AMZN WEBRip HEVC EAC3][MultiSub][C5919323]";
    let counted_on = nyaa_row_posted(
        &"12".repeat(20),
        1840769,
        COUNTED_ON,
        "1.4 GiB",
        900,
        "03 Jul 2024",
    );
    let episode_12 = nyaa_row_posted(
        &"34".repeat(20),
        1840769,
        EPISODE_12,
        "1.4 GiB",
        5,
        "25 Sep 2024",
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&format!(
            "{counted_on}{episode_12}"
        ))))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let db = in_memory_pool().await;
    let (_, detail) = seed_oshi_no_ko_2(&db, true).await;
    let state = build_test_app_state(db, None);
    let (best, diag) = best_episode(&state, &detail, 12, false).await;
    assert_eq!(best.as_deref(), Some(EPISODE_12));
    assert_eq!(
        diag.too_early,
        [(COUNTED_ON.to_string(), "2024-07-03".to_string())]
    );
    let said = diag.describe("release").expect("the report names it");
    assert!(
        said.contains("posted long before the episode aired"),
        "{said}"
    );

    // A person's list still holds both.
    let listed = find_all_for_target(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Episode(12),
        &[],
        &state.indexers,
    )
    .await;
    assert_eq!(listed.len(), 2, "{listed:?}");

    // With no air dates nothing tells the two apart, and both stand.
    let db = in_memory_pool().await;
    let (_, detail) = seed_oshi_no_ko_2(&db, false).await;
    let undated = build_test_app_state(db, None);
    let (best, diag) = best_episode(&undated, &detail, 12, false).await;
    assert_eq!(best.as_deref(), Some(COUNTED_ON));
    assert!(diag.too_early.is_empty(), "{diag:?}");

    unset_nyaa_base();
}

/// The franchise pass looks for episode 1 under its counted-on number, 12.
/// `Oshi no Ko - S02E12` names the season the 12 counts in, so it is the
/// season's episode 12, whichever group the series is limited to. The
/// franchise's name alone, `Oshi no Ko - 12`, still is episode 1.
#[tokio::test]
async fn the_franchise_pass_takes_no_number_of_the_sequels_own_season() {
    let _gate = ENV_LOCK.lock().await;
    const EPISODE_12: &str =
        "[Judas] Oshi no Ko - S02E12 [1080p][HEVC x265 10bit][Multi-Subs] (Weekly)";
    const EPISODE_1: &str = "[Group] Oshi no Ko - 12 (1080p) [ABCD1234].mkv";
    const COUNTED_ON_PACK: &str = "[Group] Oshi no Ko S2 (12-24) (BD 1080p)";

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&nyaa_row_posted(
            &"56".repeat(20),
            1840769,
            EPISODE_12,
            "1.4 GiB",
            300,
            "27 Sep 2024",
        ))))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());

    let db = in_memory_pool().await;
    let (series_id, detail) = seed_oshi_no_ko_2(&db, true).await;
    sqlx::query("UPDATE series SET only_groups = 'Judas' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let (best, _) = best_episode(&state, &detail, 1, false).await;
    assert_eq!(best, None, "S02E12 is not episode 1");
    let (best, _) = best_episode(&state, &detail, 12, false).await;
    assert_eq!(best.as_deref(), Some(EPISODE_12));
    let listed = find_all_for_target(
        &state.db,
        &detail,
        &default_config(),
        &SearchTarget::Episode(1),
        &[],
        &state.indexers,
    )
    .await;
    assert!(listed.is_empty(), "nor on episode 1's list: {listed:?}");

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&nyaa_row_posted(
            &"78".repeat(20),
            1840769,
            EPISODE_1,
            "1.4 GiB",
            300,
            "03 Jul 2024",
        ))))
        .mount(&server)
        .await;
    sqlx::query("UPDATE series SET only_groups = '' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let (best, _) = best_episode(&state, &detail, 1, false).await;
    assert_eq!(best.as_deref(), Some(EPISODE_1));

    // A pack that names the season and can only be counted on, since the
    // season has no episode 24, still holds episode 1.
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&nyaa_row_posted(
            &"9a".repeat(20),
            1840769,
            COUNTED_ON_PACK,
            "1.4 GiB",
            300,
            "01 Nov 2024",
        ))))
        .mount(&server)
        .await;
    let (best, _) = best_episode(&state, &detail, 1, true).await;
    assert_eq!(best.as_deref(), Some(COUNTED_ON_PACK));
    unset_nyaa_base();
}

/// SABnzbd fails the post, and the pass that sees it searches again. With
/// `repost` the feed lists the release a second time, else Nyaa has the
/// torrent of the same title and a 720p. (what SABnzbd was sent, what the
/// torrent client was sent, the log)
async fn failed_usenet_job_is_replaced(
    repost: bool,
    anilist: i64,
) -> (Vec<String>, Vec<String>, String) {
    let title = "[SubsPlease] Taken Down Show - 03 (1080p) [31F231BC].mkv";
    let worse = "[SubsPlease] Taken Down Show - 03 (720p) [35689A56].mkv";
    let first = (
        "p1",
        "Sun, 20 Dec 2026 05:02:58 +0000",
        "Sun, 20 Dec 2026 05:00:00 +0000",
    );
    let again = (
        "p2",
        "Mon, 21 Dec 2026 09:02:58 +0000",
        "Mon, 21 Dec 2026 09:00:00 +0000",
    );
    let nyaa: &[(&str, u64)] = if repost {
        &[]
    } else {
        &[(title, 0x9301), (worse, 0x9302)]
    };
    let (_nyaa, usenet, state, series_id, _) = usenet_only_fixture_serving(
        anilist,
        "Taken Down Show",
        newznab_posts(title, &[first]),
        nyaa,
    )
    .await;
    let sab = RoutedClient::new("usenet", Some("f3bbfe44-6204-43d5-a678-16d8dc5faa1b"));
    install_clients(&state, &[(7, sab.clone())], None, Some(7)).await;
    let media_root = tempfile::tempdir().unwrap();
    sqlx::query(
        "UPDATE config SET post_processing_enabled = 1, media_root = ?, auto_redownload_failed = 1",
    )
    .bind(media_root.path().to_string_lossy().into_owned())
    .execute(&state.db)
    .await
    .unwrap();
    let report = search_episode_3(&state, series_id).await;
    assert_eq!(grabbed_titles(&report), [title], "{report:?}");
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-1 hour')")
        .execute(&state.db)
        .await
        .unwrap();
    if repost {
        serve_usenet(&usenet, newznab_posts(title, &[first, again])).await;
    }
    let second = RoutedClient::new("usenet", Some("0c1d2e3f-6204-43d5-a678-16d8dc5faa1b"));
    second.listed.lock().unwrap().push(DownloadItem {
        hash: "f3bbfe44-6204-43d5-a678-16d8dc5faa1b".to_string(),
        name: title.to_string(),
        size: 0,
        progress: 1.0,
        dlspeed: 0,
        state: "Failed".to_string(),
        category: "anime".to_string(),
        eta: 0,
        save_path: String::new(),
        content_path: String::new(),
        state_kind: DownloadItemState::Errored,
        seeding_done: false,
    });
    let torrents = RoutedClient::new("torrent", None);
    install_clients(
        &state,
        &[(7, second.clone()), (8, torrents.clone())],
        Some(8),
        Some(7),
    )
    .await;

    ryokan::services::post_processing::run_once(&state).await;
    let n = wait_for_log_like(
        &state.db,
        "Re-search after a failed download for%release(s)",
    )
    .await;
    let logs = dump_logs(&state.db).await;
    assert_eq!(n, 1, "{logs}");
    unset_nyaa_base();
    (second.adds(), torrents.adds(), logs)
}

#[tokio::test]
async fn a_failed_usenet_job_is_replaced_by_its_repost() {
    let _gate = ENV_LOCK.lock().await;
    let (sab, torrents, logs) = failed_usenet_job_is_replaced(true, 9930).await;
    assert_eq!(sab, ["https://usenet.test/nzb/p2.nzb"], "{logs}");
    assert!(torrents.is_empty());
}

#[tokio::test]
async fn a_failed_usenet_job_is_replaced_by_the_torrent_of_its_title() {
    let _gate = ENV_LOCK.lock().await;
    let (sab, torrents, logs) = failed_usenet_job_is_replaced(false, 9931).await;
    assert!(sab.is_empty(), "{sab:?}");
    assert_eq!(torrents.len(), 1, "{logs}");
    // The 1080p, not the 720p (`9302`).
    assert!(torrents[0].contains("9301"), "{torrents:?}\n{logs}");
}

// ─── A library that is not mounted ─────────────────────────────────

/// `episode` as an import of `name` leaves it on record.
async fn record_in_library(db: &sqlx::SqlitePool, series_id: i64, episode: i32, name: &str) {
    use ryokan::models::{episode_tags, grabbed_torrents};
    let grab = grabbed_torrents::record_grab(
        db,
        &format!("{:040x}", 0xe000 + episode),
        name,
        series_id,
        &[episode],
        false,
    )
    .await
    .unwrap()
    .unwrap();
    ryokan::test_support::mark_imported(db, grab).await.unwrap();
    let class = ryokan::services::source::classify_release_sync(name, None);
    episode_tags::record_grab(db, series_id, episode, &class, name, "", 5, false)
        .await
        .unwrap();
    episode_tags::mark_completed(db, series_id, &[episode])
        .await
        .unwrap();
    episode_tags::mark_grab_history_completed(db, series_id, episode, name, 5)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_series_search_downloads_nothing_again_while_the_library_is_unmounted() {
    // Episodes 1 to 3 are in the library and on record, 4 never was. The share
    // is away and an empty folder is in its place: only 4 is searched for.
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let title = "Yoru no Kurage wa Oyogenai";
    let files = [
        "[SubsPlease] Yoru no Kurage wa Oyogenai - 01 (1080p) [D98B8FB9].mkv",
        "[SubsPlease] Yoru no Kurage wa Oyogenai - 02 (1080p) [939ACED3].mkv",
        "[SubsPlease] Yoru no Kurage wa Oyogenai - 03 (1080p) [BC542271].mkv",
    ];
    let _nyaa = nyaa_listing(&[
        (files[0], 0x9101),
        (files[1], 0x9102),
        (files[2], 0x9103),
        (
            "[Other] Yoru no Kurage wa Oyogenai - 04 (1080p).mkv",
            0x9104,
        ),
    ])
    .await;
    let (state, series_id, client, disk) = series_on_disk(9831, title, &[], default_config()).await;
    let root = disk.path().join("anime");
    let folder = root.join(title);
    std::fs::create_dir_all(&folder).unwrap();
    sqlx::query("UPDATE config SET media_root = ? WHERE id = 1")
        .bind(root.to_string_lossy().into_owned())
        .execute(&state.db)
        .await
        .unwrap();
    for (episode, name) in (1..).zip(files) {
        std::fs::write(folder.join(name), b"video").unwrap();
        record_in_library(&state.db, series_id, episode, name).await;
    }
    for episode in 1..=4 {
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }
    std::fs::rename(&root, disk.path().join("anime.nas")).unwrap();
    std::fs::create_dir(&root).unwrap();

    let report = search_series(&state, series_id).await;
    let grabbed: Vec<&str> = report
        .grabbed
        .iter()
        .map(|hit| hit.release_title.as_str())
        .collect();
    assert_eq!(
        grabbed,
        ["[Other] Yoru no Kurage wa Oyogenai - 04 (1080p).mkv"],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.add_calls().len(), 1);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("Check that the library is mounted")),
        "{report:?}"
    );
    unset_nyaa_base();
}

// ─── Search batch on one film of a franchise pack ──────────────────

/// A client whose torrent holds `files`, or has no file list yet when that
/// is empty. An add records its link and the files it was narrowed to,
/// `None` for all of them.
struct PackClient {
    files: Vec<String>,
    adds: StdMutex<Vec<(String, Option<Vec<String>>)>>,
}

#[async_trait]
impl ryokan::test_support::FakeClient for PackClient {
    async fn add_torrent(&self, url: &str, _info_hash: &str) -> Result<AddOutcome, String> {
        self.adds.lock().unwrap().push((url.to_string(), None));
        Ok(AddOutcome::Added)
    }
    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        _hash: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        if self.files.is_empty() {
            self.adds.lock().unwrap().push((url.to_string(), None));
            return Ok(SelectiveOutcome::AwaitingFiles);
        }
        let Some(kept) = pick(&self.files) else {
            self.adds.lock().unwrap().push((url.to_string(), None));
            return Ok(SelectiveOutcome::FullDownload);
        };
        let names = kept.iter().map(|&i| self.files[i].clone()).collect();
        self.adds
            .lock()
            .unwrap()
            .push((url.to_string(), Some(names)));
        Ok(SelectiveOutcome::Filtered(kept))
    }
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        ryokan::test_support::FakeClient::list_scoped(self).await
    }
}

async fn search_batch(
    state: &AppState,
    series_id: i64,
) -> Result<ryokan::services::auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .map(|report| report.0)
}

const TRILOGY_PACK: &str = "[DB] Kizumonogatari (Complete Movie Pack) [10bit BD1080p][HEVC-x265]";

/// Parts 2 and 3 in the library, both with the alternate title the pack is
/// found by, and a client that holds `files` of it.
async fn films_and_client(files: Vec<String>) -> (AppState, Vec<i64>, std::sync::Arc<PackClient>) {
    let state = build_state().await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    let mut films = Vec::new();
    for (anilist_id, title) in [
        (21399, "Kizumonogatari Part 2: Nekketsu"),
        (21400, "Kizumonogatari Part 3: Reiketsu"),
    ] {
        let series_id = seed_series_with_cache(&state, anilist_id, title).await;
        make_film(&state, series_id, anilist_id, title).await;
        sqlx::query("UPDATE series SET alternate_titles = 'Kizumonogatari' WHERE id = ?")
            .bind(series_id)
            .execute(&state.db)
            .await
            .unwrap();
        films.push(series_id);
    }
    let client = std::sync::Arc::new(PackClient {
        files,
        adds: StdMutex::default(),
    });
    *state.download_clients.write().await = std::sync::Arc::new(DownloadClientPool {
        clients: [(1, client.clone() as std::sync::Arc<dyn DownloadClient>)].into(),
        default_torrent_id: Some(1),
        default_usenet_id: None,
    });
    (state, films, client)
}

/// The client has no file list when the pack is sent: the grab still owes
/// the narrowing, so no import takes it whole.
#[tokio::test]
async fn a_batch_search_owes_the_narrowing_while_the_file_list_is_late() {
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let _nyaa = nyaa_listing(&[(TRILOGY_PACK, 0x9201)]).await;
    let (state, films, client) = films_and_client(Vec::new()).await;

    let report = search_batch(&state, films[0]).await;
    assert!(report.is_ok(), "{report:?}\n{}", dump_logs(&state.db).await);
    assert_eq!(client.adds.lock().unwrap().len(), 1);
    let owed: Vec<i64> = ryokan::models::grabbed_torrents::list_narrowing_owed(&state.db)
        .await
        .unwrap()
        .iter()
        .map(|grab| grab.series_id)
        .collect();
    assert_eq!(owed, [films[0]]);
    unset_nyaa_base();
}

#[tokio::test]
async fn a_batch_search_takes_only_its_own_film_out_of_a_trilogy_pack() {
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let _nyaa = nyaa_listing(&[(TRILOGY_PACK, 0x9201)]).await;
    let file = |part: i32| format!("[DB]Kizumonogatari_-_{part:02}_(10bit_BD1080p_x265).mkv");
    let (state, films, client) = films_and_client(vec![file(1), file(2), file(3)]).await;

    let report = search_batch(&state, films[0]).await;
    assert!(report.is_ok(), "{report:?}\n{}", dump_logs(&state.db).await);
    let expected = [(
        format!("https://nyaa.si/download/{}.torrent", 0x9201),
        Some(vec![file(2)]),
    )];
    assert_eq!(*client.adds.lock().unwrap(), expected);

    // The pack is downloading for Part 2. For Part 3 it is refused, and the
    // files Part 2 left out stay as they are.
    let (status, message) = search_batch(&state, films[1]).await.expect_err("refused");
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{message}");
    assert_eq!(*client.adds.lock().unwrap(), expected);
    unset_nyaa_base();
}

/// The pack was deleted in the client a moment ago ([`PackClient`] lists
/// nothing) and its grab still reads as downloading. A search that finds it
/// again narrows it as the first one did. The one-episode search takes no
/// title that says it is a pack, and a trilogy's often does not.
#[tokio::test]
async fn a_search_that_finds_a_deleted_pack_again_takes_only_its_own_film() {
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let file = |part: i32| format!("[Group] Kizumonogatari - {part:02} [BD 1080p].mkv");
    for (title, one_episode) in [
        (
            "[Group] Kizumonogatari (Complete Movie Pack) [BD 1080p]",
            false,
        ),
        ("[Group] Kizumonogatari [BD 1080p]", true),
    ] {
        let _nyaa = nyaa_listing(&[(title, 0x9202)]).await;
        let (state, films, client) = films_and_client(vec![file(1), file(2), file(3)]).await;
        for _ in 0..2 {
            let failed = if one_episode {
                auto_search_episode(
                    axum::extract::State(state.clone()),
                    axum::extract::Path((films[0], 1)),
                    axum::extract::Query(AutoSearchQuery::default()),
                )
                .await
                .err()
            } else {
                search_batch(&state, films[0]).await.err()
            };
            assert_eq!(failed, None, "{title}\n{}", dump_logs(&state.db).await);
            sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-20 seconds')")
                .execute(&state.db)
                .await
                .unwrap();
        }

        let narrowed = (
            format!("https://nyaa.si/download/{}.torrent", 0x9202),
            Some(vec![file(2)]),
        );
        let adds = client.adds.lock().unwrap().clone();
        assert_eq!(
            adds,
            vec![narrowed; 2],
            "{title}\n{}",
            dump_logs(&state.db).await
        );
        let states: Vec<String> =
            sqlx::query_scalar("SELECT state FROM grabbed_torrents ORDER BY id")
                .fetch_all(&state.db)
                .await
                .unwrap();
        assert_eq!(states, ["removed", "pending"], "{title}");
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn an_automatic_search_takes_no_season_zero_release_for_an_ona_series() {
    // `S00E01` is the show's special, AniList's entry of its own. A person
    // still sees it on episode 1's list.
    use ryokan::services::auto_search::{BatchList, collect_scored_batches_for_target};
    use ryokan::services::custom_formats::CompiledCustomFormat;
    let _gate = ENV_LOCK.lock().await;
    let _cache = ryokan::services::anibridge::TEST_CACHE_LOCK.lock().await;
    ryokan::services::anibridge::seed_tvdb_placements_for_tests(&[(137667, 464419, 1, Some(0))])
        .await;
    let special = "Lord of Mysteries S00E01 Lord of Mysteries Special City of Silver 1427p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Guimi Zhi Zhu Specials, Dual-Audio, Multi-Subs)";
    let pack = "Lord of Mysteries S00E18-E20 1440p CR WEB-DL H.264 E-AC-3 [MoodiSubs]";
    let server = MockServer::start().await;
    let rows = [
        nyaa_row(&"1".repeat(40), 1901, special, "1.4 GiB", 183),
        nyaa_row(&"2".repeat(40), 1902, pack, "4.2 GiB", 60),
    ]
    .concat();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let tracker = MockServer::start().await;
    let listed = torznab_items(&[(special, "3".repeat(40)), (pack, "4".repeat(40))]);
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(listed))
        .mount(&tracker)
        .await;
    let state = build_state().await;
    add_torznab(&state, "Prowlarr", &tracker.uri()).await;
    let mut detail = detail_for(137667, "Guimi Zhi Zhu: Xiaochou Pian");
    detail.title_english = "Lord of Mysteries".into();
    detail.format = "ONA".into();
    detail.episodes = Some(13);
    let cfg = default_config();
    let cfs: Vec<CompiledCustomFormat> = vec![];
    let episode = SearchTarget::Episode(1);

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
    assert!(best.is_none(), "{best:?}");
    let (best, _) = find_best_batch_for_target(
        &state.db,
        &detail,
        &cfg,
        &SearchTarget::Single,
        &cfs,
        &state.indexers,
    )
    .await;
    assert!(best.is_none(), "{best:?}");

    let listed =
        find_all_for_target(&state.db, &detail, &cfg, &episode, &cfs, &state.indexers).await;
    assert!(listed.iter().any(|r| r.title == special), "{listed:?}");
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
    assert!(batches.iter().any(|r| r.title == pack), "{batches:?}");
    unset_nyaa_base();
}

#[tokio::test]
async fn an_automatic_search_for_a_one_episode_entry_leaves_the_next_entrys_episodes() {
    // The first stage is one episode, and the group counts through.
    use ryokan::services::custom_formats::CompiledCustomFormat;
    let _gate = ENV_LOCK.lock().await;
    let sixth = "[Some-Stuffs] Steel Ball Run - JoJo's Bizarre Adventure 06 (1080p) [3D378B86]";
    let first = "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E01 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]";
    let state = build_state().await;
    let mut detail = detail_for(
        190327,
        "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
    );
    detail.title_english = "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE".into();
    detail.title_native = "ジョジョの奇妙な冒険 スティール・ボール・ラン 1st STAGE".into();
    detail.synonyms = vec!["JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run".into()];
    detail.format = "ONA".into();
    detail.episodes = Some(1);
    let cfg = default_config();
    let cfs: Vec<CompiledCustomFormat> = vec![];
    for (titles, taken) in [(vec![sixth], None), (vec![sixth, first], Some(first))] {
        let server = MockServer::start().await;
        let rows: String = titles
            .iter()
            .enumerate()
            .map(|(i, title)| {
                let hash = format!("{:x}", i + 3).repeat(40);
                nyaa_row(
                    &hash,
                    2000 + i as u64,
                    title,
                    "1.4 GiB",
                    900 - 800 * i as i32,
                )
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(Listing(nyaa_results_page(&rows)))
            .mount(&server)
            .await;
        set_nyaa_base(&server.uri());
        let best = find_best_for_target(
            &state.db,
            &detail,
            &cfg,
            &SearchTarget::Single,
            false,
            false,
            &cfs,
            &state.indexers,
            None,
            Asked::Automatically,
        )
        .await;
        assert_eq!(best.map(|b| b.title).as_deref(), taken);
        unset_nyaa_base();
    }
}

/// Three 2160p web files Ryokan chose, in a show that ended years ago and
/// whose cutoff is BluRay 1080p, monitored so a series search looks at them.
async fn series_with_2160p_files(
    anilist_id: i64,
    cfg: Config,
) -> (
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    let (state, series_id, client, root) = series_on_disk(
        anilist_id,
        "Ceiling Show",
        &[
            (1, "(2160p) [WEB]"),
            (2, "(2160p) [WEB]"),
            (3, "(2160p) [WEB]"),
        ],
        cfg,
    )
    .await;
    sqlx::query("UPDATE series SET status = 'FINISHED', season_year = 2020, end_year = 2020")
        .execute(&state.db)
        .await
        .unwrap();
    for ep in 1..=3 {
        let title = format!("[GroupU] Ceiling Show - {ep:02} [WEB-DL 2160p]");
        let quality = ryokan::services::source::classify_release_sync(&title, None);
        ryokan::models::episode_tags::record_grab(
            &state.db, series_id, ep, &quality, &title, "GroupU", 13, false,
        )
        .await
        .unwrap();
        ryokan::models::episode_tags::mark_completed(&state.db, series_id, &[ep])
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO grabbed_torrents \
             (hash, torrent_name, series_id, episode_numbers, automatic, state) \
             VALUES (?, ?, ?, ?, 1, 'imported')",
        )
        .bind(format!("{:040x}", 0x7000 + i64::from(ep)))
        .bind(&title)
        .bind(series_id)
        .bind(format!("[{ep}]"))
        .execute(&state.db)
        .await
        .unwrap();
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, ep, true)
            .await
            .unwrap();
    }
    (state, series_id, client, root)
}

#[tokio::test]
async fn only_a_release_that_says_bluray_replaces_2160p_files_ryokan_chose() {
    // The untagged pack reads as BluRay for the show's age alone. Neither the
    // sweep nor the series search takes it, and ranked first, as the
    // preferred group's, neither it nor a web release hides the BluRay behind.
    const UNTAGGED: (&str, u64) = ("[GroupA] Ceiling Show - 01-03 [1080p AV1]", 0x8861);
    const BD: (&str, u64) = ("[GroupB] Ceiling Show - 01-03 [BD 1080p AV1]", 0x8862);
    const WEB_02: (&str, u64) = ("[GroupA] Ceiling Show - 02 [WEB-DL 1080p]", 0x8863);
    const BD_02: (&str, u64) = ("[GroupB] Ceiling Show - 02 [BD 1080p AV1]", 0x8864);
    let _gate = ENV_LOCK.lock().await;
    let cfg = Config {
        preferred_groups: "GroupA".into(),
        ..default_config()
    };
    for (n, (offered, taken)) in [
        (vec![UNTAGGED], None),
        (vec![BD], Some(BD)),
        (vec![UNTAGGED, BD], Some(BD)),
        (vec![WEB_02, BD_02], Some(BD_02)),
    ]
    .into_iter()
    .enumerate()
    {
        let _nyaa = nyaa_listing(&offered).await;
        let expected: Vec<String> = taken.iter().map(|(_, n)| format!("{n:040x}")).collect();
        let hashes = |client: &AutoSearchRecordingClient| -> Vec<String> {
            client.add_calls().into_iter().map(|c| c.1).collect()
        };
        let id = 9950 + 2 * n as i64;

        let (state, _, client, _root) = series_with_2160p_files(id, cfg.clone()).await;
        ryokan::services::upgrade::run_once(&state)
            .await
            .expect("the sweep runs");
        assert_eq!(
            hashes(&client),
            expected,
            "sweep of {offered:?}\n{}",
            dump_logs(&state.db).await
        );

        let (state, series_id, client, _root) = series_with_2160p_files(id + 1, cfg.clone()).await;
        let report = search_series(&state, series_id).await;
        assert_eq!(
            hashes(&client),
            expected,
            "series search of {offered:?}: {report:?}\n{}",
            dump_logs(&state.db).await
        );
    }
    unset_nyaa_base();
}

// ─── A Seerr request's search ────────────────────────────────────

/// Seerr asks for the current season of One Piece, which the library keeps
/// at None. AniList has one entry for all of it, and its episode 1 search
/// finds a TV special (`https://nyaa.si/view/726102`).
#[tokio::test]
async fn a_seerr_request_for_one_season_of_one_piece_searches_that_season() {
    use ryokan::services::anibridge;
    use tower::ServiceExt;
    const KEY: &str = "test-sonarr-key-one-season";
    const SPECIAL: &str = "[HorribleSubs] One Piece - Episode of Sabo - 01 [1080p].mkv";

    let _gate = ENV_LOCK.lock().await;
    let server = MockServer::start().await;
    let page = nyaa_results_page(&format!(
        "{}{}",
        nyaa_row(
            "973c46cb76055156b7aa03d6d368d5014e0eca29",
            726102,
            SPECIAL,
            "2.4 GiB",
            40,
        ),
        nyaa_row(
            "1156115611561156115611561156115611561156",
            99156,
            "[Group] One Piece - 1156 (1080p) [WEB].mkv",
            "1.4 GiB",
            80,
        ),
    ));
    Mock::given(method("GET"))
        .and(path("/"))
        .and(query_param("page", "rss"))
        .respond_with(ResponseTemplate::new(200).set_body_string(page))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    set_provider_bases(&server.uri());
    anibridge::seed_mappings_for_tests(include_str!("fixtures/anibridge_seerr_seasons.json")).await;

    let state = build_state().await;
    let db = state.db.clone();
    ryokan::test_support::seed_sonarr_enabled(&db, KEY).await;
    let id = ryokan::test_support::seed_series(&db, 21, "ONE PIECE").await;
    sqlx::query("UPDATE series SET status = 'RELEASING', monitor_mode = 'none' WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    let detail = AnimeDetail {
        status: "RELEASING".into(),
        episodes: None,
        season_year: Some(1999),
        end_year: None,
        next_airing_episode: Some(1181),
        next_airing_at: Some(4_000_000_000),
        ..detail_for(21, "ONE PIECE")
    };
    ryokan::models::metadata_cache::upsert(&db, id, 21, None, &detail)
        .await
        .unwrap();
    let client = install_recording_default_torrent_client(&state).await;

    let seasons: Vec<serde_json::Value> = (0..=23)
        .map(|n| serde_json::json!({"seasonNumber": n, "monitored": n == 23}))
        .collect();
    let request = serde_json::json!({
        "tvdbId": 81797,
        "title": "One Piece",
        "seasons": seasons,
        "monitored": true,
        "seriesType": "anime",
        "addOptions": {"ignoreEpisodesWithFiles": true, "searchForMissingEpisodes": true},
    });
    let response = ryokan::test_support::sonarr_router(state)
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/v3/series")
                .header("x-api-key", KEY)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(request.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);

    let monitored = ryokan::models::monitoring::get_monitored_episode_numbers(&db, id)
        .await
        .unwrap();
    assert_eq!(monitored.first(), Some(&1156), "{} on", monitored.len());
    assert!(monitored.contains(&1180));

    let calls = wait_for_add_calls(&client, 1).await;
    let logs = dump_logs(&db).await;
    assert_eq!(calls.len(), 1, "{logs}");
    assert!(calls[0].1.starts_with("1156"), "{calls:?}");
    assert!(logs.contains("| 25 target(s), allow_batch=true"), "{logs}");
    unset_nyaa_base();
    unset_provider_bases();
}

// ─── The release a file came from ──────────────────────────────────

/// Real batches of Jujutsu Kaisen's first season, none naming its source.
/// The show ended in 2021, so a search takes each for a BluRay.
const SSA_BATCH: (&str, u64) = ("[SSA] Jujutsu Kaisen (1-24) [1080p][Batch]", 0x9101);
const SSA_HEVC_BATCH: (&str, u64) = ("[SSA] Jujutsu Kaisen (1-24) [1080p HEVC] [Batch]", 0x9102);
const RIP_TIME_BATCH: (&str, u64) = (
    "[Rip Time] Jujutsu kaisen - 1-24 [1080p][Multiple Subtitle]",
    0x9103,
);
const BD_BATCH: (&str, u64) = ("[GroupB] Jujutsu Kaisen (1-24) [BD 1080p][Batch]", 0x9104);

/// Jujutsu Kaisen with episodes 1 and 2 on disk from [`SSA_BATCH`], as its
/// import left them: AAC audio, so WEB-1080p. The two groups outrank others.
async fn ssa_files_on_disk(
    anilist_id: i64,
) -> (
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    const EVIDENCE: &str = r#"[{"source":"BluRay","confidence":0.65,"origin":"temporal","detail":"finished 1+ year ago + batch"},{"source":"Web","confidence":0.85,"origin":"ffprobe","detail":"AAC audio without lossless track"}]"#;
    let title = "Jujutsu Kaisen";
    let (state, series_id, client, root) = series_on_disk(
        anilist_id,
        title,
        &[(1, "(1080p)"), (2, "(1080p)")],
        Config {
            preferred_groups: "SSA, Rip Time".into(),
            ..default_config()
        },
    )
    .await;
    sqlx::query(
        "UPDATE series SET episodes = 24, season_year = 2020, end_year = 2021 WHERE id = ?",
    )
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    let detail = AnimeDetail {
        episodes: Some(24),
        season_year: Some(2020),
        end_year: Some(2021),
        ..detail_for(anilist_id, title)
    };
    ryokan::models::metadata_cache::upsert(&state.db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    let grab = ryokan::models::grabbed_torrents::record_grab(
        &state.db,
        &format!("{:040x}", SSA_BATCH.1),
        SSA_BATCH.0,
        series_id,
        &(1..=24).collect::<Vec<i32>>(),
        true,
    )
    .await
    .unwrap()
    .unwrap();
    ryokan::test_support::mark_imported(&state.db, grab)
        .await
        .unwrap();
    for episode in [1, 2] {
        sqlx::query(
            "INSERT INTO episode_quality_tags \
             (series_id, episode_number, quality_tag, release_title, release_group, source, \
              resolution, classification_confidence, classification_evidence, state) \
             VALUES (?, ?, 'WEB-1080p', ?, 'SSA', 'Web', '1080p', 1.0, ?, 'completed')",
        )
        .bind(series_id)
        .bind(episode)
        .bind(SSA_BATCH.0)
        .bind(EVIDENCE)
        .execute(&state.db)
        .await
        .unwrap();
        ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, episode, true)
            .await
            .unwrap();
    }
    (state, series_id, client, root)
}

/// Nyaa listing `rows`, their pages read before with nothing said there, so
/// no page is asked for.
async fn nyaa_listing_with_blank_pages(db: &sqlx::SqlitePool, rows: &[(&str, u64)]) -> MockServer {
    for (_, n) in rows {
        ryokan::models::nyaa_description_cache::upsert(db, &format!("{n:040x}"), "").await;
    }
    nyaa_listing(rows).await
}

#[tokio::test]
async fn the_sweep_does_not_grab_a_files_own_release_again() {
    let _gate = ENV_LOCK.lock().await;
    let (state, _series_id, client, _root) = ssa_files_on_disk(9996).await;
    let edited = ("[SSA] Jujutsu Kaisen (1-24) [BD 1080p][Batch]", SSA_BATCH.1);
    // Its own release, two that are no more a BluRay than it, and its own
    // under the title an edit could give it.
    for rows in [
        [SSA_BATCH, SSA_HEVC_BATCH, RIP_TIME_BATCH],
        [edited, SSA_HEVC_BATCH, RIP_TIME_BATCH],
    ] {
        let _nyaa = nyaa_listing_with_blank_pages(&state.db, &rows).await;
        let summary = ryokan::services::upgrade::run_once(&state)
            .await
            .expect("the sweep runs");
        assert_eq!(summary.episodes_checked, 2);
        assert_eq!(
            client.add_calls(),
            Vec::<(String, String)>::new(),
            "{rows:?}\n{}",
            dump_logs(&state.db).await
        );
    }

    // None of them hides the BluRay ranked behind them.
    let _nyaa = nyaa_listing_with_blank_pages(
        &state.db,
        &[SSA_BATCH, SSA_HEVC_BATCH, RIP_TIME_BATCH, BD_BATCH],
    )
    .await;
    ryokan::services::upgrade::run_once(&state)
        .await
        .expect("the sweep runs");
    let added: Vec<String> = client.add_calls().into_iter().map(|(_, h)| h).collect();
    assert_eq!(
        added,
        [format!("{:040x}", BD_BATCH.1)],
        "{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn a_series_search_does_not_grab_a_files_own_release_again() {
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, client, _root) = ssa_files_on_disk(9996).await;
    for (rows, why) in [
        (vec![SSA_BATCH], "Existing file is from this release"),
        (
            vec![SSA_HEVC_BATCH, RIP_TIME_BATCH],
            "The release does not say it is a BluRay",
        ),
    ] {
        let _nyaa = nyaa_listing_with_blank_pages(&state.db, &rows).await;
        let report = search_series(&state, series_id).await;
        assert!(
            report.grabbed.is_empty() && client.add_calls().is_empty(),
            "{report:?}\n{}",
            dump_logs(&state.db).await
        );
        assert_eq!(
            report.skipped,
            [format!("Episode 1: {why}"), format!("Episode 2: {why}")]
        );
    }

    let _nyaa = nyaa_listing_with_blank_pages(
        &state.db,
        &[SSA_BATCH, SSA_HEVC_BATCH, RIP_TIME_BATCH, BD_BATCH],
    )
    .await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [BD_BATCH.0],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn the_sweep_leaves_a_file_whose_resolution_could_not_be_read() {
    // With no ffprobe, or a file it cannot read, the scan has the show's
    // dates alone: WEB by guess, no resolution. That is not a lower one.
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let title = "Jujutsu Kaisen";
    let year = ryokan::services::datetime::today().year();
    for release in [
        "[Erai-raws] Jujutsu Kaisen - 03 [1080p CR WEB-DL AVC AAC][MultiSub][93F5CC80]",
        "[GroupB] Jujutsu Kaisen - 03 (480p)",
    ] {
        let (state, series_id, client, root) =
            series_on_disk(9997, title, &[], default_config()).await;
        std::fs::write(
            root.path()
                .join(title)
                .join("Jujutsu Kaisen - S01E03 - About The Culling Game.mkv"),
            b"x",
        )
        .unwrap();
        sqlx::query("UPDATE series SET season_year = ?1, end_year = ?1 WHERE id = ?2")
            .bind(year)
            .bind(series_id)
            .execute(&state.db)
            .await
            .unwrap();
        let detail = AnimeDetail {
            season_year: Some(year),
            end_year: Some(year),
            ..detail_for(9997, title)
        };
        ryokan::models::metadata_cache::upsert(&state.db, series_id, 9997, None, &detail)
            .await
            .unwrap();
        ryokan::services::post_processing::scan_library_for_unclassified(&state).await;
        let row: (String, String) = sqlx::query_as(
            "SELECT source, resolution FROM episode_quality_tags WHERE series_id = ?",
        )
        .bind(series_id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(row, ("Web".to_string(), "Unknown".to_string()));

        let _nyaa = nyaa_listing_with_blank_pages(&state.db, &[(release, 0x9301)]).await;
        ryokan::services::upgrade::run_once(&state)
            .await
            .expect("the sweep runs");
        assert_eq!(
            client.add_calls(),
            Vec::<(String, String)>::new(),
            "{release}\n{}",
            dump_logs(&state.db).await
        );
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn a_batch_whose_page_says_it_is_a_bluray_is_an_upgrade() {
    // The title names no source and the show's age says BluRay. What decides
    // is the release's own page, which the sweep and the search read.
    let _gate = ENV_LOCK.lock().await;
    set_provider_bases("http://127.0.0.1:9");
    let batch = (
        "[GroupB] Jujutsu Kaisen (1-24) [1080p HEVC x265 10Bit][AAC] (Batch)",
        0x9201,
    );
    // The last is what ASW's web batches say.
    let mention =
        "| Source | Video |\n| SubsPlease | HEVC |\n### Main account with blu-ray encodes";
    for (by_sweep, said, taken) in [
        (true, "Video Source: BDMV", true),
        (false, "Video Source: BDMV", true),
        (true, mention, false),
        (false, mention, false),
    ] {
        let (state, series_id, client, _root) = ssa_files_on_disk(9996).await;
        // A listing whose links lead to the mock, so the page is asked for.
        let nyaa = MockServer::start().await;
        let row = nyaa_row(
            &format!("{:040x}", batch.1),
            batch.1,
            batch.0,
            "2.0 GiB",
            40,
        );
        let listing = nyaa_results_page(&row.replace("https://nyaa.si", &nyaa.uri()));
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(Listing(listing))
            .mount(&nyaa)
            .await;
        set_nyaa_base(&nyaa.uri());
        Mock::given(method("GET"))
            .and(path(format!("/view/{}", batch.1)))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                "<html><body><div id=\"torrent-description\">{said}</div></body></html>"
            )))
            .expect(1)
            .mount(&nyaa)
            .await;
        if by_sweep {
            ryokan::services::upgrade::run_once(&state)
                .await
                .expect("the sweep runs");
        } else {
            search_series(&state, series_id).await;
        }
        let added: Vec<String> = client.add_calls().into_iter().map(|(_, h)| h).collect();
        let wanted: Vec<String> = taken
            .then(|| format!("{:040x}", batch.1))
            .into_iter()
            .collect();
        assert_eq!(
            added,
            wanted,
            "by_sweep={by_sweep}, {said}\n{}",
            dump_logs(&state.db).await
        );
    }
    unset_nyaa_base();
}

/// The files are episodes of a WEB release, and a batch that never says what
/// it is reads as a BluRay by the show's age.
#[tokio::test]
async fn the_sweep_takes_no_bluray_by_guess_over_known_web_files() {
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, client, _root) = ssa_files_on_disk(9996).await;
    for episode in [1, 2] {
        sqlx::query(
            "UPDATE episode_quality_tags SET release_title = ?, release_group = 'SubsPlease', \
             classification_evidence = ? WHERE series_id = ? AND episode_number = ?",
        )
        .bind(format!("[SubsPlease] Jujutsu Kaisen - {episode:02} (1080p)"))
        .bind(
            r#"[{"source":"Web","confidence":0.95,"origin":"group","detail":"group table: SubsPlease"}]"#,
        )
        .bind(series_id)
        .bind(episode)
        .execute(&state.db)
        .await
        .unwrap();
    }
    for (rows, grabbed) in [
        (vec![RIP_TIME_BATCH], vec![]),
        (vec![RIP_TIME_BATCH, BD_BATCH], vec![BD_BATCH.1]),
    ] {
        let _nyaa = nyaa_listing_with_blank_pages(&state.db, &rows).await;
        ryokan::services::upgrade::run_once(&state)
            .await
            .expect("the sweep runs");
        let added: Vec<String> = client.add_calls().into_iter().map(|(_, h)| h).collect();
        let expected: Vec<String> = grabbed.iter().map(|n| format!("{n:040x}")).collect();
        assert_eq!(added, expected, "{rows:?}\n{}", dump_logs(&state.db).await);
    }
    unset_nyaa_base();
}

// ─── A film no release names ───────────────────────────────────────

/// Relation, AniList id, romaji and English title, format, episodes.
type Relative = (
    &'static str,
    i64,
    &'static str,
    &'static str,
    &'static str,
    Option<i32>,
);

/// A missing, monitored one-episode entry with these titles and relations.
async fn single_entry(
    anilist_id: i64,
    romaji: &str,
    synonyms: &[&str],
    relations: &[Relative],
) -> (
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    single_entry_in_english(anilist_id, romaji, "", synonyms, relations).await
}

/// `single_entry` with an English title.
async fn single_entry_in_english(
    anilist_id: i64,
    romaji: &str,
    english: &str,
    synonyms: &[&str],
    relations: &[Relative],
) -> (
    AppState,
    i64,
    std::sync::Arc<AutoSearchRecordingClient>,
    tempfile::TempDir,
) {
    let (state, series_id, client, root) =
        series_on_disk(anilist_id, "Film", &[], default_config()).await;
    make_film(&state, series_id, anilist_id, romaji).await;
    sqlx::query("UPDATE series SET title_romaji = ?, title_english = ? WHERE id = ?")
        .bind(romaji)
        .bind(english)
        .bind(series_id)
        .execute(&state.db)
        .await
        .unwrap();
    let related = |&(relation, id, romaji, english, format, episodes): &Relative| {
        ryokan::services::anilist::RelatedEntry {
            id,
            id_mal: None,
            title_romaji: romaji.into(),
            title_english: english.into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: format.into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes,
            relation_type: relation.into(),
            season_year: None,
            media_type: "ANIME".into(),
        }
    };
    let detail = AnimeDetail {
        format: "MOVIE".into(),
        episodes: Some(1),
        title_english: english.into(),
        synonyms: synonyms.iter().map(|s| s.to_string()).collect(),
        relations: relations.iter().map(related).collect(),
        ..detail_for(anilist_id, romaji)
    };
    ryokan::models::metadata_cache::upsert(&state.db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, series_id, 1, true)
        .await
        .unwrap();
    (state, series_id, client, root)
}

const CONAN_OVA: &str = "Detective Conan OVA 1 - Conan vs Kid vs Yaiba";
const CONAN_FILM: &str = "[GroupB] Meitantei Conan - Shikkoku no Sniper [1080p]";

/// No release names the film, so the search goes on to pieces of its titles,
/// and "Conan vs. Kid" is in an OVA's name too. The film's own subtitle
/// still finds it.
#[tokio::test]
async fn a_piece_of_a_films_title_takes_no_other_entrys_release() {
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, client, _root) = single_entry(
        9786,
        "Meitantei Conan: Conan vs. Kid - Shikkoku no Sniper",
        &["Detective Conan: Conan vs. Kid - Jet Black Sniper"],
        &[("PARENT", 235, "Meitantei Conan", "Case Closed", "TV", None)],
    )
    .await;

    let _nyaa = nyaa_listing(&[(CONAN_OVA, 0x9201)]).await;
    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty() && client.add_calls().is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );

    let _nyaa = nyaa_listing(&[(CONAN_OVA, 0x9201), (CONAN_FILM, 0x9202)]).await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [CONAN_FILM],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

const DBZ_SPECIALS: &str = "[Anime Time] Dragon Ball Z SP 1 & 2 (Colour Corrected) V2 [SoM] [BD] [Dual Audio] [1080p][HEVC 10bit x265][AAC,AC3][Eng Sub] [Batch]";

/// The special's parent on AniList is Dragon Ball Super, so nothing says
/// "Dragon Ball Z" is a show's name.
#[tokio::test]
async fn a_specials_show_name_takes_no_other_release_of_the_show() {
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, client, _root) = single_entry(
        9787,
        "Dragon Ball Z: The Real 4-D at Super Tenkaichi Budokai",
        &[],
        &[(
            "PARENT",
            21175,
            "Dragon Ball Super",
            "Dragon Ball Super",
            "TV",
            None,
        )],
    )
    .await;
    let _nyaa = nyaa_listing(&[
        (DBZ_SPECIALS, 0x9301),
        (
            "Dragon Ball Z Movie 13 Remaster [Colors Corrected V1] (Bluray 1080p x265 10Bit Opus 2.0 Multi)",
            0x9302,
        ),
    ])
    .await;
    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty() && client.add_calls().is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

/// A film cut from a series has the series' subtitle, so its other pieces
/// are the show's names: they took its weekly episodes and season packs.
#[tokio::test]
async fn a_film_takes_no_episode_of_the_show_it_was_cut_from() {
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, client, _root) = single_entry(
        176299,
        "Uma Musume: Pretty Derby - ROAD TO THE TOP Movie",
        &[
            "Uma Musume: Pretty Derby RTTT",
            "Umamusume: Pretty Derby - Road to the Top Theatrical Cut",
        ],
        &[
            (
                "ALTERNATIVE",
                148370,
                "Uma Musume: Pretty Derby - ROAD TO THE TOP",
                "Umamusume: Pretty Derby - Road to the Top",
                "ONA",
                Some(4),
            ),
            (
                "SEQUEL",
                172420,
                "Uma Musume: Pretty Derby - Shin Jidai no Tobira",
                "Umamusume: Pretty Derby - Beginning of a New Era",
                "MOVIE",
                Some(1),
            ),
        ],
    )
    .await;
    for title in [
        "[SubsPlease] Uma Musume - Pretty Derby S3 - 09 (1080p) [54FFFDCB].mkv",
        // The number is one the film could have.
        "[Group] Uma Musume - Pretty Derby S3 - 01 (1080p)",
        "[Okay-Subs] Uma Musume Pretty Derby S3 (BD 1080p) | Umamusume",
    ] {
        let _nyaa = nyaa_listing(&[(title, 0x9401)]).await;
        let report = search_series(&state, series_id).await;
        assert!(
            report.grabbed.is_empty() && client.add_calls().is_empty(),
            "{title}\n{report:?}\n{}",
            dump_logs(&state.db).await
        );
    }
    unset_nyaa_base();
}

/// The film follows an OVA series whose name is the first half of its own, so
/// a pack of the OVAs matches by name and none of its files is the film.
#[tokio::test]
async fn a_film_takes_no_run_of_the_ovas_it_follows() {
    const OVAS: &str = "[TOMA] Armitage III OVA 1-4 MKV";
    const FILM: &str = "Armitage III Dual-Matrix (Dual Audio and SRT File)";
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, client, _root) = single_entry_in_english(
        492,
        "Armitage III: DUAL-MATRIX",
        "Armitage III: Dual Matrix",
        &["Amiteeji the Third Gekijouban"],
        &[(
            "PREQUEL",
            1079,
            "Armitage III",
            "Armitage III",
            "OVA",
            Some(4),
        )],
    )
    .await;

    let _nyaa = nyaa_listing(&[(OVAS, 0x9701)]).await;
    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty() && client.add_calls().is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );

    let _nyaa = nyaa_listing(&[(OVAS, 0x9701), (FILM, 0x9702)]).await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [FILM],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

/// Groups leave "1st STAGE" out, so "Steel Ball Run" does name the first
/// part, which is one episode. The numbers after it are the second part's.
#[tokio::test]
async fn a_one_episode_part_takes_no_later_episode() {
    const FIRST: &str = "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E01 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]";
    const FIFTH: &str =
        "[Some-Stuffs] Steel Ball Run - JoJo's Bizarre Adventure 05 (1080p) [A96A9DB2]";
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, client, _root) = single_entry(
        190327,
        "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
        &["JoJo's Bizarre Adventure: Part 7–Steel Ball Run"],
        &[
            (
                "PREQUEL",
                146722,
                "JoJo no Kimyou na Bouken: Stone Ocean Part 2",
                "JoJo's Bizarre Adventure: STONE OCEAN Part 2",
                "ONA",
                Some(26),
            ),
            (
                "SEQUEL",
                210482,
                "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE",
                "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE",
                "ONA",
                Some(11),
            ),
        ],
    )
    .await;

    let _nyaa = nyaa_listing(&[(FIFTH, 0x9501)]).await;
    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty() && client.add_calls().is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );

    let _nyaa = nyaa_listing(&[(FIFTH, 0x9501), (FIRST, 0x9502)]).await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [FIRST],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

/// MAL's name for the special holds its season. The season's pack is no
/// release of it, and it was the one release found while the special's own
/// was blocklisted or missing from the listing.
#[tokio::test]
async fn a_special_named_after_its_season_takes_no_pack_of_it() {
    const SEASON: &str = "[Asakura] That Time I Got Reincarnated as a Slime (2018) - S03 v2 (BD 1080p HEVC x265 FLAC 2.0) | Tensei shitara Slime Datta Ken 3rd Season | 転生したらスライムだった件 (2024)";
    const SPECIAL: &str = "[Asakura] That Time I Got Reincarnated as a Slime (2018) - S00E13-E14 v2 - Digression (BD 1080p HEVC x265 FLAC 2.0) | Diablo's Journal | Luminus Memories | Tensei shitara Slime Datta Ken 3rd Season: Kanwa - Diablo Nikki | 転生したらスライムだった件";
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, client, _root) = single_entry_in_english(
        9788,
        "Tensei shitara Slime Datta Ken 3rd Season: Kanwa - Diablo Nikki",
        "That Time I Got Reincarnated as a Slime Season 3: Digression - Diablo's Journal",
        &[],
        &[(
            "FULL_STORY",
            116742,
            "Tensei shitara Slime Datta Ken 2nd Season Part 2",
            "That Time I Got Reincarnated as a Slime Season 2 Part 2",
            "TV",
            Some(12),
        )],
    )
    .await;

    let _nyaa = nyaa_listing(&[(SEASON, 0x9601)]).await;
    let report = search_series(&state, series_id).await;
    assert!(
        report.grabbed.is_empty() && client.add_calls().is_empty(),
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );

    let _nyaa = nyaa_listing(&[(SEASON, 0x9601), (SPECIAL, 0x9602)]).await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [SPECIAL],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

/// Groups number a set of films. The number is then the film's place in the
/// set, not a later episode's: beside its own name, or in the alternate
/// title a user gives it.
#[tokio::test]
async fn a_film_of_a_numbered_set_is_found_by_its_number() {
    const BY_NAME: &str = "[Group] Kara no Kyoukai - 05 - Mujun Rasen [BD 1080p FLAC 5.1]";
    const BY_NUMBER: &str = "[Group] Kara no Kyoukai - 05 [BD 1080p]";
    const THE_NEXT: &str = "[Group] Kara no Kyoukai - 06 [BD 1080p]";
    let _gate = ENV_LOCK.lock().await;
    for (alternate, listed, taken) in [
        ("", BY_NAME, Some(BY_NAME)),
        ("", BY_NUMBER, None),
        ("Kara no Kyoukai - 05", BY_NUMBER, Some(BY_NUMBER)),
        ("Kara no Kyoukai - 05", THE_NEXT, None),
    ] {
        let (state, series_id, _client, _root) = single_entry(
            4282,
            "Kara no Kyoukai: Mujun Rasen",
            &[],
            &[
                (
                    "PREQUEL",
                    4280,
                    "Kara no Kyoukai: Garan no Dou",
                    "the Garden of sinners Chapter 4: garan-no-dou. (The Hollow Shrine)",
                    "MOVIE",
                    Some(1),
                ),
                (
                    "SEQUEL",
                    5204,
                    "Kara no Kyoukai: Boukyaku Rokuon",
                    "the Garden of sinners Chapter 6: Fairy Tale. (Oblivion Recording)",
                    "MOVIE",
                    Some(1),
                ),
            ],
        )
        .await;
        sqlx::query("UPDATE series SET alternate_titles = ? WHERE id = ?")
            .bind(alternate)
            .bind(series_id)
            .execute(&state.db)
            .await
            .unwrap();
        let _nyaa = nyaa_listing(&[(listed, 0x9601)]).await;
        let report = search_series(&state, series_id).await;
        assert_eq!(
            grabbed_titles(&report),
            Vec::from_iter(taken),
            "{alternate:?} and {listed}\n{report:?}\n{}",
            dump_logs(&state.db).await
        );
    }
    unset_nyaa_base();
}

/// An extra episode that is an entry of its own. The number is its place in
/// the show, and its own name says which it is.
#[tokio::test]
async fn an_extra_episode_is_found_by_its_own_name() {
    const RELEASE: &str =
        "[Arid] Steins;Gate 0 - 24 - Valentine`s of Crystal Polymorphism - Bittersweet Intermedio";
    let _gate = ENV_LOCK.lock().await;
    let (state, series_id, _client, _root) = single_entry(
        104174,
        "Steins;Gate 0: Kesshou Takei no Valentine - Bittersweet Day",
        &["Steins;Gate 0: Valentine's of Crystal Polymorphism -Bittersweet Intermedio-"],
        &[(
            "PARENT",
            21127,
            "Steins;Gate 0",
            "Steins;Gate 0",
            "TV",
            Some(23),
        )],
    )
    .await;
    let _nyaa = nyaa_listing(&[(RELEASE, 0x9701)]).await;
    let report = search_series(&state, series_id).await;
    assert_eq!(
        grabbed_titles(&report),
        [RELEASE],
        "{report:?}\n{}",
        dump_logs(&state.db).await
    );
    unset_nyaa_base();
}

/// Search batch for `target` in a fresh library, with one torznab indexer
/// that answers every search with `title`: how many releases it grabbed.
/// `others` are the relatives, each in the library as well when flagged.
async fn batch_search_grabs(
    title: &str,
    target: &AnimeDetail,
    others: &[(&AnimeDetail, &str, bool)],
) -> usize {
    let tracker = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(torznab_items(&[(title, format!("{:040x}", 0x99))])),
        )
        .mount(&tracker)
        .await;
    let state = build_state().await;
    let library = std::iter::once(target).chain(others.iter().filter(|o| o.2).map(|o| o.0));
    let mut target_id = None;
    for detail in library {
        let id =
            ryokan::test_support::seed_series(&state.db, detail.id, &detail.title_romaji).await;
        ryokan::models::metadata_cache::upsert(&state.db, id, detail.id, None, detail)
            .await
            .unwrap();
        target_id.get_or_insert(id);
    }
    let relatives: Vec<_> = others.iter().map(|o| (o.0, o.1)).collect();
    seed_relatives_in_caches(&state.db, target, &relatives).await;
    ryokan::models::config::save_config(&state.db, &default_config())
        .await
        .unwrap();
    add_torznab(&state, "Prowlarr", &tracker.uri()).await;
    let client = install_recording_default_torrent_client(&state).await;
    let _ = ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(target_id.expect("the target")),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await;
    client.add_calls().len()
}

/// A first season's pack that lists the film in it is still that season's.
#[tokio::test]
async fn a_first_seasons_pack_that_lists_the_film_is_still_its_own() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[]).await;
    let entry = |id: i64, romaji: &str, english: &str, format: &str, episodes: i32, year: i32| {
        let mut d = detail_for(id, romaji);
        d.title_english = english.into();
        d.format = format.into();
        d.episodes = Some(episodes);
        d.season_year = Some(year);
        d.end_year = Some(year);
        d
    };
    let series = entry(1, "Cowboy Bebop", "Cowboy Bebop", "TV", 26, 1998);
    let film = entry(
        5,
        "Cowboy Bebop: Tengoku no Tobira",
        "Cowboy Bebop: The Movie - Knockin' on Heaven's Door",
        "MOVIE",
        1,
        2001,
    );
    let title = "[Anime Chap] Cowboy Bebop (Complete Anime Collection) - Season 1, Specials &amp; Movie [BD 1080p] [Dual Audio] - {Batch}";
    let grabs = batch_search_grabs(title, &series, &[(&film, "SIDE_STORY", false)]).await;
    unset_nyaa_base();
    assert_eq!(grabs, 1);
}

/// A pack that lists its OVA is the series' and not the OVA's, both in the
/// library or not.
#[tokio::test]
async fn a_first_seasons_pack_that_lists_the_ova_is_not_grabbed_for_the_ova() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[]).await;
    let entry = |id: i64, romaji: &str, english: &str, format: &str, episodes: i32, year: i32| {
        let mut d = detail_for(id, romaji);
        d.title_english = english.into();
        d.format = format.into();
        d.episodes = Some(episodes);
        d.season_year = Some(year);
        d.end_year = Some(2015);
        d
    };
    let series = entry(
        20966,
        "Yamada-kun to 7-nin no Majo",
        "Yamada and the Seven Witches",
        "TV",
        12,
        2015,
    );
    let ova = entry(
        20740,
        "Yamada-kun to 7-nin no Majo (OVA)",
        "Yamada and the Seven Witches (OVA)",
        "OVA",
        2,
        2014,
    );
    let amagami = entry(8676, "Amagami SS", "Amagami SS", "TV", 25, 2010);
    let amagami_ova = entry(9117, "Amagami SS OVA", "", "OVA", 6, 2011);
    let fake = entry(
        166617,
        "Fate/strange Fake",
        "Fate/strange Fake",
        "TV",
        13,
        2015,
    );
    let dawn = entry(
        154966,
        "Fate/strange Fake: Whispers of Dawn",
        "Fate/strange Fake -Whispers of Dawn-",
        "SPECIAL",
        1,
        2015,
    );
    let mut wrong: Vec<String> = Vec::new();
    for (title, series, ova) in [
        (
            "[Group] Yamada-kun to 7-nin no Majo S01 + OVA [BD 1080p]",
            &series,
            &ova,
        ),
        (
            "[Group] Yamada-kun to 7-nin no Majo + OVA S01 [BD 1080p]",
            &series,
            &ova,
        ),
        (
            "[Group] Yamada-kun to 7-nin no Majo - S01+OVA [BD 1080p]",
            &series,
            &ova,
        ),
        (
            "[FLAV1N] Amagami SS - S01-S02+OVA (BD 1080p AV1 Opus) [Dual-Subs]",
            &amagami,
            &amagami_ova,
        ),
        (
            "[Ironclad] Fate strange Fake - S01+Movie [BD.1080p.AV1] | Fate/Strange Fake (Dual-Audio, Multi-Subs)",
            &fake,
            &dawn,
        ),
    ] {
        for both in [true, false] {
            for (target, other, relation, expected) in
                [(series, ova, "SIDE_STORY", 1), (ova, series, "PARENT", 0)]
            {
                let grabs = batch_search_grabs(title, target, &[(other, relation, both)]).await;
                if grabs != expected {
                    wrong.push(format!(
                        "{grabs} grabs for {}, both in the library: {both} | {title}",
                        target.title_romaji,
                    ));
                }
            }
        }
    }
    unset_nyaa_base();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A `S01` pack that fits a series and its remake alike is grabbed for neither
/// when both are in the library, and never for the older one: posted since
/// the remake began, it may be the remake's.
#[tokio::test]
async fn an_older_series_does_not_take_its_remakes_first_season() {
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[]).await;
    let entry = |id: i64, romaji: &str, english: &str, episodes: i32, years: (i32, i32)| {
        let mut d = detail_for(id, romaji);
        d.title_english = english.into();
        d.episodes = Some(episodes);
        d.season_year = Some(years.0);
        d.end_year = Some(years.1);
        d
    };
    let kenshin = [
        entry(
            45,
            "Rurouni Kenshin: Meiji Kenkaku Romantan",
            "Rurouni Kenshin",
            94,
            (1996, 1998),
        ),
        entry(
            142877,
            "Rurouni Kenshin: Meiji Kenkaku Romantan (2023)",
            "Rurouni Kenshin (2023)",
            24,
            (2023, 2023),
        ),
    ];
    let basket = [
        entry(120, "Fruits Basket", "Fruits Basket", 26, (2001, 2001)),
        entry(
            105334,
            "Fruits Basket: 1st Season",
            "Fruits Basket (2019)",
            25,
            (2019, 2019),
        ),
    ];
    let hunter = [
        entry(136, "HUNTER×HUNTER", "Hunter x Hunter", 62, (1999, 2001)),
        entry(
            11061,
            "HUNTER×HUNTER (2011)",
            "Hunter x Hunter (2011)",
            148,
            (2011, 2014),
        ),
    ];
    let mut wrong: Vec<String> = Vec::new();
    for (title, [old, new]) in [
        ("[Group] Rurouni Kenshin S01 [WEB 1080p]", &kenshin),
        (
            "Fruits.Basket.S01.v2.1080p.Blu-Ray.10-Bit.Dual-Audio.TrueHD.x265-iAHD",
            &basket,
        ),
        ("[Group] Fruits Basket S01 [BD 1080p][Dual Audio]", &basket),
        (
            "[Group] Hunter x Hunter S01 [BD 1080p][Dual Audio]",
            &hunter,
        ),
    ] {
        for (target, other) in [(old, new), (new, old)] {
            for both in [true, false] {
                let grabs =
                    batch_search_grabs(title, target, &[(other, "ALTERNATIVE", both)]).await;
                if grabs != usize::from(!both && target.id == new.id) {
                    wrong.push(format!(
                        "{grabs} grabs for the {} series, both in the library: {both} | {title}",
                        target.season_year.unwrap(),
                    ));
                }
            }
        }
    }
    unset_nyaa_base();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The pack of the two Stardust Crusaders cours as Prowlarr's Nyaa indexer
/// lists it with Sonarr compatibility on, which writes an `S01` into it. The
/// 2012 series and the 1993 OVA have no episode in it.
#[tokio::test]
async fn a_batch_search_takes_no_pack_of_others_with_prowlarrs_first_season_tag() {
    let _gate = ENV_LOCK.lock().await;
    let graph = franchise_graph("jojo");
    let details = franchise_details(&graph);
    let placements: Vec<(i64, i64, i32, Option<i32>)> = graph
        .tvdb
        .iter()
        .map(|r| (r.id, r.tvdb_id, r.season, r.episode_offset))
        .collect();
    let pack = "[HorribleSubs] JoJo's Bizarre Adventure S01  - Stardust Crusaders (1-48) [720p] (Unofficial Batch)";
    for id in [14719, 666] {
        let state = build_state().await;
        ryokan::services::anibridge::seed_tvdb_placements_for_tests(&placements).await;
        let own = details.iter().find(|d| d.id == id).unwrap().clone();
        let others = details.iter().filter(|d| d.id != id).cloned();
        let entries = std::iter::once(own).chain(others).collect();
        seed_franchise(&state, entries, &[]).await;
        let client = install_recording_default_torrent_client(&state).await;
        let server = nyaa_with(&[(pack, "20 Jun 2015")]).await;
        set_nyaa_base(&server.uri());
        let grabbed = batch_grabs(&state, id).await;
        assert!(grabbed.is_empty(), "{id}: {grabbed:?}");
        assert!(client.add_calls().is_empty(), "{id}");
    }
    unset_nyaa_base();
}

/// What the batch button did for Oshi no Ko's second season: the packs sent
/// to the client by info hash, each grab's recorded episodes, and the
/// message of a search that grabbed nothing.
struct BatchGrab {
    sent: Vec<String>,
    episodes: Vec<String>,
    refused: Option<String>,
}

/// Press "Search batch" for Oshi no Ko's second season with `offset`
/// episodes before it and the Episode numbering `setting`, while Nyaa lists
/// `packs` (title and seeders, the info hash counting up from 1). With
/// `curated`, the first pack is SeaDex's pick.
async fn batch_grab_of_oshi_no_ko_2(
    offset: i32,
    setting: &str,
    packs: &[(&str, i32)],
    curated: bool,
) -> (BatchGrab, AppState, AnimeDetail) {
    let rows: String = packs
        .iter()
        .zip(1..)
        .map(|((title, seeders), n)| nyaa_row(&format!("{n:040x}"), n, title, "14.0 GiB", *seeders))
        .collect();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(Listing(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    set_provider_bases("http://127.0.0.1:9");

    let state = build_state().await;
    let (series_id, detail) = seed_oshi_no_ko_2(&state.db, true).await;
    sqlx::query(
        "UPDATE series SET cumulative_prior_episodes = ?, episode_numbering = ? WHERE id = ?",
    )
    .bind(offset)
    .bind(setting)
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    ryokan::models::metadata_cache::upsert(&state.db, series_id, detail.id, None, &detail)
        .await
        .unwrap();
    ryokan::models::config::save_config(
        &state.db,
        &Config {
            seadex_enabled: curated,
            ..default_config()
        },
    )
    .await
    .unwrap();
    if curated {
        warm_seadex(&state.db, detail.id, &format!("{:040x}", 1), &[]).await;
    }
    let client = install_recording_default_torrent_client(&state).await;
    let refused = ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(series_id),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .err()
    .map(|(_, message)| message);
    let episodes = sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
        .fetch_all(&state.db)
        .await
        .unwrap();
    let sent = client.add_calls().into_iter().map(|(_, hash)| hash);
    let grab = BatchGrab {
        sent: sent.collect(),
        episodes,
        refused,
    };
    (grab, state, detail)
}

/// A pack of the season by its counted-on numbers. The season has 13
/// episodes, so 12 to 24 can't be its own.
const RUNS_PAST_THE_END: &str = "[Group] Oshi no Ko 2nd Season (12-24) (BD 1080p) [Batch]";
const OWN_NUMBERS: &str = "[Group] Oshi no Ko 2nd Season (01-13) (WEB 1080p) [Batch]";

/// The button grabbed a `12-24` pack whatever the offset, and its files `12`
/// and `13` were filed as the season's episodes 12 and 13.
#[tokio::test]
async fn the_batch_button_leaves_a_range_no_offset_explains() {
    use ryokan::services::auto_search::{BatchList, collect_scored_batches_for_target};
    let _gate = ENV_LOCK.lock().await;
    let first = format!("{:040x}", 1);
    let packs = [(RUNS_PAST_THE_END, 50)];

    // After a first season of 11 it is episodes 1 to 13.
    let (grab, ..) = batch_grab_of_oshi_no_ko_2(11, "", &packs, false).await;
    assert_eq!(grab.refused, None);
    assert_eq!(grab.sent, [first]);
    assert_eq!(grab.episodes, ["[1,2,3,4,5,6,7,8,9,10,11,12,13]"]);

    for (offset, setting, curated) in [
        (0, "", false),
        (12, "", false),
        (11, "anilist", false),
        // SeaDex picks the release, not its numbering.
        (12, "", true),
    ] {
        let case = format!("offset={offset} setting={setting:?} curated={curated}");
        let (grab, state, detail) =
            batch_grab_of_oshi_no_ko_2(offset, setting, &packs, curated).await;
        assert_eq!(grab.sent, Vec::<String>::new(), "{case}");
        assert_eq!(grab.episodes, Vec::<String>::new(), "{case}");
        // Counted on from 12, its first number is the season before's. A
        // SeaDex pick is not asked which seasons its title holds.
        let refused = if offset == 12 && !curated {
            format!(
                "1 batch release(s) held other seasons than this one, for example \
                 \"{RUNS_PAST_THE_END}\" (holds earlier seasons too). Interactive search still \
                 lists them."
            )
        } else {
            format!(
                "1 batch release(s) had an episode range that runs past the last episode of the \
                 season, for example \"{RUNS_PAST_THE_END}\". Interactive search still lists \
                 them."
            )
        };
        assert_eq!(grab.refused, Some(refused), "{case}");
        // A person's list still holds it.
        let listed = collect_scored_batches_for_target(
            &state.db,
            &detail,
            &default_config(),
            &SearchTarget::Single,
            &[],
            &state.indexers,
            BatchList::Interactive,
        )
        .await;
        let titles: Vec<_> = listed.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, [RUNS_PAST_THE_END], "{case}");
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn the_batch_button_goes_on_to_the_pack_in_the_seasons_own_numbers() {
    let _gate = ENV_LOCK.lock().await;
    let packs = [(RUNS_PAST_THE_END, 900), (OWN_NUMBERS, 3)];
    let (grab, ..) = batch_grab_of_oshi_no_ko_2(12, "", &packs, false).await;
    assert_eq!(grab.refused, None);
    assert_eq!(grab.sent, [format!("{:040x}", 2)]);
    assert_eq!(grab.episodes, ["[1,2,3,4,5,6,7,8,9,10,11,12,13]"]);
    unset_nyaa_base();
}

/// A pack one past the offset. It was filed as episodes 2 to 14 after twelve,
/// and as 14 to 26 with no offset.
const COUNTS_FROM_ELSEWHERE: &str = "[Group] Oshi no Ko 2nd Season (14-26) (BD 1080p) [Batch]";

#[tokio::test]
async fn the_batch_button_leaves_a_season_counted_from_another_number() {
    let _gate = ENV_LOCK.lock().await;
    let packs = [(COUNTS_FROM_ELSEWHERE, 50)];
    let (grab, ..) = batch_grab_of_oshi_no_ko_2(13, "", &packs, false).await;
    assert_eq!(grab.refused, None);
    assert_eq!(grab.episodes, ["[1,2,3,4,5,6,7,8,9,10,11,12,13]"]);

    for (offset, setting) in [(12, ""), (0, ""), (13, "anilist"), (12, "absolute")] {
        let (grab, ..) = batch_grab_of_oshi_no_ko_2(offset, setting, &packs, false).await;
        assert_eq!(grab.sent, Vec::<String>::new(), "{offset} {setting:?}");
        let message = grab.refused.expect("nothing was grabbed");
        assert!(message.contains(COUNTS_FROM_ELSEWHERE), "{message}");
    }
    // The season's own numbers rank behind it.
    let packs = [(COUNTS_FROM_ELSEWHERE, 900), (OWN_NUMBERS, 3)];
    let (grab, ..) = batch_grab_of_oshi_no_ko_2(12, "", &packs, false).await;
    assert_eq!(grab.sent, [format!("{:040x}", 2)]);
    unset_nyaa_base();
}

/// The episodes recorded for what `search` grabbed over episode 12 of Oshi no
/// Ko's second season, with `offset` episodes before it, while Nyaa lists
/// `title`. With `curated`, it is SeaDex's pick.
async fn grabbed_over_oshi_no_ko_2(
    search: OverFiles,
    offset: i32,
    title: &str,
    curated: bool,
) -> (Vec<String>, String) {
    let server = nyaa_listing(&[(title, 1)]).await;
    set_provider_bases("http://127.0.0.1:9");
    let state = build_state().await;
    let (series_id, detail) = seed_oshi_no_ko_2(&state.db, true).await;
    sqlx::query(
        "UPDATE series SET cumulative_prior_episodes = ?, cumulative_offset_known = 1, \
         status = 'FINISHED', folder_name = 'Oshi no Ko 2nd Season' WHERE id = ?",
    )
    .bind(offset)
    .bind(series_id)
    .execute(&state.db)
    .await
    .unwrap();
    ryokan::models::metadata_cache::upsert(&state.db, series_id, detail.id, None, &detail)
        .await
        .unwrap();
    if curated {
        warm_seadex(&state.db, detail.id, &format!("{:040x}", 1), &[]).await;
    }
    install_recording_default_torrent_client(&state).await;
    let cfg = Config {
        seadex_enabled: curated,
        ..default_config()
    };
    search.run(&state, series_id, 12, cfg).await;
    drop(server);
    let episodes = sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
        .fetch_all(&state.db)
        .await
        .unwrap();
    (episodes, dump_logs(&state.db).await)
}

/// Only the button judged a range against the season. The franchise's own
/// queries and SeaDex brought the same pack to the other searches.
#[tokio::test]
async fn a_search_over_files_leaves_a_range_no_offset_explains() {
    let _gate = ENV_LOCK.lock().await;
    let mut wrong = Vec::new();
    for (search, offset, title, curated, taken) in [
        (OverFiles::Sweep, 11, RUNS_PAST_THE_END, false, true),
        (OverFiles::Sweep, 12, RUNS_PAST_THE_END, false, false),
        (OverFiles::Sweep, 12, RUNS_PAST_THE_END, true, false),
        (OverFiles::Sweep, 0, RUNS_PAST_THE_END, true, false),
        (OverFiles::Sweep, 12, COUNTS_FROM_ELSEWHERE, false, false),
        // This one looks a missing offset up before it searches.
        (OverFiles::Series, 0, RUNS_PAST_THE_END, false, true),
        (OverFiles::Series, 12, RUNS_PAST_THE_END, false, false),
        (OverFiles::Series, 12, RUNS_PAST_THE_END, true, false),
        (OverFiles::Series, 12, COUNTS_FROM_ELSEWHERE, false, false),
    ] {
        let (episodes, logs) = grabbed_over_oshi_no_ko_2(search, offset, title, curated).await;
        let expected: &[&str] = if taken {
            &["[1,2,3,4,5,6,7,8,9,10,11,12,13]"]
        } else {
            &[]
        };
        if episodes != expected {
            wrong.push(format!(
                "{search:?} offset={offset} curated={curated} {title}: {episodes:?}\n{logs}"
            ));
        }
    }
    unset_nyaa_base();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// TITAN's last part is `S03E13` to `S03E22`.
#[tokio::test]
async fn the_batch_button_leaves_a_tagged_range_past_the_parts_end() {
    let _gate = ENV_LOCK.lock().await;
    let pack = |title, seeders| Pack {
        title,
        seeders,
        files: None,
    };
    for title in [
        "[Group] Attack on Titan S03E23-S03E29 [1080p] [Batch]",
        "[Group] Attack on Titan S03E21-S03E24 [1080p] [Batch]",
    ] {
        let pressed = press_search_batch(&TITAN, 3, &[pack(title, 900)]).await;
        assert_eq!(pressed.grabbed, Vec::<usize>::new());
        assert_eq!(
            pressed.refused,
            Some(format!(
                "1 batch release(s) had an episode range that runs past the last episode of the \
                 season, for example \"{title}\". Interactive search still lists them."
            ))
        );

        let own = pack("[Group] Attack on Titan S03E13-S03E22 [1080p] [Batch]", 3);
        let pressed = press_search_batch(&TITAN, 3, &[pack(title, 900), own]).await;
        assert_eq!(pressed.refused, None);
        assert_eq!(pressed.grabbed, [1]);
    }
}

/// A film's search asks a general indexer for all its Movies, and a
/// live-action film of the same year can be one word away.
#[tokio::test]
async fn a_one_word_film_leaves_the_live_action_film_of_its_year() {
    const OTHER: &str = "The.Bubble.2022.1080p.NF.WEB-DL.DDP5.1.Atmos.H.264-GRP";
    const OWN: &str = "Bubble.2022.1080p.NF.WEB-DL.DUAL.DDP5.1.H.264-GRP";
    let _gate = ENV_LOCK.lock().await;
    let _nyaa = nyaa_listing(&[]).await;
    for listed in [&[OTHER][..], &[OTHER, OWN]] {
        let (state, series_id, client, _root) = single_entry(145064, "Bubble", &[], &[]).await;
        sqlx::query("UPDATE series SET season_year = 2022, end_year = 2022 WHERE id = ?")
            .bind(series_id)
            .execute(&state.db)
            .await
            .unwrap();
        let detail = AnimeDetail {
            format: "MOVIE".into(),
            episodes: Some(1),
            season_year: Some(2022),
            end_year: Some(2022),
            ..detail_for(145064, "Bubble")
        };
        ryokan::models::metadata_cache::upsert(&state.db, series_id, 145064, None, &detail)
            .await
            .unwrap();
        let titles: Vec<(&str, String)> = listed
            .iter()
            .zip(0x4000..)
            .map(|(title, n)| (*title, format!("{n:040x}")))
            .collect();
        let tracker = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(ResponseTemplate::new(200).set_body_string(torznab_items(&titles)))
            .mount(&tracker)
            .await;
        add_torznab(&state, "Prowlarr", &tracker.uri()).await;

        let report = search_series(&state, series_id).await;
        assert_eq!(
            grabbed_titles(&report),
            listed[1..],
            "{report:?}\n{}",
            dump_logs(&state.db).await
        );
        assert_eq!(client.add_calls().len(), listed.len() - 1);
    }
    unset_nyaa_base();
}

/// The sequel's packs carry the first series' name. What tells them apart is
/// a season, a number behind the name, or another name after a bar.
#[tokio::test]
async fn the_batch_button_leaves_a_short_named_shows_sequel() {
    const EDGERUNNERS: [Part; 1] = [part(
        120377,
        "Cyberpunk: Edgerunners",
        "Cyberpunk: Edgerunners",
        10,
        2022,
        (1, 0),
    )];
    const SAMURAI_GIRLS: [Part; 1] = [part(
        8277,
        "Hyakka Ryouran: Samurai Girls",
        "Samurai Girls",
        12,
        2010,
        (1, 0),
    )];
    let _gate = ENV_LOCK.lock().await;
    let pack = |title| Pack {
        title,
        seeders: 40,
        files: None,
    };
    for (chain, others, own) in [
        (
            &EDGERUNNERS[..],
            &[
                "Cyberpunk Edgerunners 2 1080p NF WEB-DL DUAL DDP5.1 H.264-VARYG (Batch)",
                "Cyberpunk Edgerunners S02 1080p NF WEB-DL DUAL DDP5.1 H.264-VARYG (Dual-Audio, Batch)",
            ][..],
            "Cyberpunk Edgerunners S01 1080p NF WEB-DL DUAL DDP5.1 H.264-VARYG (Dual-Audio, Batch)",
        ),
        (
            &SAMURAI_GIRLS[..],
            &[
                "[GetItTwisted] Samurai Girls S00E14-E19 [BD Remux 1080p AVC FLAC Dual-Audio] | Hyakka Ryouran: Samurai Bride | Season 2 BD Specials",
            ][..],
            "Samurai Girls S01 1080p BluRay DUAL FLAC2.0 x264-GRP",
        ),
    ] {
        let mut packs: Vec<Pack> = others.iter().copied().map(pack).collect();
        let pressed = press_search_batch(chain, 0, &packs).await;
        assert_eq!(pressed.grabbed, Vec::<usize>::new(), "{others:?}");
        packs.push(pack(own));
        let pressed = press_search_batch(chain, 0, &packs).await;
        assert_eq!(
            pressed.grabbed,
            [others.len()],
            "{own}: {:?}",
            pressed.refused
        );
    }
}

/// The discs of the first Cat's Eye have the remake's name and say `Season 1`,
/// so only their years tell the two apart. Fairy Tail's last series still gets
/// its own pack, and its first the one whose years are its own.
#[tokio::test]
async fn the_batch_button_leaves_a_pack_over_before_the_series_began() {
    const FAIRY_TAIL: [Part; 3] = [
        part(6702, "FAIRY TAIL", "Fairy Tail", 175, 2009, (1, 0)),
        part(
            20626,
            "FAIRY TAIL (2014)",
            "Fairy Tail Series 2",
            102,
            2014,
            (5, 0),
        ),
        part(
            99749,
            "FAIRY TAIL (2018)",
            "Fairy Tail Final Season",
            51,
            2018,
            (8, 0),
        ),
    ];
    const CATS_EYE: [Part; 1] = [part(
        184718,
        "Cat's♥Eye (2025)",
        "Cat's Eye (2025)",
        12,
        2025,
        (1, 0),
    )];
    let _gate = ENV_LOCK.lock().await;
    let pack = |title, seeders| Pack {
        title,
        seeders,
        files: None,
    };
    const JUDAS: &str = "[Judas] Fairy Tail (2009-2014) (Seasons 1-8 + OVAs) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs] (Batch)";
    const DISCS: &str = "【BDMV】[キャッツ♥アイ] (CAT'S EYE) CAT'S♥EYE: Season 1 + 2 (1983-1984) (Discotek Media, US)";
    let own = "(unofficial)[HorribleSubs] Fairy Tail Final Season Batch 1080p";
    for (chain, at, packs, grabbed) in [
        (&FAIRY_TAIL[..], 2, vec![pack(JUDAS, 900)], vec![]),
        (&CATS_EYE[..], 0, vec![pack(DISCS, 900)], vec![]),
        // What is the series' own is still taken, the pack for the first one.
        (
            &FAIRY_TAIL[..],
            2,
            vec![pack(JUDAS, 900), pack(own, 3)],
            vec![1],
        ),
        (&FAIRY_TAIL[..], 0, vec![pack(JUDAS, 900)], vec![0]),
    ] {
        let pressed = press_search_batch(chain, at, &packs).await;
        let id = chain[at].id;
        assert_eq!(pressed.grabbed, grabbed, "{id}: {:?}", pressed.refused);
    }
}
