use super::super::{
    RssItem, RssSource, item_protocol, resolve_dispatch_for_item, source_dedup_key,
};

#[test]
fn nyaa_source_labels_as_nyaa() {
    assert_eq!(RssSource::Nyaa.label(), "nyaa");
}

#[test]
fn user_feed_label_uses_feed_prefix() {
    let s = RssSource::UserFeed {
        id: 7,
        name: "SubsPlease 1080p".into(),
    };
    assert_eq!(s.label(), "feed:SubsPlease 1080p");
}

#[test]
fn indexer_label_uses_kind_prefix() {
    // Log filters grep `^torznab:` / `^newznab:`.
    let t = RssSource::Indexer {
        id: 1,
        name: "Animebytes".into(),
        kind: "torznab".into(),
    };
    let n = RssSource::Indexer {
        id: 2,
        name: "NZBgeek".into(),
        kind: "newznab".into(),
    };
    assert_eq!(t.label(), "torznab:Animebytes");
    assert_eq!(n.label(), "newznab:NZBgeek");
}

/// The one reading of what an item's download is: the sync routes by
/// it, and the feed's Test button stores it for the pin check.
#[test]
fn an_items_protocol_is_read_off_its_links() {
    let mk = |magnet: &str, link: &str, torrent: &str| RssItem {
        usenet: None,
        title: "x".into(),
        link: link.into(),
        guid: String::new(),
        torrent: torrent.into(),
        magnet: magnet.into(),
        info_hash: String::new(),
        group: String::new(),
        resolution: String::new(),
        is_batch: false,
        categories: Vec::new(),
        posted: None,
        size_bytes: 0,
        source: RssSource::Nyaa,
    };
    for (item, expected) in [
        (mk("magnet:?xt=urn:btih:abc", "", ""), Some("torrent")),
        (mk("", "https://x/file.torrent", ""), Some("torrent")),
        (
            mk("", "https://x/view/1", "https://x/1.torrent?k=1"),
            Some("torrent"),
        ),
        (mk("", "https://x/file.nzb", ""), Some("usenet")),
        (
            mk("", "https://x/view/1", "https://x/1.NZB?apikey=k"),
            Some("usenet"),
        ),
        (mk("", "https://x/comments", ""), None),
    ] {
        assert_eq!(
            item_protocol(&item),
            expected,
            "{} {}",
            item.link,
            item.torrent
        );
    }
}

// ─── Cross-source dedup key and dispatch ─────────────

#[test]
fn source_dedup_key_for_nyaa_returns_static_nyaa_with_no_id() {
    // Nyaa has no row, so no id.
    assert_eq!(source_dedup_key(&RssSource::Nyaa), ("nyaa", None));
}

#[test]
fn source_dedup_key_for_indexer_uses_indexer_prefix_and_carries_id() {
    let s = RssSource::Indexer {
        id: 5,
        name: "Animebytes".into(),
        kind: "torznab".into(),
    };
    assert_eq!(source_dedup_key(&s), ("indexer", Some(5)));
}

#[test]
fn source_dedup_key_for_userfeed_uses_direct_prefix_and_carries_id() {
    let s = RssSource::UserFeed {
        id: 5,
        name: "SubsPlease 1080p".into(),
    };
    assert_eq!(source_dedup_key(&s), ("direct", Some(5)));
}

#[test]
fn source_dedup_key_distinguishes_indexer_from_userfeed_at_same_id() {
    // An indexer and a direct feed with the same id must not share
    // `rss_seen` rows.
    let indexer = RssSource::Indexer {
        id: 5,
        name: "Animebytes".into(),
        kind: "torznab".into(),
    };
    let user_feed = RssSource::UserFeed {
        id: 5,
        name: "SubsPlease 1080p".into(),
    };
    assert_ne!(
        source_dedup_key(&indexer),
        source_dedup_key(&user_feed),
        "Indexer{{id:5}} and UserFeed{{id:5}} must produce distinct dedup keys"
    );
}

#[tokio::test]
async fn resolve_dispatch_for_item_finds_the_default_client() {
    // With no Nyaa pin, the torrent default.
    use crate::models::config::Config;
    use crate::services::download_client::DownloadClient;
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use std::collections::HashMap;
    use std::sync::Arc;

    let stub: Arc<dyn DownloadClient> = Arc::new(crate::test_support::IdleClient);
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, Some(stub));
    let cfg = Config::default();
    let item = RssItem {
        usenet: None,
        title: "[Group] Show - 01 [1080p].mkv".into(),
        link: String::new(),
        guid: "guid-1".into(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: String::new(),
        resolution: String::new(),
        is_batch: false,
        categories: Vec::new(),
        posted: None,
        size_bytes: 0,
        source: RssSource::Nyaa,
    };
    let pins: HashMap<i64, Option<i64>> = HashMap::new();
    let result = resolve_dispatch_for_item(&state, &cfg, &item, "", &pins).await;
    assert!(
        result.is_ok(),
        "Nyaa item with default torrent client must resolve"
    );
}
