//! An indexer that mirrors torrents to usenet (AnimeTosho) offers both in
//! one item and names the torrent either way. The row's kind decides what
//! the release is.

use wiremock::matchers::method;
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{new_fixture, new_fixture_newznab};
use crate::services::indexers::torznab::TorznabIndexer;
use crate::services::indexers::{Indexer, Release, SearchQuery, fetch_indexer_rss};

const TORRENT: &str =
    r#"<enclosure url="https://t.test/1.torrent" type="application/x-bittorrent" length="0" />"#;
const NZB: &str = r#"<enclosure url="https://t.test/1.nzb" type="application/x-nzb" length="0" />"#;
const HASH: &str = "bff4afebcd50c21949ed6a06323d2120c649bd82";

/// AnimeTosho's item, with the given enclosures.
fn body(enclosures: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>[Group] Synthetic Show - 07 [720p].mkv</title>
      <guid isPermaLink="true">https://t.test/view/1</guid>
      <link>https://t.test/view/synthetic-show-07.1</link>
      {enclosures}
      <newznab:attr name="category" value="5070" />
      <newznab:attr name="size" value="473987489" />
      <torznab:attr name="infohash" value="{HASH}" />
      <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:{HASH}" />
    </item>
  </channel>
</rss>"#
    )
}

async fn newznab_serving(enclosures: &str) -> (wiremock::MockServer, TorznabIndexer) {
    let (server, client) = new_fixture_newznab().await;
    serve(&server, enclosures).await;
    (server, client)
}

async fn serve(server: &wiremock::MockServer, enclosures: &str) {
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body(enclosures)))
        .mount(server)
        .await;
}

async fn search(client: &TorznabIndexer) -> Vec<Release> {
    let query = SearchQuery {
        q: "Synthetic Show".to_string(),
        categories: Vec::new(),
        limit: None,
        offset: None,
    };
    client.search(&query).await.expect("search")
}

#[tokio::test]
async fn a_newznab_row_reads_the_item_as_its_nzb() {
    // `/api` lists the torrent first, `/api/newznab` the NZB alone. An
    // enclosure with no type is taken when none says it is an NZB.
    let untyped = r#"<enclosure url="https://t.test/1.nzb" length="0" />"#;
    for enclosures in [
        format!("{TORRENT}{NZB}"),
        format!("{NZB}{TORRENT}"),
        NZB.to_string(),
        untyped.to_string(),
        format!("{TORRENT}{untyped}"),
    ] {
        let (_server, client) = newznab_serving(&enclosures).await;

        let found = search(&client).await;
        assert_eq!(found.len(), 1, "{enclosures}");
        assert_eq!(found[0].link, "https://t.test/1.nzb", "{enclosures}");
        assert_eq!(found[0].size_bytes, 473_987_489);
        // The grab paths send a magnet before the link and take the hash
        // for the client's id.
        assert_eq!((&*found[0].magnet, &*found[0].info_hash), ("", ""));

        let rss = fetch_indexer_rss(&client, &[5070]).await.expect("rss");
        assert_eq!(rss[0].torrent, "https://t.test/1.nzb", "{enclosures}");
        assert_eq!((&*rss[0].magnet, &*rss[0].info_hash), ("", ""));
    }
}

/// The NZB can come later than the torrent. SABnzbd fails on a `.torrent`,
/// and that failure blocklists the release.
#[tokio::test]
async fn a_newznab_row_skips_an_item_with_no_nzb() {
    let magnet = format!(r#"<enclosure url="magnet:?xt=urn:btih:{HASH}" length="0" />"#);
    for enclosures in [TORRENT, &magnet] {
        let (_server, client) = newznab_serving(enclosures).await;
        assert!(search(&client).await.is_empty(), "{enclosures}");
    }
}

#[tokio::test]
async fn a_torznab_row_reads_the_item_as_its_torrent() {
    for enclosures in [
        format!("{TORRENT}{NZB}"),
        format!("{NZB}{TORRENT}"),
        TORRENT.to_string(),
    ] {
        let (server, client) = new_fixture().await;
        serve(&server, &enclosures).await;

        let found = search(&client).await;
        assert_eq!(found.len(), 1, "{enclosures}");
        assert_eq!(found[0].link, "https://t.test/1.torrent", "{enclosures}");
        assert_eq!(found[0].info_hash, HASH);
        assert!(found[0].magnet.starts_with("magnet:"));
    }
}
