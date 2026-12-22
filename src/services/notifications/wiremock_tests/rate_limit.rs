//! A whole import pass against a receiver's rate limit: every event
//! arrives, once and in order.

use crate::services::notifications::discord::DiscordProvider;
use crate::services::notifications::webhook::{WebhookConfig, WebhookProvider};
use crate::services::notifications::{NotificationEvent, NotificationProvider, dispatch, store};
use crate::test_support::in_memory_pool;
use sqlx::SqlitePool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// The bodies a receiver took, in order.
type Taken = Arc<Mutex<Vec<serde_json::Value>>>;

/// Discord's bucket for one webhook: 5 requests in 2 seconds, then 429.
struct DiscordBucket {
    window: Mutex<(Instant, usize)>,
    taken: Taken,
}

impl Respond for DiscordBucket {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut window = self.window.lock().unwrap();
        if window.0.elapsed() >= Duration::from_secs(2) {
            *window = (Instant::now(), 0);
        }
        if window.1 == 5 {
            let left = 2.0 - window.0.elapsed().as_secs_f64();
            return ResponseTemplate::new(429)
                .insert_header("Retry-After", format!("{left:.3}"))
                .set_body_string(r#"{"message":"You are being rate limited.","global":false}"#);
        }
        window.1 += 1;
        self.taken
            .lock()
            .unwrap()
            .push(request.body_json().unwrap());
        ResponseTemplate::new(204)
    }
}

/// Answers the first request with `first` and takes every other one.
struct OnceThenOk {
    first: Mutex<Option<ResponseTemplate>>,
    taken: Taken,
}

impl Respond for OnceThenOk {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if let Some(refusal) = self.first.lock().unwrap().take() {
            return refusal;
        }
        self.taken
            .lock()
            .unwrap()
            .push(request.body_json().unwrap());
        ResponseTemplate::new(200)
    }
}

async fn receiver(respond: impl Respond + 'static) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(respond)
        .mount(&server)
        .await;
    server
}

type Cache = Arc<RwLock<Arc<Vec<Arc<dyn NotificationProvider>>>>>;

/// A saved provider 1 with the default events ticked, alone in the cache.
async fn saved(db: &SqlitePool, provider: impl NotificationProvider + 'static) -> Cache {
    sqlx::query(
        "INSERT INTO notification_providers (id, name, kind, enabled, config_json)
         VALUES (1, 'p', ?, 1, '{}')",
    )
    .bind(provider.kind())
    .execute(db)
    .await
    .unwrap();
    store::seed_default_matrix(db, 1).await.unwrap();
    let provider: Arc<dyn NotificationProvider> = Arc::new(provider);
    Arc::new(RwLock::new(Arc::new(vec![provider])))
}

fn webhook(server: &MockServer) -> WebhookProvider {
    WebhookProvider::new(
        1,
        "p".into(),
        WebhookConfig {
            url: format!("{}/hook", server.uri()),
            secret: None,
            headers: Vec::new(),
        },
    )
}

fn imported(episode: i32) -> NotificationEvent {
    NotificationEvent::Imported {
        series_id: 1,
        series_title: "FX Senshi Kurumi-chan".into(),
        episode_number: episode,
        special: false,
        source_path: format!(
            "/downloads/[SubsPlease] FX Senshi Kurumi-chan - {episode:02} (1080p).mkv"
        ),
        dest_path: format!(
            "/media/FX Senshi Kurumi-chan/Season 01/FX Senshi Kurumi-chan - S01E{episode:02}.mkv"
        ),
        quality_tag: "WEB-1080p".into(),
    }
}

/// What was taken once there are `count`, or after 15 seconds.
async fn wait_for(taken: &Taken, count: usize) -> Vec<serde_json::Value> {
    for _ in 0..750 {
        if taken.lock().unwrap().len() >= count {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Time for one too many.
    tokio::time::sleep(Duration::from_millis(300)).await;
    taken.lock().unwrap().clone()
}

#[tokio::test]
async fn every_import_of_a_twelve_file_pack_reaches_discord_in_order() {
    let taken = Taken::default();
    let server = receiver(DiscordBucket {
        window: Mutex::new((Instant::now(), 0)),
        taken: taken.clone(),
    })
    .await;
    let db = in_memory_pool().await;
    let url = format!("{}/api/webhooks/123/abc", server.uri());
    let cache = saved(&db, DiscordProvider::new(1, "p".into(), url, db.clone())).await;

    // One Imported per file, about 80 ms apart on a live instance.
    for episode in 1..=12 {
        dispatch(&cache, db.clone(), imported(episode));
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    let titles: Vec<String> = wait_for(&taken, 12)
        .await
        .iter()
        .map(|body| body["embeds"][0]["title"].as_str().unwrap().to_string())
        .collect();
    let all: Vec<String> = (1..=12)
        .map(|episode| format!("Imported: FX Senshi Kurumi-chan E{episode:02}"))
        .collect();
    assert_eq!(titles, all);
}

#[tokio::test]
async fn a_webhook_that_names_no_time_gets_its_event_again() {
    let taken = Taken::default();
    let server = receiver(OnceThenOk {
        first: Mutex::new(Some(ResponseTemplate::new(429))),
        taken: taken.clone(),
    })
    .await;
    let db = in_memory_pool().await;
    let cache = saved(&db, webhook(&server)).await;
    dispatch(&cache, db.clone(), imported(1));
    dispatch(&cache, db.clone(), imported(2));
    let mut episodes: Vec<i64> = wait_for(&taken, 2)
        .await
        .iter()
        .map(|body| body["data"]["episode_number"].as_i64().unwrap())
        .collect();
    episodes.sort_unstable();
    assert_eq!(episodes, vec![1, 2]);
}

/// The receiver may have acted on an event it answered with a 500, so it
/// is not sent twice, and the events behind it still go out.
#[tokio::test]
async fn an_event_refused_for_another_reason_is_not_sent_again() {
    let taken = Taken::default();
    let server = receiver(OnceThenOk {
        first: Mutex::new(Some(ResponseTemplate::new(500))),
        taken: taken.clone(),
    })
    .await;
    let db = in_memory_pool().await;
    let cache = saved(&db, webhook(&server)).await;
    dispatch(&cache, db.clone(), imported(1));
    tokio::time::sleep(Duration::from_millis(300)).await;
    dispatch(&cache, db.clone(), imported(2));
    let bodies = wait_for(&taken, 1).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["data"]["episode_number"], 2);
    let failed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message = 'send failed'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(failed, 1);
}

/// Disabling a provider takes it out of the cache. What waits for the
/// receiver by then is not sent after all.
#[tokio::test]
async fn an_event_that_waits_is_dropped_when_its_provider_is_disabled() {
    let taken = Taken::default();
    let server = receiver(OnceThenOk {
        first: Mutex::new(Some(
            ResponseTemplate::new(429).insert_header("Retry-After", "1"),
        )),
        taken: taken.clone(),
    })
    .await;
    let db = in_memory_pool().await;
    let cache = saved(&db, webhook(&server)).await;
    dispatch(&cache, db.clone(), imported(1));
    dispatch(&cache, db.clone(), imported(2));
    tokio::time::sleep(Duration::from_millis(300)).await;
    *cache.write().await = Arc::new(Vec::new());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "the one the receiver refused");
    assert!(taken.lock().unwrap().is_empty());
}
