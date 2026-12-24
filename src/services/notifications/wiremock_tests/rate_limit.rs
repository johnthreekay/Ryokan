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

/// Discord's limit for one webhook: 5 places, one of them free again every
/// 0.4 seconds. The 429 has a real one's two times: the header counts
/// milliseconds until every place is free, the body seconds until the next.
struct DiscordBucket {
    all_free_at: Mutex<Instant>,
    taken: Taken,
}

impl DiscordBucket {
    fn new(taken: &Taken) -> Self {
        Self {
            all_free_at: Mutex::new(Instant::now()),
            taken: taken.clone(),
        }
    }
}

impl Respond for DiscordBucket {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let place = Duration::from_millis(400);
        let mut all_free_at = self.all_free_at.lock().unwrap();
        let now = Instant::now();
        let all_free_in = all_free_at.saturating_duration_since(now);
        if all_free_in > place * 4 {
            let next = (all_free_in - place * 4).as_secs_f64().max(0.3);
            return ResponseTemplate::new(429)
                .insert_header("Retry-After", all_free_in.as_millis().to_string())
                .set_body_json(serde_json::json!({
                    "message": "You are being rate limited.",
                    "retry_after": next,
                    "global": false,
                }));
        }
        *all_free_at = now + all_free_in + place;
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
        change: Default::default(),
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
    let server = receiver(DiscordBucket::new(&taken)).await;
    let db = in_memory_pool().await;
    let url = format!("{}/api/webhooks/123/abc", server.uri());
    let cache = saved(&db, DiscordProvider::new(1, "p".into(), url, db.clone())).await;

    // One Imported per file, about 80 ms apart on a live instance.
    for episode in 1..=12 {
        dispatch(&cache, db.clone(), imported(episode));
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    assert_eq!(titles(&wait_for(&taken, 12).await), pack());
}

/// The title of each Discord message.
fn titles(messages: &[serde_json::Value]) -> Vec<String> {
    messages
        .iter()
        .map(|body| body["embeds"][0]["title"].as_str().unwrap().to_string())
        .collect()
}

/// The titles of the twelve imports.
fn pack() -> Vec<String> {
    (1..=12)
        .map(|episode| format!("Imported: FX Senshi Kurumi-chan E{episode:02}"))
        .collect()
}

/// Another app posts to the same webhook meanwhile, faster than places
/// come free, and takes most of the ones Discord names.
#[tokio::test]
async fn every_import_reaches_a_webhook_another_app_keeps_full() {
    let taken = Taken::default();
    let server = receiver(DiscordBucket::new(&taken)).await;
    let db = in_memory_pool().await;
    let url = format!("{}/api/webhooks/123/abc", server.uri());
    let cache = saved(
        &db,
        DiscordProvider::new(1, "p".into(), url.clone(), db.clone()),
    )
    .await;

    let other_app = tokio::spawn(async move {
        let client = reqwest::Client::new();
        let message = serde_json::json!({"embeds": [{"title": "another app"}]});
        for _ in 0..60 {
            let _ = client.post(&url).json(&message).send().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    for episode in 1..=12 {
        dispatch(&cache, db.clone(), imported(episode));
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    other_app.await.unwrap();

    let ours = || {
        let mut titles = titles(&taken.lock().unwrap());
        titles.retain(|title| title != "another app");
        titles
    };
    for _ in 0..750 {
        if ours().len() >= 12 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(ours(), pack());
}

/// A 429 with a time no event can wait for, as Discord's header reads
/// without its body, is tried again like one that names none.
#[tokio::test]
async fn a_wait_over_the_cap_does_not_give_the_event_up() {
    let taken = Taken::default();
    let server = receiver(OnceThenOk {
        first: Mutex::new(Some(
            ResponseTemplate::new(429).insert_header("Retry-After", "1755"),
        )),
        taken: taken.clone(),
    })
    .await;
    let db = in_memory_pool().await;
    let cache = saved(&db, webhook(&server)).await;
    dispatch(&cache, db.clone(), imported(1));
    let bodies = wait_for(&taken, 1).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["data"]["episode_number"], 1);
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
