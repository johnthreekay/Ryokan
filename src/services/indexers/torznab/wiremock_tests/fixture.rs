//! Shared wiremock fixture: a `MockServer` and a [`TorznabIndexer`]
//! built against it.

use wiremock::MockServer;

use crate::models::indexers::{Indexer as IndexerRow, KIND_NEWZNAB, KIND_TORZNAB};
use crate::services::indexers::torznab::TorznabIndexer;

pub const TEST_API_KEY: &str = "wiremock-key-01234567";

/// A fresh `MockServer` and a client for it. The base URL is
/// `<server>/api`, so mocks match on `path("/api")`.
pub async fn new_fixture() -> (MockServer, TorznabIndexer) {
    new_fixture_with_kind(KIND_TORZNAB, "Wiremock").await
}

/// [`new_fixture`] with the row's `kind` set to `newznab`.
pub async fn new_fixture_newznab() -> (MockServer, TorznabIndexer) {
    new_fixture_with_kind(KIND_NEWZNAB, "WiremockUsenet").await
}

/// Torznab fixture whose row is adjusted by `tweak` before the client
/// is built (categories override, cached caps, ...).
pub async fn new_fixture_with_row(
    tweak: impl FnOnce(&mut IndexerRow),
) -> (MockServer, TorznabIndexer) {
    let server = MockServer::start().await;
    let mut row = sample_row_for(&server, KIND_TORZNAB, "Wiremock");
    tweak(&mut row);
    let client = TorznabIndexer::from_row(&row).expect("fixture row must build");
    (server, client)
}

/// A row id no other fixture in this process has: the 429 cooldown is a
/// process-wide table by id, and under plain `cargo test` (one process)
/// a shared id let one test's cooldown fail the others.
fn next_fixture_id() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static NEXT: AtomicI64 = AtomicI64::new(7_000);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn sample_row_for(server: &MockServer, kind: &str, display_name: &str) -> IndexerRow {
    IndexerRow {
        id: next_fixture_id(),
        name: display_name.to_string(),
        kind: kind.to_string(),
        url: format!("{}/api", server.uri()),
        api_key: TEST_API_KEY.to_string(),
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
    }
}

async fn new_fixture_with_kind(kind: &str, display_name: &str) -> (MockServer, TorznabIndexer) {
    let server = MockServer::start().await;
    let row = IndexerRow {
        id: next_fixture_id(),
        name: display_name.to_string(),
        kind: kind.to_string(),
        url: format!("{}/api", server.uri()),
        api_key: TEST_API_KEY.to_string(),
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
    let client = TorznabIndexer::from_row(&row).expect("client must build");
    (server, client)
}
