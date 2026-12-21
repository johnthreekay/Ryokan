//! `services::indexers::fetch_indexer_rss`: a `t=tvsearch` search with
//! no `q`, its categories chosen as a search's, each release turned into
//! an `RssItem` attributed to the indexer.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{TEST_API_KEY, new_fixture};
use crate::services::indexers::{TORZNAB_CAT_ANIME, fetch_indexer_rss};
use crate::services::rss::RssSource;

/// A one-item torznab response.
const RSS_BODY: &str = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>[GroupX] Synthetic.Show.S01E01.1080p.WEB</title>
  <guid>g-rss-1</guid>
  <link>https://server/dl/abc?apikey=KEY</link>
  <enclosure url="https://server/dl/abc?apikey=KEY" length="1500000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="42"/>
  <torznab:attr name="leechers" value="1"/>
  <torznab:attr name="infohash" value="ABCDEF1234567890ABCDEF1234567890ABCDEF12"/>
  <torznab:attr name="category" value="5070"/>
</item>
</channel>
</rss>"#;

#[tokio::test]
async fn fetch_indexer_rss_polls_tvsearch_with_empty_q_and_anime_cat() {
    // Not `t=search`, which is uncategorized.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("t", "tvsearch"))
        .and(query_param("apikey", TEST_API_KEY))
        .and(query_param("cat", "5070"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_BODY))
        .expect(1)
        .mount(&server)
        .await;

    let items = fetch_indexer_rss(&client, &[TORZNAB_CAT_ANIME])
        .await
        .expect("rss fetch must succeed");
    assert_eq!(items.len(), 1);
    let it = &items[0];
    assert_eq!(it.title, "[GroupX] Synthetic.Show.S01E01.1080p.WEB");
    assert_eq!(it.guid, "g-rss-1");
    assert_eq!(it.info_hash, "abcdef1234567890abcdef1234567890abcdef12");
    // `torrent` is the enclosure URL (`Release::link`).
    assert_eq!(it.torrent, "https://server/dl/abc?apikey=KEY");
    assert_eq!(it.resolution, "1080");
    assert!(!it.is_batch);
}

#[tokio::test]
async fn fetch_indexer_rss_stamps_indexer_source_attribution() {
    // The id, name and kind route the grab (the indexer's client pin,
    // the protocol check) and label `rss_seen.source`.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_BODY))
        .mount(&server)
        .await;

    let items = fetch_indexer_rss(&client, &[TORZNAB_CAT_ANIME])
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    match &items[0].source {
        RssSource::Indexer { id, name, kind } => {
            assert_eq!(*id, crate::services::indexers::Indexer::id(&client));
            assert_eq!(name, "Wiremock");
            assert_eq!(kind, "torznab");
        }
        other => panic!("expected Indexer source, got {other:?}"),
    }
}

#[tokio::test]
async fn fetch_indexer_rss_returns_empty_for_zero_items_in_response() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"<?xml version="1.0"?><rss><channel></channel></rss>"#),
        )
        .mount(&server)
        .await;

    let items = fetch_indexer_rss(&client, &[TORZNAB_CAT_ANIME])
        .await
        .expect("empty channel is not an error");
    assert!(items.is_empty());
}

#[tokio::test]
async fn fetch_indexer_rss_propagates_indexer_5xx_error() {
    // The error lands in `indexers.rss_last_poll_error`.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(503).set_body_string("upstream broken"))
        .mount(&server)
        .await;

    let err = fetch_indexer_rss(&client, &[TORZNAB_CAT_ANIME])
        .await
        .expect_err("503 must surface as Err");
    assert!(
        err.contains("503") || err.to_lowercase().contains("http"),
        "error message must include the status code, got: {err}"
    );
}

/// A library with a film and an adult title polls for Movies and XXX
/// too, so a release an indexer files there is seen by RSS.
#[tokio::test]
async fn fetch_indexer_rss_asks_for_the_library_categories() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("t", "tvsearch"))
        .and(query_param("cat", "2000,5070,6000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_BODY))
        .expect(1)
        .mount(&server)
        .await;

    let items = fetch_indexer_rss(&client, &[2000, 5070, 6000])
        .await
        .expect("rss fetch must succeed");
    assert_eq!(items.len(), 1);
}

/// The poll goes through the same category rules as a search: an
/// indexer whose caps report anime and XXX but not Movies is not
/// asked for Movies, and a row with a Categories override is asked
/// for exactly that.
#[tokio::test]
async fn fetch_indexer_rss_categories_follow_the_caps_and_the_override() {
    use super::fixture::new_fixture_with_row;

    let caps = r#"{"categories":[{"id":5000,"name":"TV","subcategories":[{"id":5070,"name":"Anime","subcategories":[]}]},{"id":6000,"name":"XXX","subcategories":[]}],"search_modes":[],"max_limit":null,"default_limit":null}"#;
    let (server, client) = new_fixture_with_row(|row| row.caps_json = caps.to_string()).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("cat", "5070,6000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_BODY))
        .expect(1)
        .mount(&server)
        .await;
    fetch_indexer_rss(&client, &[2000, 5070, 6000])
        .await
        .expect("caps-narrowed poll must succeed");

    let (server, client) = new_fixture_with_row(|row| row.categories = "5080".to_string()).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("cat", "5080"))
        .respond_with(ResponseTemplate::new(200).set_body_string(RSS_BODY))
        .expect(1)
        .mount(&server)
        .await;
    fetch_indexer_rss(&client, &[2000, 5070, 6000])
        .await
        .expect("override poll must succeed");
}
