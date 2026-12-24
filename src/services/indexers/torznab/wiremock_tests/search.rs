//! `Indexer::search` wire shape: GET
//! `<base>?t=tvsearch&apikey=...&cat=5070&q=...`.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{TEST_API_KEY, new_fixture, new_fixture_newznab};
use crate::services::indexers::{Indexer, SearchQuery};

const SEARCH_BODY: &str = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>Synthetic.Show.S01E01</title>
  <guid>g1</guid>
  <enclosure url="https://server/dl/abc?apikey=KEY" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="20"/>
  <torznab:attr name="leechers" value="2"/>
  <torznab:attr name="infohash" value="ABCDEF1234567890"/>
  <torznab:attr name="category" value="5070"/>
</item>
</channel>
</rss>"#;

#[tokio::test]
async fn search_sends_tvsearch_with_anime_category_default() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("t", "tvsearch"))
        .and(query_param("apikey", TEST_API_KEY))
        .and(query_param("cat", "5070"))
        .and(query_param("q", "Test Show"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_BODY))
        .expect(1)
        .mount(&server)
        .await;

    let query = SearchQuery {
        q: "Test Show".to_string(),
        categories: Vec::new(), // defaults to 5070
        limit: None,
        offset: None,
    };
    let releases = client.search(&query).await.expect("search must succeed");
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].title, "Synthetic.Show.S01E01");
    assert_eq!(releases[0].seeders, Some(20));
    assert_eq!(releases[0].indexer_id, client.id(), "stamps caller's id");
    assert_eq!(
        releases[0].indexer_name, "Wiremock",
        "indexer_name must be stamped at parse time so it survives \
         dedup + into_search_result and reaches the interactive-search \
         UI's Indexer column. A regression here would silently render \
         the column blank for every torznab/newznab hit."
    );
}

#[tokio::test]
async fn newznab_search_stamps_indexer_name() {
    // Usenet hits carry the indexer's name for the interactive list's
    // Indexer column, as torrent hits do.
    let (server, client) = new_fixture_newznab().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("t", "tvsearch"))
        .and(query_param("apikey", TEST_API_KEY))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(
                SEARCH_BODY.replace("application/x-bittorrent", "application/x-nzb"),
            ),
        )
        .expect(1)
        .mount(&server)
        .await;

    let query = SearchQuery {
        q: "Test Show".to_string(),
        categories: Vec::new(),
        limit: None,
        offset: None,
    };
    let releases = client
        .search(&query)
        .await
        .expect("newznab search must succeed");
    assert_eq!(releases.len(), 1);
    assert_eq!(
        releases[0].indexer_name, "WiremockUsenet",
        "newznab parses to the same Release shape as torznab; the \
         indexer_name plumbing must work for both kinds."
    );
}

#[tokio::test]
async fn search_uses_csv_for_multiple_categories() {
    // One `cat=` joined with `,`, as the spec has it.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("cat", "5070,5080"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"<?xml version="1.0"?><rss><channel/></rss>"#),
        )
        .expect(1)
        .mount(&server)
        .await;

    let query = SearchQuery {
        q: "Test".to_string(),
        categories: vec![5070, 5080],
        limit: None,
        offset: None,
    };
    let _ = client.search(&query).await.expect("must succeed");
}

#[tokio::test]
async fn search_passes_limit_and_offset_when_set() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("limit", "25"))
        .and(query_param("offset", "50"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"<?xml version="1.0"?><rss><channel/></rss>"#),
        )
        .expect(1)
        .mount(&server)
        .await;

    let query = SearchQuery {
        q: "X".to_string(),
        categories: Vec::new(),
        limit: Some(25),
        offset: Some(50),
    };
    let _ = client.search(&query).await.expect("must succeed");
}

#[tokio::test]
async fn search_empty_q_omits_q_param() {
    // An empty query (the recent-items feed) sends no `q=` at all.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("t", "tvsearch"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"<?xml version="1.0"?><rss><channel/></rss>"#),
        )
        .expect(1)
        .mount(&server)
        .await;

    let query = SearchQuery::default();
    let releases = client.search(&query).await.expect("must succeed");
    assert!(releases.is_empty());
}

/// A tracker that reports no seeder counts is not one whose releases have
/// no seeders: the default minimum of 1 keeps the first and drops the
/// second.
#[tokio::test]
async fn the_minimum_leaves_a_release_with_no_seeder_count_alone() {
    use super::fixture::new_fixture_with_row;
    let item = |group: &str, attrs: &str| {
        format!(
            r#"<item>
  <title>[{group}] Death Note - 05 (BD 1080p).mkv</title>
  <guid>{group}</guid>
  <enclosure url="https://server/dl/{group}" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="category" value="5070"/>
  {attrs}
</item>"#
        )
    };
    let body = format!(
        r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>{}{}{}</channel></rss>"#,
        item("GroupA", ""),
        item(
            "GroupB",
            r#"<torznab:attr name="seeders" value="0"/><torznab:attr name="peers" value="3"/>"#
        ),
        item(
            "GroupC",
            r#"<torznab:attr name="seeders" value="12"/><torznab:attr name="peers" value="15"/>"#
        ),
    );
    let (server, client) = new_fixture_with_row(|row| row.min_seeders = 1).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    let releases = client.search(&SearchQuery::default()).await.unwrap();
    let kept: Vec<_> = releases
        .iter()
        .map(|r| (r.guid.as_str(), r.seeders, r.leechers))
        .collect();
    assert_eq!(kept, [("GroupA", None, 0), ("GroupC", Some(12), 3)]);
    // What the indexer has is not what is left of it.
    let (kept, answered) = client
        .search_counted(&SearchQuery::default())
        .await
        .unwrap();
    assert_eq!((kept.len(), answered), (2, 3));
}

