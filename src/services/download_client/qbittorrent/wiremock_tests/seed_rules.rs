//! `set_seed_rules` through `/api/v2/torrents/setShareLimits`: a `None`
//! limit goes as `-2` (the global limit), never `-1` (no limit), which
//! would switch off the user's global limits.

use wiremock::matchers::{body_string_contains, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::fixture::new_fixture as bare_fixture;
use crate::services::download_client::qbittorrent::QbitClient;
use crate::services::download_client::{DownloadClient, SeedRules};

const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";

/// What `torrents/info?hashes=` answers for a torrent the session holds.
fn in_session() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(format!(
        r#"[{{"hash":"{HASH}","name":"n","size":1,"progress":0.0,"dlspeed":0,"state":"metaDL","category":"ryokan-test","eta":0}}]"#
    ))
}

/// A fixture whose qBittorrent already holds the torrent, so the limits
/// are sent without waiting.
async fn new_fixture() -> (MockServer, QbitClient) {
    let (server, client) = bare_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(query_param("hashes", HASH))
        .respond_with(in_session())
        .mount(&server)
        .await;
    (server, client)
}

#[tokio::test]
async fn seed_rules_with_ratio_only_passes_minus_two_for_time() {
    let (server, client) = new_fixture().await;
    // A whole ratio goes out as "2", not "2.0".
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .and(body_string_contains(format!("hashes={}", HASH)))
        .and(body_string_contains("ratioLimit=2&"))
        .and(body_string_contains("seedingTimeLimit=-2"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let rules = SeedRules {
        ratio: Some(2.0),
        time_minutes: None,
    };
    client
        .set_seed_rules(HASH, rules)
        .await
        .expect("seed rules");
}

#[tokio::test]
async fn seed_rules_with_time_only_passes_minus_two_for_ratio() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .and(body_string_contains("ratioLimit=-2"))
        .and(body_string_contains("seedingTimeLimit=120"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let rules = SeedRules {
        ratio: None,
        time_minutes: Some(120),
    };
    client
        .set_seed_rules(HASH, rules)
        .await
        .expect("seed rules");
}

#[tokio::test]
async fn seed_rules_with_both_fields_sends_both_to_qbit() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .and(body_string_contains("ratioLimit=1.5"))
        .and(body_string_contains("seedingTimeLimit=60"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let rules = SeedRules {
        ratio: Some(1.5),
        time_minutes: Some(60),
    };
    client
        .set_seed_rules(HASH, rules)
        .await
        .expect("seed rules");
}

#[tokio::test]
async fn seed_rules_failure_status_surfaces_as_err() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
        .mount(&server)
        .await;
    let result = client
        .set_seed_rules(
            HASH,
            SeedRules {
                ratio: Some(1.0),
                time_minutes: None,
            },
        )
        .await;
    let err = result.expect_err("must surface non-200 as Err");
    assert!(err.contains("403"), "error must mention status: {err}");
}

#[tokio::test]
async fn seed_rules_send_the_two_parameters_qbittorrent_5_3_requires() {
    // qBittorrent 5.3.0 answers 400 "Missing required parameters"
    // without `shareLimitAction` and `shareLimitsMode`; the mock does
    // the same.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .and(body_string_contains("shareLimitAction=Default"))
        .and(body_string_contains("shareLimitsMode=Default"))
        .and(body_string_contains("inactiveSeedingTimeLimit=-2"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string("Missing required parameters: shareLimitAction, shareLimitsMode"),
        )
        .mount(&server)
        .await;
    client
        .set_seed_rules(
            HASH,
            SeedRules {
                ratio: Some(2.5),
                time_minutes: Some(77),
            },
        )
        .await
        .expect("qBittorrent 5.3 takes the limits");
}

#[tokio::test]
async fn seed_rules_wait_for_the_torrent_to_be_in_the_session() {
    // `torrents/add` answers before the torrent is in the session, and
    // `setShareLimits` for a hash the session doesn't hold is a 200 that
    // changes nothing (qBittorrent 5.3.0). The first two lookups find
    // nothing; the limits go only once the third finds the torrent.
    let (server, client) = bare_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(query_param("hashes", HASH))
        .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(query_param("hashes", HASH))
        .respond_with(in_session())
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .and(body_string_contains("ratioLimit=2.5"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    client
        .set_seed_rules(
            HASH,
            SeedRules {
                ratio: Some(2.5),
                time_minutes: None,
            },
        )
        .await
        .expect("the limits are set once the torrent is there");
}

#[tokio::test]
async fn seed_rules_say_so_when_the_torrent_never_appears() {
    // An error the caller logs, and nothing sent.
    let (server, client) = bare_fixture().await;
    let client = client.with_session_wait(std::time::Duration::from_millis(300));
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let err = client
        .set_seed_rules(
            HASH,
            SeedRules {
                ratio: Some(2.5),
                time_minutes: None,
            },
        )
        .await
        .expect_err("a torrent that never appears is an error");
    assert!(err.contains("not in the session"), "{err}");
}

/// The list a sweep reads right after must show the new limits: under the
/// old ones a torrent stopped at ratio 0 is done, and is deleted.
#[tokio::test]
async fn seed_rules_are_seen_by_the_next_list() {
    let (server, client) = new_fixture().await;
    let stopped = |max_ratio: f64| {
        ResponseTemplate::new(200).set_body_string(format!(
            r#"[{{"hash":"{HASH}","name":"n","size":1,"progress":1.0,"dlspeed":0,"state":"stoppedUP","category":"ryokan-test","eta":0,"ratio":0.0,"max_ratio":{max_ratio}}}]"#
        ))
    };
    let list = || Mock::given(method("GET")).and(path("/api/v2/torrents/info"));
    list()
        .respond_with(stopped(0.0))
        .up_to_n_times(1)
        .with_priority(6)
        .mount(&server)
        .await;
    list()
        .respond_with(stopped(1.0))
        .with_priority(7)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/setShareLimits"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    assert!(client.list_scoped().await.unwrap()[0].seeding_done);
    client
        .set_seed_rules(
            HASH,
            SeedRules {
                ratio: Some(1.0),
                time_minutes: Some(4320),
            },
        )
        .await
        .expect("seed rules");
    assert!(!client.list_scoped().await.unwrap()[0].seeding_done);
}
