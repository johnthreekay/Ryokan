//! Login-flow and re-auth coverage.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::fixture::{install_login_ok, new_fixture};
use crate::services::download_client::DownloadClient;
use crate::services::download_client::qbittorrent::QbitClient;

#[tokio::test]
async fn test_returns_the_version_body() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/app/version"))
        .respond_with(ResponseTemplate::new(200).set_body_string("v5.1.4"))
        .mount(&server)
        .await;
    let version = client.test().await.expect("test() should succeed");
    assert_eq!(version, "v5.1.4");
}

/// A category qBittorrent drops is a warning beside the version. The
/// client can be reached, so it is no error.
#[tokio::test]
async fn test_warns_of_a_category_qbittorrent_drops() {
    use crate::services::download_client::split_test_warnings;
    for (category, warns) in [
        ("Anime/", true),
        ("/anime", true),
        ("a//b", true),
        ("an\\ime", true),
        ("tv/anime", false),
        ("", false),
    ] {
        let (server, client) = super::fixture::new_with_category(category).await;
        Mock::given(method("GET"))
            .and(path("/api/v2/app/version"))
            .respond_with(ResponseTemplate::new(200).set_body_string("v5.3.0"))
            .mount(&server)
            .await;
        let answer = client.test().await.expect("reachable");
        let (version, warning) = split_test_warnings(&answer);
        assert_eq!(version, "v5.3.0", "{category}");
        assert_eq!(warning.is_some(), warns, "{category}: {answer}");
    }
}

/// A server whose login and version endpoints answer as given.
async fn server_answering(
    login: ResponseTemplate,
    version: ResponseTemplate,
) -> (MockServer, QbitClient) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/auth/login"))
        .respond_with(login)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/app/version"))
        .respond_with(version)
        .mount(&server)
        .await;
    let client = QbitClient::new(&server.uri(), "admin", "hunter2", "ryokan-test");
    (server, client)
}

#[tokio::test]
async fn test_fails_when_the_login_is_refused_by_status() {
    // A banned address (403), a proxy (401) and a broken server (500)
    // are not a login.
    for status in [403, 401, 500] {
        let (_server, client) = server_answering(
            ResponseTemplate::new(status).set_body_string("Forbidden"),
            ResponseTemplate::new(status).set_body_string("Forbidden"),
        )
        .await;
        let err = client
            .test()
            .await
            .expect_err("a refused login is not connected");
        assert!(
            err.contains(&format!("qbit login failed: HTTP {status}")),
            "{status}: {err}"
        );
    }
}

#[tokio::test]
async fn test_fails_when_the_version_endpoint_errors() {
    let (_server, client) = server_answering(
        ResponseTemplate::new(200).set_body_string("Ok."),
        ResponseTemplate::new(500).set_body_string("injected"),
    )
    .await;
    let err = client.test().await.expect_err("a 500 is not a version");
    assert!(err.contains("HTTP 500"), "{err}");
}

#[tokio::test]
async fn test_fails_when_the_server_is_not_qbittorrent() {
    // Another web app at the URL: every path answers 200 with a page.
    for body in ["<!DOCTYPE html><html><body>Sign in</body></html>", ""] {
        let (_server, client) = server_answering(
            ResponseTemplate::new(200).set_body_string(body),
            ResponseTemplate::new(200).set_body_string(body),
        )
        .await;
        let err = client
            .test()
            .await
            .expect_err("a login page is not a version");
        assert!(err.contains("not like qBittorrent"), "{err}");
    }
}

#[tokio::test]
async fn login_fails_body_surfaces_as_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Fails."))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/app/version"))
        .respond_with(ResponseTemplate::new(200).set_body_string("v5.0.0"))
        .mount(&server)
        .await;
    let client = QbitClient::new(&server.uri(), "admin", "wrong-pass", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(
        err.contains("auth failed") || err.contains("invalid credentials"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn protected_endpoint_403_triggers_reauth_then_retries_request() {
    // An expired session: the first call is a 403, then the client logs
    // in again and retries. The `up_to_n_times(1)` 403 mock is mounted
    // first, so it answers once before the 200 one.
    let server = MockServer::start().await;
    install_login_ok(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    let client = QbitClient::new(&server.uri(), "admin", "hunter2", "ryokan-test");
    let result = client.list_scoped().await;
    assert!(
        result.is_ok(),
        "list_scoped should recover from a single 403 via re-auth: {result:?}"
    );
}

/// Which seeding limits can take a finished torrent before the import:
/// those that remove it, at any ratio or within a day.
#[tokio::test]
async fn a_seeding_limit_that_removes_torrents_is_warned_about() {
    let limits = |ratio: bool, minutes: Option<i64>, idle: Option<i64>, action: i64| {
        serde_json::json!({
            "max_ratio_enabled": ratio, "max_ratio": if ratio { 0 } else { -1 },
            "max_seeding_time_enabled": minutes.is_some(),
            "max_seeding_time": minutes.unwrap_or(-1),
            "max_inactive_seeding_time_enabled": idle.is_some(),
            "max_inactive_seeding_time": idle.unwrap_or(-1),
            "max_ratio_act": action,
        })
    };
    for (preferences, warns) in [
        (limits(true, None, None, 3), true),
        (limits(true, None, None, 1), true),
        (limits(false, Some(0), None, 1), true),
        (limits(false, None, Some(30), 3), true),
        // Stopped, or super seeding.
        (limits(true, None, None, 0), false),
        (limits(true, None, None, 2), false),
        // No limit, whatever the action.
        (limits(false, None, None, 3), false),
        // A week of seeding outlasts the import.
        (limits(false, Some(10_080), None, 3), false),
        // Not qBittorrent's preferences.
        (serde_json::json!([]), false),
    ] {
        let (server, client) = super::fixture::new_fixture().await;
        Mock::given(method("GET"))
            .and(path("/api/v2/app/preferences"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&preferences))
            .mount(&server)
            .await;
        assert_eq!(
            client.settings_warning().await.is_some(),
            warns,
            "{preferences}"
        );
    }
    // No answer to go by.
    let (_server, client) = super::fixture::new_fixture().await;
    assert_eq!(client.settings_warning().await, None);
}