/// The per-indexer categories override is sent as written, whatever
/// the series asked for.
#[tokio::test]
async fn configured_categories_override_the_request() {
    use super::fixture::new_fixture_with_row;
    let (server, client) =
        new_fixture_with_row(|row| row.categories = "6000,2000".to_string()).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("t", "tvsearch"))
        .and(query_param("cat", "6000,2000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_BODY))
        .expect(1)
        .mount(&server)
        .await;
    let query = SearchQuery {
        q: "Test Show".to_string(),
        categories: vec![5070],
        limit: None,
        offset: None,
    };
    client.search(&query).await.expect("search must succeed");
}

/// An indexer whose cached caps report only XXX is asked for XXX when
/// the series wants anime: what sukebei through Prowlarr looks like.
#[tokio::test]
async fn caps_without_the_requested_category_fall_back_to_what_the_indexer_has() {
    use super::fixture::new_fixture_with_row;
    let caps = r#"{"categories":[{"id":6000,"name":"XXX","subcategories":[]},{"id":125996,"name":"Adult Anime","subcategories":[]}],"search_modes":[],"max_limit":null,"default_limit":null}"#;
    let (server, client) = new_fixture_with_row(|row| row.caps_json = caps.to_string()).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("cat", "6000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_BODY))
        .expect(1)
        .mount(&server)
        .await;
    let query = SearchQuery {
        q: "Test Show".to_string(),
        categories: Vec::new(),
        limit: None,
        offset: None,
    };
    client.search(&query).await.expect("search must succeed");
}

/// A music tracker is not asked at all: its caps hold nothing that can
/// be video, and a request without a category would list everything.
#[tokio::test]
async fn an_indexer_with_no_video_category_is_not_searched() {
    use super::fixture::new_fixture_with_row;
    let caps = r#"{"categories":[{"id":3000,"name":"Audio","subcategories":[{"id":3040,"name":"Lossless","subcategories":[]}]}],"search_modes":[],"max_limit":null,"default_limit":null}"#;
    let (server, client) = new_fixture_with_row(|row| row.caps_json = caps.to_string()).await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_BODY))
        .expect(0)
        .mount(&server)
        .await;
    assert!(!client.is_searched());
    let query = SearchQuery {
        q: "Test Show".to_string(),
        categories: vec![5070],
        limit: None,
        offset: None,
    };
    assert!(client.search(&query).await.expect("no failure").is_empty());

    // Categories filled in by hand win.
    let (server, client) = new_fixture_with_row(|row| {
        row.caps_json = caps.to_string();
        row.categories = "3000".to_string();
    })
    .await;
    Mock::given(method("GET"))
        .and(query_param("cat", "3000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_BODY))
        .expect(1)
        .mount(&server)
        .await;
    assert!(client.is_searched());
    client.search(&query).await.expect("search must succeed");
}

/// An item that names no category is filed under the ones asked for, so
/// an adult site's unlabeled upload is still known for one.
#[tokio::test]
async fn an_item_with_no_category_takes_the_ones_asked_for() {
    use super::fixture::new_fixture_with_row;
    let caps = r#"{"categories":[{"id":6000,"name":"XXX","subcategories":[]}],"search_modes":[],"max_limit":null,"default_limit":null}"#;
    let (server, client) = new_fixture_with_row(|row| row.caps_json = caps.to_string()).await;
    let item = |guid: &str, category: &str| {
        format!(
            r#"<item><title>Test Show 01</title><guid>{guid}</guid><enclosure url="http://server/dl/{guid}" length="1" type="application/x-bittorrent"/>{category}</item>"#
        )
    };
    let body = format!(
        r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>{}{}</channel></rss>"#,
        item("a", ""),
        item("b", r#"<torznab:attr name="category" value="5070"/>"#),
    );
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    let query = SearchQuery {
        q: "Test Show".to_string(),
        categories: vec![5070],
        limit: None,
        offset: None,
    };
    let releases = client.search(&query).await.expect("search must succeed");
    let categories: Vec<_> = releases.iter().map(|r| r.categories.clone()).collect();
    assert_eq!(categories, vec![vec![6000], vec![5070]]);
}

/// The override and the caps fallback apply to newznab rows too.
#[tokio::test]
async fn newznab_rows_get_the_same_category_override_and_fallback() {
    use super::fixture::new_fixture_with_row;
    use crate::models::indexers::KIND_NEWZNAB;

    let (server, client) = new_fixture_with_row(|row| {
        row.kind = KIND_NEWZNAB.to_string();
        row.categories = "6000,2000".to_string();
    })
    .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("cat", "6000,2000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_BODY))
        .expect(1)
        .mount(&server)
        .await;
    let query = SearchQuery {
        q: "Test Show".to_string(),
        categories: vec![5070],
        limit: None,
        offset: None,
    };
    client.search(&query).await.expect("search must succeed");
    assert_eq!(client.kind(), KIND_NEWZNAB);

    let caps = r#"{"categories":[{"id":2000,"name":"Movies","subcategories":[{"id":2040,"name":"HD","subcategories":[]}]}],"search_modes":[],"max_limit":null,"default_limit":null}"#;
    let (server, client) = new_fixture_with_row(|row| {
        row.kind = KIND_NEWZNAB.to_string();
        row.caps_json = caps.to_string();
    })
    .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("cat", "2000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SEARCH_BODY))
        .expect(1)
        .mount(&server)
        .await;
    let query = SearchQuery {
        q: "Test Show".to_string(),
        categories: vec![5070],
        limit: None,
        offset: None,
    };
    client.search(&query).await.expect("search must succeed");
}
