//! `test()` against SAB settings that keep every download from being
//! imported. Which settings those are: `sabnzbd::config`.

use serde_json::{Value, json};
use wiremock::matchers::query_param;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::fixture::new_with_category;
use crate::services::download_client::{DownloadClient, split_test_warnings};

async fn answer(server: &MockServer, params: &[(&str, &str)], body: Value) {
    let mut mock = Mock::given(query_param("mode", params[0].1));
    for (key, value) in &params[1..] {
        mock = mock.and(query_param(*key, *value));
    }
    mock.respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// `test()` on SAB 5.2.0 with these config sections.
async fn test_with(config: &[(&str, Value)]) -> String {
    let (server, client) = new_with_category("anime").await;
    answer(&server, &[("mode", "version")], json!({"version": "5.2.0"})).await;
    answer(
        &server,
        &[("mode", "queue")],
        json!({"queue": {"slots": []}}),
    )
    .await;
    answer(
        &server,
        &[("mode", "get_cats")],
        json!({"categories": ["*", "anime"]}),
    )
    .await;
    for (section, value) in config {
        answer(
            &server,
            &[("mode", "get_config"), ("section", section)],
            json!({"config": {*section: value}}),
        )
        .await;
    }
    client.test().await.expect("SAB answers")
}

#[tokio::test]
async fn test_warns_of_what_keeps_downloads_from_being_imported() {
    let said = test_with(&[
        (
            "sorters",
            json!([{
                "name": "Series Sorting", "sort_string": "%sn/Season %s/%sn.%ext",
                "sort_cats": ["anime"], "sort_type": [1], "is_active": true,
            }]),
        ),
        (
            "categories",
            json!([{"name": "*", "dir": ""}, {"name": "anime", "dir": "anime*"}]),
        ),
        ("misc", json!({"history_retention_option": "all-delete"})),
    ])
    .await;

    let (version, warnings) = split_test_warnings(&said);
    assert_eq!(version, "5.2.0");
    let warnings = warnings.expect("warnings");
    for named in [
        "Sorter 'Series Sorting'",
        "Folder ends in *",
        "History Retention",
    ] {
        assert!(warnings.contains(named), "{named}: {warnings}");
    }
}

#[tokio::test]
async fn test_answers_the_bare_version_when_nothing_is_in_the_way() {
    let said = test_with(&[
        ("sorters", json!([])),
        (
            "categories",
            json!([{"name": "*", "dir": ""}, {"name": "anime", "dir": "anime"}]),
        ),
        ("misc", json!({"history_retention_option": "all"})),
    ])
    .await;
    assert_eq!(said, "5.2.0");
    assert_eq!(split_test_warnings(&said), ("5.2.0", None));
}
