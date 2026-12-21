//! A mock SAB per test. Every call is `GET /api?mode=...`, so mocks match
//! on the `mode` query param.

use wiremock::MockServer;

use crate::services::download_client::sabnzbd::SabClient;

pub(super) const TEST_API_KEY: &str = "test-api-key";

/// A fixture with category `"ryokan-test"`.
pub(super) async fn new_fixture() -> (MockServer, SabClient) {
    new_with_category("ryokan-test").await
}

pub(super) async fn new_with_category(category: &str) -> (MockServer, SabClient) {
    let server = MockServer::start().await;
    let client = SabClient::new(&server.uri(), "", TEST_API_KEY, category);
    (server, client)
}
