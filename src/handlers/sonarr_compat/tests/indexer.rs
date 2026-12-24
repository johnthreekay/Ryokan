//! Prowlarr's indexer sync, with the bodies Prowlarr sends.

use axum::Router;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::models::indexers::{self, Indexer, IndexerForm, KIND_TORZNAB};
use crate::test_support::{
    ask_shim, build_test_app_state, in_memory_pool, seed_sonarr_enabled, sonarr_router,
};

const KEY: &str = "test-sonarr-key-indexer";
const PROWLARR_KEY: &str = "0123456789abcdef0123456789abcdef";

async fn app() -> (Router, SqlitePool) {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    (sonarr_router(build_test_app_state(db.clone(), None)), db)
}

/// `SonarrIndexer` as Prowlarr builds it for its indexer `number`.
fn pushed(number: i64, name: &str) -> Value {
    json!({
        "id": 0,
        "enableRss": true,
        "enableAutomaticSearch": true,
        "enableInteractiveSearch": true,
        "priority": 20,
        "name": format!("{name} (Prowlarr)"),
        "implementationName": null,
        "implementation": "Torznab",
        "configContract": "TorznabSettings",
        "infoLink": null,
        "downloadClientId": null,
        "seasonSearchMaximumSingleEpisodeAge": null,
        "tags": [],
        "fields": [
            { "name": "baseUrl", "value": format!("http://prowlarr:9696/{number}/"), "type": "textbox", "advanced": false },
            { "name": "apiPath", "value": "/api", "type": "textbox", "advanced": false },
            { "name": "apiKey", "value": PROWLARR_KEY, "type": "textbox", "advanced": false },
            { "name": "categories", "value": [5000, 5040], "type": "select", "advanced": false },
            { "name": "animeCategories", "value": [5070], "type": "select", "advanced": false },
            { "name": "minimumSeeders", "value": 3, "type": "number", "advanced": false },
            { "name": "seedCriteria.seedRatio", "value": 1.5, "type": "number", "advanced": false },
            { "name": "seedCriteria.seedTime", "value": 600, "type": "number", "advanced": false },
            { "name": "seedCriteria.seasonPackSeedTime", "value": 1200, "type": "number", "advanced": false },
        ],
    })
}

fn set(body: &mut Value, name: &str, value: Value) {
    for field in body["fields"].as_array_mut().unwrap() {
        if field["name"] == name {
            field["value"] = value;
            return;
        }
    }
    panic!("no field {name}");
}

fn field<'a>(body: &'a Value, name: &str) -> &'a Value {
    let fields = body["fields"].as_array().expect("fields");
    let found = fields.iter().find(|f| f["name"] == name);
    &found.unwrap_or_else(|| panic!("no field {name}"))["value"]
}

/// Prowlarr sends an indexer again at every sync unless this holds
/// (`SonarrIndexer.Equals`).
fn is_what_prowlarr_sent(answer: &Value, sent: &Value) {
    for key in [
        "name",
        "implementation",
        "priority",
        "enableRss",
        "enableAutomaticSearch",
        "enableInteractiveSearch",
    ] {
        assert_eq!(answer[key], sent[key], "{key}");
    }
    for sent in sent["fields"].as_array().unwrap() {
        let name = sent["name"].as_str().unwrap();
        let got = field(answer, name);
        if name == "apiKey" {
            assert_eq!(got, "********", "the key is never read back");
        } else {
            assert_eq!(got, &sent["value"], "{name}");
        }
    }
}

async fn only_row(db: &SqlitePool) -> Indexer {
    let mut rows = indexers::list_all(db).await.unwrap();
    assert_eq!(rows.len(), 1, "one indexer");
    rows.remove(0)
}

#[tokio::test]
async fn the_schema_has_every_field_prowlarr_fills_in() {
    let (app, _) = app().await;
    let (status, _, schema) = ask_shim(&app, KEY, "GET", "/api/v3/indexer/schema", None).await;
    assert_eq!(status, StatusCode::OK);
    let of = |kind: &str| {
        let list = schema.as_array().unwrap();
        list.iter()
            .find(|e| e["implementation"] == kind)
            .unwrap_or_else(|| panic!("no {kind}"))
    };
    for kind in ["Newznab", "Torznab"] {
        assert_eq!(of(kind)["configContract"], format!("{kind}Settings"));
        for name in ["baseUrl", "apiPath", "apiKey"] {
            field(of(kind), name);
        }
        for name in ["categories", "animeCategories"] {
            assert!(field(of(kind), name).is_array(), "{name} is a list");
        }
    }
    for name in [
        "minimumSeeders",
        "seedCriteria.seedRatio",
        "seedCriteria.seedTime",
        "seedCriteria.seasonPackSeedTime",
    ] {
        field(of("Torznab"), name);
    }
}

