//! `set_seed_rules` as `torrent-set` with `seedRatioLimit` / `seedRatioMode`
//! and `seedIdleLimit` / `seedIdleMode` (mode 1 = per-torrent override). A
//! `None` rule is omitted so an earlier per-torrent setting stays.

use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{TEST_SESSION_ID, calls_to, install_rpc, new_fixture};
use crate::services::download_client::{DownloadClient, SeedRules};

const HASH: &str = "aabbcc0011223344";

#[tokio::test]
async fn seed_rules_with_ratio_sets_mode_one_and_limit() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-set",
            "arguments": {
                "ids": [HASH],
                "seedRatioLimit": 2.0,
                "seedRatioMode": 1,
            }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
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
async fn seed_rules_with_time_sets_idle_limit_minutes() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-set",
            "arguments": {
                "ids": [HASH],
                "seedIdleLimit": 60,
                "seedIdleMode": 1,
            }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client
        .set_seed_rules(
            HASH,
            SeedRules {
                ratio: None,
                time_minutes: Some(60),
            },
        )
        .await
        .expect("seed rules");
}

#[tokio::test]
async fn seed_rules_empty_skips_wire_call() {
    // No rules: no `torrent-set` at all.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    client
        .set_seed_rules(HASH, SeedRules::default())
        .await
        .expect("empty rules must no-op");
}

/// Transmission keeps the idle limit in 16 bits and drops the rest without
/// an error: a year came out as 22 hours, after which it stopped the
/// torrent and the finished-seed sweep removed it with its data. A longer
/// seed time than it can hold is no idle limit at all.
#[tokio::test]
async fn a_seed_time_past_transmissions_longest_is_sent_as_no_idle_limit() {
    let (server, client) = new_fixture().await;
    install_rpc(&server, "torrent-set", json!({})).await;
    for time_minutes in [65_535, 65_536, 525_600] {
        client
            .set_seed_rules(
                HASH,
                SeedRules {
                    ratio: Some(2.0),
                    time_minutes: Some(time_minutes),
                },
            )
            .await
            .expect("seed rules");
    }
    let ratio = |idle: serde_json::Value| {
        let mut args = json!({"ids": [HASH], "seedRatioLimit": 2.0, "seedRatioMode": 1});
        args.as_object_mut()
            .unwrap()
            .extend(idle.as_object().unwrap().clone());
        args
    };
    assert_eq!(
        calls_to(&server, "torrent-set").await,
        [
            ratio(json!({"seedIdleLimit": 65_535, "seedIdleMode": 1})),
            ratio(json!({"seedIdleMode": 2})),
            ratio(json!({"seedIdleMode": 2})),
        ]
    );
}
