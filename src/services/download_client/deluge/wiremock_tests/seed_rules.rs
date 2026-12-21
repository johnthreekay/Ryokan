//! `set_seed_rules` through `core.set_torrent_options`. Deluge core has
//! no time-based stop, so `time_minutes` is dropped.

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::download_client::{DownloadClient, SeedRules};

const HASH: &str = "aabbcc0011223344";

#[tokio::test]
async fn seed_rules_with_ratio_sets_stop_at_ratio_and_stop_ratio() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.set_torrent_options",
            "params": [[HASH], {"stop_at_ratio": true, "stop_ratio": 2.0}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;

    client
        .set_seed_rules(
            HASH,
            SeedRules {
                ratio: Some(2.0),
                time_minutes: None,
            },
        )
        .await
        .expect("seed rules");
}

#[tokio::test]
async fn seed_rules_with_only_time_skips_wire_call() {
    // Nothing Deluge can apply, so no RPC at all.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    client
        .set_seed_rules(
            HASH,
            SeedRules {
                ratio: None,
                time_minutes: Some(120),
            },
        )
        .await
        .expect("must not error when there's nothing to send");
}

#[tokio::test]
async fn seed_rules_empty_skips_wire_call() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    client
        .set_seed_rules(HASH, SeedRules::default())
        .await
        .expect("empty rules must no-op");
}