#[tokio::test]
async fn a_pushed_indexer_becomes_a_row_and_reads_back_as_sent() {
    let (app, db) = app().await;
    let sent = pushed(4, "AnimeTosho");
    let (status, _, added) =
        ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(sent.clone())).await;
    assert_eq!(status, StatusCode::CREATED);

    let row = only_row(&db).await;
    assert_eq!(row.name, "AnimeTosho (Prowlarr)");
    assert_eq!(row.kind, KIND_TORZNAB);
    assert_eq!(row.url, "http://prowlarr:9696/4/api");
    assert_eq!(row.api_key, PROWLARR_KEY);
    assert_eq!((row.priority, row.min_seeders), (20, 3));
    assert!(row.enabled && row.rss_enabled);
    assert_eq!(row.seed_ratio, Some(1.5));
    assert_eq!(row.seed_time_minutes, Some(1200), "the longer of the two");
    assert_eq!(row.categories, "", "Ryokan picks its own categories");

    is_what_prowlarr_sent(&added, &sent);
    let uri = format!("/api/v3/indexer/{}", row.id);
    let (_, _, read) = ask_shim(&app, KEY, "GET", &uri, None).await;
    is_what_prowlarr_sent(&read, &sent);
    let (_, _, list) = ask_shim(&app, KEY, "GET", "/api/v3/indexer", None).await;
    is_what_prowlarr_sent(&list[0], &sent);
    assert_eq!(list[0]["id"], row.id);
}

#[tokio::test]
async fn what_ryokan_reads_differently_still_reads_back_as_sent() {
    let (app, db) = app().await;
    let mut sent = pushed(4, "AnimeTosho");
    sent["enableAutomaticSearch"] = json!(false);
    for name in [
        "seedCriteria.seedRatio",
        "seedCriteria.seedTime",
        "seedCriteria.seasonPackSeedTime",
    ] {
        set(&mut sent, name, Value::Null);
    }
    let (_, _, added) = ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(sent.clone())).await;
    is_what_prowlarr_sent(&added, &sent);

    let row = only_row(&db).await;
    assert!(!row.enabled, "nothing searches it by itself");
    assert_eq!((row.seed_ratio, row.seed_time_minutes), (None, None));
}

#[tokio::test]
async fn an_update_leaves_what_only_ryokan_has() {
    let (app, db) = app().await;
    ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(pushed(4, "Old"))).await;
    let id = only_row(&db).await.id;
    sqlx::query(
        "UPDATE indexers SET is_private_tracker = 1, whole_torrents = 1, \
         request_timeout_secs = 90, \
         categories = '5070' WHERE id = ?",
    )
    .bind(id)
    .execute(&db)
    .await
    .unwrap();

    let mut sent = pushed(4, "New");
    set(&mut sent, "apiKey", json!("********"));
    let uri = format!("/api/v3/indexer/{id}");
    let (status, _, _) = ask_shim(&app, KEY, "PUT", &uri, Some(sent)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let row = only_row(&db).await;
    assert_eq!(row.name, "New (Prowlarr)");
    assert!(row.is_private_tracker && row.whole_torrents);
    assert_eq!(row.request_timeout_secs, Some(90));
    assert_eq!(row.categories, "5070");
    assert_eq!(row.api_key, PROWLARR_KEY, "the mask keeps the stored key");
}

#[tokio::test]
async fn a_masked_key_is_not_sent_to_another_address() {
    let (app, db) = app().await;
    ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(pushed(4, "X"))).await;
    let id = only_row(&db).await.id;
    let mut sent = pushed(4, "X");
    set(&mut sent, "apiKey", json!("********"));
    set(&mut sent, "baseUrl", json!("http://elsewhere:9696/4/"));
    let uri = format!("/api/v3/indexer/{id}");
    let (status, _, body) = ask_shim(&app, KEY, "PUT", &uri, Some(sent)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body[0]["propertyName"], "ApiKey");
    assert_eq!(only_row(&db).await.url, "http://prowlarr:9696/4/api");
}

#[tokio::test]
async fn a_change_made_in_ryokan_is_reported() {
    let (app, db) = app().await;
    let sent = pushed(4, "AnimeTosho");
    ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(sent)).await;
    let row = only_row(&db).await;
    sqlx::query("UPDATE indexers SET enabled = 0, seed_ratio = 2.0 WHERE id = ?")
        .bind(row.id)
        .execute(&db)
        .await
        .unwrap();
    let uri = format!("/api/v3/indexer/{}", row.id);
    let (_, _, read) = ask_shim(&app, KEY, "GET", &uri, None).await;
    assert_eq!(read["enableAutomaticSearch"], false);
    assert_eq!(read["enableRss"], true);
    assert_eq!(field(&read, "seedCriteria.seedRatio"), &json!(2.0));
    assert_eq!(field(&read, "categories"), &json!([5000, 5040]));
}

