//! Creating a missing SAB category, from `test()` and from the first add.
//! A failure there is a warning, never a failed test or grab.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{TEST_API_KEY, new_fixture, new_with_category};
use crate::services::download_client::DownloadClient;

/// The version and queue probes every `test()` makes.
async fn mount_version_and_auth(server: &wiremock::MockServer) {
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "version": "4.5.5",
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"queue": {"slots": []}})),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn test_creates_category_when_missing() {
    let (server, client) = new_with_category("anime").await;
    mount_version_and_auth(&server).await;

    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*", "tv"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "set_config"))
        .and(query_param("section", "categories"))
        .and(query_param("keyword", "anime"))
        .and(query_param("dir", "anime"))
        .and(query_param("apikey", TEST_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;

    let result = client
        .test()
        .await
        .expect("test() must succeed when ensure_category creates the missing cat");
    assert!(
        result.contains("4.5.5"),
        "version string must be present; got: {result}"
    );
    assert!(
        result.contains("created category 'anime'"),
        "the toast must surface the create action so the user knows SAB was mutated; got: {result}"
    );
}

#[tokio::test]
async fn test_skips_set_config_when_category_already_exists() {
    let (server, client) = new_with_category("anime").await;
    mount_version_and_auth(&server).await;

    // A case-insensitive match counts.
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*", "Anime", "tv"],
        })))
        .mount(&server)
        .await;

    let result = client
        .test()
        .await
        .expect("test() must succeed when category already exists");
    assert_eq!(
        result, "4.5.5",
        "no '(created category ...)' suffix when category was already present; got: {result}"
    );
}

#[tokio::test]
async fn test_no_op_when_configured_category_is_empty() {
    let (server, client) = new_with_category("").await;
    mount_version_and_auth(&server).await;

    let result = client
        .test()
        .await
        .expect("test() must succeed when no category is configured");
    assert_eq!(
        result, "4.5.5",
        "no category suffix when row has no category configured; got: {result}"
    );
}

#[tokio::test]
async fn test_surfaces_set_config_403_as_warning_not_fatal() {
    // `set_config` needs the full API key and answers 401/403 to the
    // NZB key.
    let (server, client) = new_with_category("anime").await;
    mount_version_and_auth(&server).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "set_config"))
        .respond_with(ResponseTemplate::new(403).set_body_string("API Key Incorrect"))
        .mount(&server)
        .await;

    let result = client
        .test()
        .await
        .expect("test() must succeed even when set_config 403s — connection is fine");
    assert!(
        result.contains("4.5.5"),
        "version must be present; got: {result}"
    );
    assert!(
        result.contains("warning") && result.contains("nzb_key"),
        "warning must mention the nzb_key footgun so the user knows what to fix; got: {result}"
    );
}

#[tokio::test]
async fn test_surfaces_get_cats_failure_as_warning() {
    let (server, client) = new_with_category("anime").await;
    mount_version_and_auth(&server).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let result = client
        .test()
        .await
        .expect("test() must succeed despite get_cats 500");
    assert!(result.contains("4.5.5"));
    assert!(
        result.contains("warning") && result.contains("get_cats"),
        "warning must identify which probe failed so the user knows where to look; got: {result}"
    );
}

#[tokio::test]
async fn test_treats_empty_categories_array_as_get_cats_failure() {
    // A real list always holds `"*"`.
    let (server, client) = new_with_category("anime").await;
    mount_version_and_auth(&server).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": [],
        })))
        .mount(&server)
        .await;

    let result = client
        .test()
        .await
        .expect("test() must succeed even when get_cats returns malformed body");
    assert!(
        result.contains("warning"),
        "warning must surface; got: {result}"
    );
}

