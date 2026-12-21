//! Shared fixture: a mock server with login mounted and a `QbitClient`
//! bound to it.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::services::download_client::qbittorrent::QbitClient;

/// qBittorrent's body for a successful login.
pub(super) const LOGIN_OK_BODY: &str = "Ok.";

/// Mounts a successful `/api/v2/auth/login`.
pub(super) async fn install_login_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/api/v2/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOGIN_OK_BODY))
        .mount(server)
        .await;
}

/// A fixture with category `"ryokan-test"` (see [`new_with_category`]).
pub(super) async fn new_fixture() -> (MockServer, QbitClient) {
    new_with_category("ryokan-test").await
}

pub(super) async fn new_with_category(category: &str) -> (MockServer, QbitClient) {
    let server = MockServer::start().await;
    install_login_ok(&server).await;
    let client = QbitClient::new(&server.uri(), "admin", "hunter2", category);
    (server, client)
}