async fn by_hand(db: &SqlitePool, url: &str, api_key: &str) -> i64 {
    let form = IndexerForm {
        name: "Mine",
        kind: KIND_TORZNAB,
        url,
        api_key,
        priority: 25,
        enabled: true,
        is_private_tracker: true,
        whole_torrents: false,
        seed_ratio: None,
        seed_time_minutes: None,
        min_seeders: 1,
        request_timeout_secs: None,
        download_client_id: None,
        rss_enabled: false,
        categories: "",
    };
    indexers::insert(db, form).await.unwrap()
}

#[tokio::test]
async fn an_indexer_added_by_hand_is_taken_over_not_added_twice() {
    let (app, db) = app().await;
    // The same Prowlarr under another of its names.
    let id = by_hand(&db, "http://localhost:9696/4/api", PROWLARR_KEY).await;
    let (_, _, added) = ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(pushed(4, "A"))).await;
    assert_eq!(added["id"], id);
    let row = only_row(&db).await;
    assert_eq!(row.url, "http://prowlarr:9696/4/api");
    assert!(row.is_private_tracker);

    let (_, _, other) = ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(pushed(5, "B"))).await;
    assert_ne!(other["id"], id, "another of its indexers is its own row");
}

#[tokio::test]
async fn an_address_is_answered_without_the_key_pasted_into_it() {
    let (app, db) = app().await;
    let id = by_hand(&db, "http://me:hunter2@host/7/api?apikey=hunter2", "k").await;
    let uri = format!("/api/v3/indexer/{id}");
    let (_, _, read) = ask_shim(&app, KEY, "GET", &uri, None).await;
    assert!(!read.to_string().contains("hunter2"), "{read}");
    assert_eq!(field(&read, "baseUrl"), "http://host/7/");
    assert_eq!(field(&read, "apiPath"), "/api");
}

#[tokio::test]
async fn a_deleted_indexer_is_gone_and_stays_a_success() {
    let (app, db) = app().await;
    ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(pushed(4, "X"))).await;
    let uri = format!("/api/v3/indexer/{}", only_row(&db).await.id);
    for _ in 0..2 {
        let (status, _, _) = ask_shim(&app, KEY, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(indexers::list_all(&db).await.unwrap().is_empty());
    }
    // Prowlarr adds it again on a 404 and gives up on anything else.
    let (status, _, _) = ask_shim(&app, KEY, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = ask_shim(&app, KEY, "PUT", &uri, Some(pushed(4, "X"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_indexer_ryokan_cannot_use_is_refused() {
    let (app, db) = app().await;
    let mut other_kind = pushed(4, "Nyaa");
    other_kind["implementation"] = json!("Nyaa");
    let mut no_host = pushed(4, "X");
    set(&mut no_host, "baseUrl", json!("prowlarr"));
    let mut no_name = pushed(4, "X");
    no_name["name"] = json!(" ");
    for (body, property) in [
        (other_kind, "Implementation"),
        (no_host, "BaseUrl"),
        (no_name, "Name"),
    ] {
        let (status, _, answer) = ask_shim(&app, KEY, "POST", "/api/v3/indexer", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(answer[0]["propertyName"], property);
    }
    assert!(indexers::list_all(&db).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_test_asks_the_indexer_and_answers_with_a_version() {
    let (app, db) = app().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/0/api"))
        .and(query_param("t", "caps"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<caps><searching><search available=\"yes\"/></searching><categories/></caps>",
        ))
        .mount(&mock)
        .await;
    let mut body = pushed(0, "Test");
    set(&mut body, "baseUrl", json!(format!("{}/0/", mock.uri())));
    let (status, headers, _) = ask_shim(
        &app,
        KEY,
        "POST",
        "/api/v3/indexer/test",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let version = headers["x-application-version"].to_str().unwrap();
    assert!(version.starts_with("4.0."), "{version}");

    // An address Ryokan can't reach is "Prowlarr URL is invalid" there.
    set(&mut body, "baseUrl", json!(format!("{}/gone/", mock.uri())));
    let (status, _, answer) = ask_shim(&app, KEY, "POST", "/api/v3/indexer/test", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer[0]["propertyName"], "BaseUrl");
    assert!(!answer.to_string().contains(PROWLARR_KEY));
    assert!(indexers::list_all(&db).await.unwrap().is_empty());
}