#[tokio::test]
async fn test_uses_configured_category_when_creating() {
    let (server, client) = new_fixture().await;
    mount_version_and_auth(&server).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "set_config"))
        .and(query_param("section", "categories"))
        .and(query_param("keyword", "ryokan-test"))
        .and(query_param("dir", "ryokan-test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;

    let result = client.test().await.expect("test() must succeed");
    assert!(result.contains("created category 'ryokan-test'"));
}

#[tokio::test]
async fn set_config_passes_both_keyword_and_name_for_cross_version_safety() {
    // SAB 5.x takes `name`, 4.x `keyword`.
    let (server, client) = new_with_category("anime").await;
    mount_version_and_auth(&server).await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "set_config"))
        .and(query_param("section", "categories"))
        .and(query_param("keyword", "anime"))
        .and(query_param("name", "anime"))
        .and(query_param("dir", "anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;

    let result = client.test().await.expect("test() must succeed");
    assert!(
        result.contains("created category 'anime'"),
        "create succeeded means SAB accepted the request with the keyword+name+dir trio; got: {result}"
    );
}

// ─── Add-path auto-create + defensive change_cat ──────────────────────

/// An addurl mock answering with `nzo_id`.
async fn mount_addurl(server: &wiremock::MockServer, nzo_id: &str) {
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "addurl"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
            "nzo_ids": [nzo_id],
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn add_path_creates_category_when_missing_then_change_cats_the_job() {
    // A row saved without Test: create the category, add, then re-tag
    // the job, since SAB may not apply the new category to that addurl.
    let (server, client) = new_with_category("anime").await;
    mount_addurl(&server, "SABnzbd_nzo_xyz").await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "set_config"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;
    let change_cat_mock = Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "change_cat"))
        .and(query_param("value", "SABnzbd_nzo_xyz"))
        .and(query_param("value2", "anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .expect(1);
    server.register(change_cat_mock).await;

    use crate::services::download_client::AddOutcome;
    let (outcome, id) = client
        .add_torrent_returning_id("https://nzb.example/abc.nzb", "")
        .await
        .expect("add must succeed");
    assert_eq!(outcome, AddOutcome::Added);
    assert_eq!(id, "SABnzbd_nzo_xyz");
    server.verify().await;
}

#[tokio::test]
async fn add_path_skips_change_cat_when_category_already_exists() {
    let (server, client) = new_with_category("anime").await;
    mount_addurl(&server, "SABnzbd_nzo_xyz").await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*", "anime"],
        })))
        .mount(&server)
        .await;
    let change_cat_mock = Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "change_cat"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0);
    server.register(change_cat_mock).await;

    let _ = client
        .add_torrent_returning_id("https://nzb.example/abc.nzb", "")
        .await
        .expect("add must succeed");
    server.verify().await;
}

/// The category deleted or renamed in SAB while Ryokan runs: the next add
/// makes it again. SAB files a job with an unknown category under `*`,
/// which `list_scoped` drops, and the grab read as removed.
#[tokio::test]
async fn a_category_that_went_missing_is_made_again_for_the_next_add() {
    let (server, client) = new_with_category("anime").await;
    mount_addurl(&server, "SABnzbd_nzo_xyz").await;
    let categories = |names: &[&str]| {
        Mock::given(query_param("mode", "get_cats")).respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"categories": names})),
        )
    };
    categories(&["*", "anime"])
        .up_to_n_times(1)
        .mount(&server)
        .await;
    categories(&["*"]).mount(&server).await;
    for mode in ["set_config", "change_cat"] {
        Mock::given(query_param("mode", mode))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": true})),
            )
            .expect(1)
            .mount(&server)
            .await;
    }

    for release in ["first", "second"] {
        client
            .add_torrent_returning_id(&format!("https://nzb.example/{release}.nzb"), "")
            .await
            .expect("the add must succeed");
    }
    server.verify().await;
}

#[tokio::test]
async fn add_path_swallows_change_cat_failure_so_grab_still_succeeds() {
    let (server, client) = new_with_category("anime").await;
    mount_addurl(&server, "SABnzbd_nzo_xyz").await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "set_config"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": true,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "change_cat"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    use crate::services::download_client::AddOutcome;
    let (outcome, _id) = client
        .add_torrent_returning_id("https://nzb.example/abc.nzb", "")
        .await
        .expect("add must succeed even when change_cat 500s");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn add_path_swallows_get_cats_failure_so_grab_still_succeeds() {
    let (server, client) = new_with_category("anime").await;
    mount_addurl(&server, "SABnzbd_nzo_xyz").await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    // No change_cat mock: nothing was created, so none is sent.

    use crate::services::download_client::AddOutcome;
    let (outcome, _id) = client
        .add_torrent_returning_id("https://nzb.example/abc.nzb", "")
        .await
        .expect("add must succeed even when get_cats 500s");
    assert_eq!(outcome, AddOutcome::Added);
}
