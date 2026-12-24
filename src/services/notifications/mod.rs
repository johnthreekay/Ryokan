//! Outbound notification dispatch: the provider trait, the event
//! taxonomy, the swap-on-write provider cache and the fan-out.
//!
//! `dispatch` is fire-and-forget: it spawns a task so a hung receiver
//! can't block the operation that raised the event, and each provider's
//! `send` runs under a 5 s timeout. The sends to one address take turns
//! and wait out its rate limit (`lane`). Any other failed send is logged
//! under `LogCategory::Notifications` and dropped.

use async_trait::async_trait;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

pub mod discord;
pub mod event;
pub mod kodi;
mod lane;
pub mod script;
pub mod store;
pub mod webhook;

#[cfg(test)]
mod wiremock_tests;

pub use event::{ALL_EVENT_KINDS, DEFAULT_ON_EVENT_KINDS, LibraryChange, NotificationEvent};
pub use store::list_enabled;

use crate::models::log::LogCategory;
use crate::process_wide::ProcessWide;
use crate::services::health::outcomes::{self, Service};

/// Outer ceiling on one provider's send. The provider's own client
/// timeout may be shorter.
const PROVIDER_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// One configured outbound destination (one webhook URL, one Discord
/// webhook, one script).
#[async_trait]
pub trait NotificationProvider: Send + Sync {
    /// `notification_providers.id`: keys the per-event matrix and the
    /// test-send endpoint.
    fn id(&self) -> i64;

    /// User-given label, for log lines and the Settings UI.
    fn name(&self) -> &str;

    /// Must match the row's `kind` column.
    fn kind(&self) -> &'static str;

    /// The address its sends go to, for the providers whose receiver can
    /// limit how fast it takes them. Events for one address are sent one
    /// at a time. `None`: a send waits for no other.
    fn receiver(&self) -> Option<&str> {
        None
    }

    /// Whether it does anything with this event. One it doesn't is not
    /// sent, ticked or not.
    fn handles(&self, _event: &NotificationEvent) -> bool {
        true
    }

    /// Whether `send` leaves this event's work to a worker of its own,
    /// which logs how it ended.
    fn queues(&self, _event: &NotificationEvent) -> bool {
        false
    }

    /// `Err` on a transport failure or a non-2xx answer. The dispatcher
    /// does the logging.
    async fn send(&self, event: &NotificationEvent) -> Result<(), SendError>;
}

/// Why a send failed. Displays as the reason alone.
#[derive(Debug, Clone)]
pub enum SendError {
    /// The receiver took nothing because events come too fast (429).
    /// `retry_after` is how long it asked to be left alone, if it said.
    RateLimited {
        retry_after: Option<Duration>,
        reason: String,
    },
    /// No answer from a receiver that is switched off as often as not (a
    /// TV box). Logged, but no problem with the setup.
    Unreachable(String),
    Failed(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::RateLimited { reason, .. }
            | SendError::Unreachable(reason)
            | SendError::Failed(reason) => f.write_str(reason),
        }
    }
}

impl From<String> for SendError {
    fn from(reason: String) -> Self {
        SendError::Failed(reason)
    }
}

/// Tells System, Health how a send to a provider went.
fn tell_health<T>(provider_id: i64, sent: Result<T, &SendError>) {
    let provider = Service::Provider(provider_id);
    match sent {
        Ok(_) => outcomes::worked(provider),
        Err(SendError::Unreachable(_)) => {}
        Err(e) => outcomes::failed(provider, &e.to_string()),
    }
}

/// An answer's `Retry-After` in seconds, which may be fractional. A date,
/// or a number no wait can have (infinity, NaN), is `None`.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(reqwest::header::RETRY_AFTER)?;
    let secs: f64 = value.to_str().ok()?.trim().parse().ok()?;
    Duration::try_from_secs_f64(secs).ok()
}

/// The receiver's HTTP status and a truncated body, shown inline by the
/// Settings UI's "Send test" button.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct TestSendResult {
    pub status: u16,
    pub body: String,
}

/// Swap-on-write, like `IndexerCache`: the inner `Arc<Vec<_>>` is cloned
/// out under the read lock and walked lock-free.
pub type NotificationProviders = Arc<RwLock<Arc<Vec<Arc<dyn NotificationProvider>>>>>;

/// The cache before the first rebuild.
pub fn empty_cache() -> NotificationProviders {
    Arc::new(RwLock::new(Arc::new(Vec::new())))
}

/// Sends `event` to every provider that has its kind ticked in
/// `notification_settings` (a missing row means off). Returns at once;
/// each failure or timeout is a `Notifications` warn row.
pub fn dispatch(cache: &NotificationProviders, db: SqlitePool, event: NotificationEvent) {
    dispatch_holding(cache, db, event, None);
}

/// [`dispatch`], keeping `claim` until every script's run is queued, with
/// a claim of its own. Not until the other providers are done: a receiver
/// with a rate limit can take minutes, and the claim holds up imports.
fn dispatch_holding(
    cache: &NotificationProviders,
    db: SqlitePool,
    event: NotificationEvent,
    claim: Option<script::Claim>,
) {
    let cache = cache.clone();
    tokio::spawn(async move {
        let _claim = claim;
        let providers = cache.read().await.clone();
        // One task per provider so a slow or panicking provider can't hold
        // up or abort its peers' sends.
        let mut scripts = Vec::new();
        for provider in providers.iter() {
            let sent = tokio::spawn(fan_out_one(
                cache.clone(),
                provider.id(),
                db.clone(),
                event.clone(),
            ));
            if provider.kind() == "script" {
                scripts.push(sent);
            }
        }
        for queued in scripts {
            let _ = queued.await;
        }
    });
}

/// Awaited send to one provider, bypassing the per-event matrix so a
/// test of an event kind that is off still goes out.
pub async fn send_to(
    cache: &NotificationProviders,
    provider_id: i64,
    event: NotificationEvent,
) -> Result<(), String> {
    let providers = cache.read().await.clone();
    let provider = providers
        .iter()
        .find(|p| p.id() == provider_id)
        .cloned()
        .ok_or_else(|| format!("notification provider #{provider_id} not in cache"))?;
    match tokio::time::timeout(PROVIDER_SEND_TIMEOUT, provider.send(&event)).await {
        Ok(Ok(())) => {
            outcomes::worked(Service::Provider(provider_id));
            Ok(())
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!(
            "notification provider {} ({}) timed out after {}s",
            provider.name(),
            provider.kind(),
            PROVIDER_SEND_TIMEOUT.as_secs(),
        )),
    }
}

/// The provider as it is now, if it wants `event`. A missing matrix row
/// means off; provider creation seeds `DEFAULT_ON_EVENT_KINDS`.
async fn wanted_by(
    cache: &NotificationProviders,
    db: &SqlitePool,
    provider_id: i64,
    event: &NotificationEvent,
) -> Option<Arc<dyn NotificationProvider>> {
    let providers = cache.read().await.clone();
    let provider = providers
        .iter()
        .find(|p| p.id() == provider_id && p.handles(event))?;
    match store::matrix_for_provider(db, provider_id).await {
        Ok(matrix) => matrix
            .get(event.kind())
            .copied()
            .unwrap_or(false)
            .then(|| provider.clone()),
        Err(e) => {
            crate::services::logger::warn(
                db,
                LogCategory::Notifications,
                "matrix lookup failed",
                &format!(
                    "provider={} kind={} err={}",
                    provider.name(),
                    provider.kind(),
                    truncate(&e.to_string(), 200),
                ),
            )
            .await;
            None
        }
    }
}

async fn fan_out_one(
    cache: NotificationProviders,
    provider_id: i64,
    db: SqlitePool,
    event: NotificationEvent,
) {
    let event_kind = event.kind();
    let Some(provider) = wanted_by(&cache, &db, provider_id, &event).await else {
        return;
    };
    let lane = match provider.receiver() {
        Some(receiver) => match lane::join(receiver) {
            Some(lane) => Some(lane),
            None => {
                crate::services::logger::warn(
                    &db,
                    LogCategory::Notifications,
                    "send failed",
                    &format!(
                        "provider={} kind={} event={} err={} events are already waiting to be sent there",
                        provider.name(),
                        provider.kind(),
                        event_kind,
                        lane::LANE_CAPACITY,
                    ),
                )
                .await;
                return;
            }
        },
        None => None,
    };
    let _turn = match &lane {
        Some(lane) => Some(lane.lock().await),
        None => None,
    };

    let mut tries = 0;
    loop {
        // Asked again after every wait, so deleting, disabling or changing
        // the provider, or unticking the event, reaches what still waits.
        let Some(provider) = wanted_by(&cache, &db, provider_id, &event).await else {
            return;
        };
        let who = format!(
            "provider={} kind={} event={}",
            provider.name(),
            provider.kind(),
            event_kind
        );
        tries += 1;
        match tokio::time::timeout(PROVIDER_SEND_TIMEOUT, provider.send(&event)).await {
            Ok(Ok(())) => {
                let message = if provider.queues(&event) {
                    "queued"
                } else {
                    outcomes::worked(Service::Provider(provider_id));
                    "sent"
                };
                crate::services::logger::info(&db, LogCategory::Notifications, message, &who).await;
                return;
            }
            Ok(Err(e)) => {
                if let Some(wait) = lane::retry_in(&e, tries) {
                    tracing::debug!("notifications: {who} is rate-limited, waiting {wait:?}: {e}");
                    tokio::time::sleep(wait).await;
                    continue;
                }
                tell_health::<()>(provider_id, Err(&e));
                crate::services::logger::warn(
                    &db,
                    LogCategory::Notifications,
                    "send failed",
                    &format!("{who} err={}", truncate(&e.to_string(), 500)),
                )
                .await;
                return;
            }
            Err(_) => {
                outcomes::failed(Service::Provider(provider_id), "It didn't answer in time.");
                crate::services::logger::warn(
                    &db,
                    LogCategory::Notifications,
                    "send timed out",
                    &format!("{who} after={}s", PROVIDER_SEND_TIMEOUT.as_secs()),
                )
                .await;
                return;
            }
        }
    }
}

/// At most `max` chars: `s` unchanged when it fits, else the first
/// `max - 1` chars plus an ellipsis. Counts chars, not bytes, so CJK
/// titles never split mid-character. `max == 0` passes `s` through.
pub fn truncate(s: &str, max: usize) -> String {
    if max == 0 || s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The indexer's name from the live cache. `None` for Nyaa-direct
/// (`indexer_id = None`) and for an indexer no longer in the cache.
pub async fn resolve_indexer_name(
    state: &crate::AppState,
    indexer_id: Option<i64>,
) -> Option<String> {
    let id = indexer_id?;
    let snap = state.indexers.read().await.clone();
    snap.iter()
        .find(|i| i.id() == id)
        .map(|i| i.name().to_string())
}

/// The series title for an event: romaji, then english, native, bare
/// title. Ignores `config.title_language` on purpose, since the event
/// JSON is a stable wire contract and every event kind must carry the
/// same title. `None` when the row is missing or every title is empty;
/// callers then skip the event rather than send an empty title.
async fn resolve_series_title(db: &SqlitePool, series_id: i64) -> Option<String> {
    sqlx::query_scalar(
        "SELECT CASE
                  WHEN COALESCE(title_romaji, '') <> '' THEN title_romaji
                  WHEN COALESCE(title_english, '') <> '' THEN title_english
                  WHEN COALESCE(title_native, '') <> '' THEN title_native
                  ELSE title
                END
         FROM series WHERE id = ?",
    )
    .bind(series_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .filter(|s: &String| !s.is_empty())
}

/// What the event says about the library for a provider that looks the
/// series up in one of its own.
async fn library_change(db: &SqlitePool, series_id: i64, file_gone: bool) -> LibraryChange {
    let row = crate::models::series::get_by_id(db, series_id).await;
    let Ok(Some(series)) = row else {
        return LibraryChange {
            file_gone,
            ..Default::default()
        };
    };
    let titles = [
        series.title_english,
        series.title_romaji,
        series.title_native,
        series.title,
    ];
    LibraryChange {
        anilist_id: series.anilist_id,
        titles: titles.into_iter().filter(|t| !t.is_empty()).collect(),
        file_gone,
    }
}

/// Dispatches a `Grabbed` event.
#[allow(clippy::too_many_arguments)]
pub async fn emit_grabbed(
    state: &crate::AppState,
    series_id: i64,
    episode_number: i32,
    release_title: &str,
    indexer: Option<String>,
    score: Option<i32>,
    client_kind: Option<String>,
) {
    let providers = state.notification_providers.read().await.clone();
    if providers.is_empty() {
        return;
    }
    let Some(series_title) = resolve_series_title(&state.db, series_id).await else {
        tracing::debug!(
            "notifications::emit_grabbed: series #{series_id} not found, skipping dispatch"
        );
        return;
    };
    dispatch(
        &state.notification_providers,
        state.db.clone(),
        NotificationEvent::Grabbed {
            series_id,
            series_title,
            episode_number,
            release_title: release_title.to_string(),
            indexer,
            score,
            client_kind,
        },
    );
}

/// A grab's files named a different series. One event per grab row,
/// since the verdict is stamped once.
pub async fn emit_misgrabbed(
    state: &crate::AppState,
    series_id: i64,
    release_title: &str,
    hash: &str,
    files: Vec<String>,
    action: &str,
) {
    let providers = state.notification_providers.read().await.clone();
    if providers.is_empty() {
        return;
    }
    let Some(series_title) = resolve_series_title(&state.db, series_id).await else {
        tracing::debug!(
            "notifications::emit_misgrabbed: series #{series_id} not found, skipping dispatch"
        );
        return;
    };
    dispatch(
        &state.notification_providers,
        state.db.clone(),
        NotificationEvent::Misgrabbed {
            series_id,
            series_title,
            release_title: release_title.to_string(),
            hash: hash.to_string(),
            files,
            action: action.to_string(),
        },
    );
}

/// Dispatches an `Imported` event for one imported file. `special`: it
/// went to the Specials folder, and `episode_number` counts there.
/// `replaced`: it is an upgrade, and the old file is gone.
#[allow(clippy::too_many_arguments)]
pub async fn emit_imported(
    state: &crate::AppState,
    series_id: i64,
    episode_number: i32,
    special: bool,
    replaced: bool,
    source_path: &str,
    dest_path: &str,
) {
    let providers = state.notification_providers.read().await.clone();
    if providers.is_empty() {
        return;
    }
    let Some(series_title) = resolve_series_title(&state.db, series_id).await else {
        tracing::debug!(
            "notifications::emit_imported: series #{series_id} not found, skipping dispatch"
        );
        return;
    };
    // Best effort: no tag row sends an empty tag, not no event. A special
    // has none, and the row of its number is an episode's.
    let quality_tag: String = sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(quality_tag, '') FROM episode_quality_tags
             WHERE series_id = ? AND episode_number = ? AND NOT ?",
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(special)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    let event = NotificationEvent::Imported {
        series_id,
        series_title,
        episode_number,
        special,
        source_path: source_path.to_string(),
        dest_path: dest_path.to_string(),
        quality_tag,
        change: library_change(&state.db, series_id, replaced).await,
    };
    // Claimed here, not only when the spawned task queues the run: the
    // import goes straight on to the next download, which can be a better
    // release of this episode.
    let claim = if providers.iter().any(|p| p.kind() == "script") {
        script::claim(&event)
    } else {
        None
    };
    dispatch_holding(
        &state.notification_providers,
        state.db.clone(),
        event,
        claim,
    );
}

/// Dispatches an `ImportFailed` event. `episode_number` is `None` when
/// the failure came before the file's number was read.
pub async fn emit_import_failed(
    state: &crate::AppState,
    series_id: i64,
    episode_number: Option<i32>,
    source_path: &str,
    reason: &str,
) {
    let providers = state.notification_providers.read().await.clone();
    if providers.is_empty() {
        return;
    }
    let Some(series_title) = resolve_series_title(&state.db, series_id).await else {
        tracing::debug!(
            "notifications::emit_import_failed: series #{series_id} not found, skipping dispatch"
        );
        return;
    };
    dispatch(
        &state.notification_providers,
        state.db.clone(),
        NotificationEvent::ImportFailed {
            series_id,
            series_title,
            episode_number,
            source_path: source_path.to_string(),
            reason: reason.to_string(),
        },
    );
}

/// Dispatches a `Deleted` event: an episode's file, or with no
/// `episode_number` the series' files. Called while the series still has
/// its row, which names it.
pub async fn emit_deleted(
    state: &crate::AppState,
    series_id: i64,
    episode_number: Option<i32>,
    path: &str,
) {
    let providers = state.notification_providers.read().await.clone();
    if providers.is_empty() {
        return;
    }
    let Some(series_title) = resolve_series_title(&state.db, series_id).await else {
        tracing::debug!(
            "notifications::emit_deleted: series #{series_id} not found, skipping dispatch"
        );
        return;
    };
    dispatch(
        &state.notification_providers,
        state.db.clone(),
        NotificationEvent::Deleted {
            series_id,
            series_title,
            episode_number,
            path: path.to_string(),
            change: library_change(&state.db, series_id, true).await,
        },
    );
}

/// Dispatches a `ClassifierNeedsReview` event. Off by default in the
/// matrix because a reclassify sweep can raise hundreds at once.
/// `confidence` is the classifier's, 0.0 to 1.0; the event carries it as
/// a percent.
pub async fn emit_classifier_needs_review(
    state: &crate::AppState,
    series_id: i64,
    episode_number: i32,
    confidence: f32,
    verdict_summary: &str,
) {
    let providers = state.notification_providers.read().await.clone();
    if providers.is_empty() {
        return;
    }
    let Some(series_title) = resolve_series_title(&state.db, series_id).await else {
        tracing::debug!(
            "notifications::emit_classifier_needs_review: series #{series_id} not found, skipping dispatch"
        );
        return;
    };
    dispatch(
        &state.notification_providers,
        state.db.clone(),
        NotificationEvent::ClassifierNeedsReview {
            series_id,
            series_title,
            episode_number,
            confidence: (confidence * 100.0).round() as i32,
            verdict_summary: verdict_summary.to_string(),
        },
    );
}

/// Per-id cooldown for `IndexerDown` and `DownloadClientUnreachable`,
/// which come from paths (RSS poll, status probe) that fail dozens of
/// times an hour for one broken target. Per id, so two broken indexers
/// each get their first ping.
const HEALTH_DEDUP_WINDOW: Duration = Duration::from_secs(60 * 60);

static INDEXER_DOWN_FIRED: ProcessWide<StdMutex<HashMap<i64, Instant>>> =
    ProcessWide::new(|| StdMutex::new(HashMap::new()));

static DC_UNREACHABLE_FIRED: ProcessWide<StdMutex<HashMap<i64, Instant>>> =
    ProcessWide::new(|| StdMutex::new(HashMap::new()));

/// True when the event should fire, and then stamps `now`.
fn dedup_check(map: &StdMutex<HashMap<i64, Instant>>, id: i64) -> bool {
    let Ok(mut guard) = map.lock() else {
        // Poisoned: send rather than swallow the event.
        return true;
    };
    let now = Instant::now();
    match guard.get(&id) {
        Some(prev) if now.duration_since(*prev) < HEALTH_DEDUP_WINDOW => false,
        _ => {
            guard.insert(id, now);
            true
        }
    }
}

/// Test-only: drop the dedup stamp for a single indexer id.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_indexer_down_dedup_for_tests(id: i64) {
    if let Ok(mut g) = INDEXER_DOWN_FIRED.lock() {
        g.remove(&id);
    }
}

/// Test-only: drop the dedup stamp for a single download-client id.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_dc_unreachable_dedup_for_tests(id: i64) {
    if let Ok(mut g) = DC_UNREACHABLE_FIRED.lock() {
        g.remove(&id);
    }
}

/// Dispatches an `IndexerDown` event, at most once an hour per indexer.
/// An indexer no longer in the cache sends nothing.
pub async fn emit_indexer_down(state: &crate::AppState, indexer_id: i64, reason: &str) {
    let providers = state.notification_providers.read().await.clone();
    if providers.is_empty() {
        return;
    }
    if !dedup_check(&INDEXER_DOWN_FIRED, indexer_id) {
        return;
    }
    let Some(indexer_name) = resolve_indexer_name(state, Some(indexer_id)).await else {
        tracing::debug!(
            "notifications::emit_indexer_down: indexer #{indexer_id} not in cache, skipping dispatch"
        );
        return;
    };
    dispatch(
        &state.notification_providers,
        state.db.clone(),
        NotificationEvent::IndexerDown {
            indexer_name,
            reason: reason.to_string(),
        },
    );
}

/// Seconds after `AppState.start_time` during which an unreachable
/// download client goes unreported. Ryokan and its client usually start
/// together, and the client (least of all behind a VPN container) is
/// rarely listening in Ryokan's first seconds. A client still down
/// afterwards is reported by the next sender: the startup probe asks
/// again right then, post-processing at its next pass.
pub const DC_UNREACHABLE_STARTUP_GRACE_SECS: i64 = 90;

/// What is left of [`DC_UNREACHABLE_STARTUP_GRACE_SECS`], or `None`
/// once it is over.
pub fn dc_unreachable_grace_left(state: &crate::AppState) -> Option<std::time::Duration> {
    let uptime = (crate::services::datetime::now() - state.start_time).whole_seconds();
    // A clock set back reads as negative uptime: no grace, or it would
    // last until the clock caught up.
    (0..DC_UNREACHABLE_STARTUP_GRACE_SECS)
        .contains(&uptime)
        .then(|| {
            std::time::Duration::from_secs((DC_UNREACHABLE_STARTUP_GRACE_SECS - uptime) as u64)
        })
}

/// Dispatches a `DownloadClientUnreachable` event, at most once an hour
/// per client and never within [`DC_UNREACHABLE_STARTUP_GRACE_SECS`] of
/// a start. Every sender goes through here, so the grace holds for all.
/// A failure inside the grace leaves no dedup stamp. `client_kind` is
/// the row's kind (`qbittorrent`, `deluge`, ...).
pub async fn emit_download_client_unreachable(
    state: &crate::AppState,
    client_id: i64,
    client_kind: &str,
    reason: &str,
) {
    if dc_unreachable_grace_left(state).is_some() {
        return;
    }
    let providers = state.notification_providers.read().await.clone();
    if providers.is_empty() {
        return;
    }
    if !dedup_check(&DC_UNREACHABLE_FIRED, client_id) {
        return;
    }
    dispatch(
        &state.notification_providers,
        state.db.clone(),
        NotificationEvent::DownloadClientUnreachable {
            client_kind: client_kind.to_string(),
            reason: reason.to_string(),
        },
    );
}

/// Dispatches an `ExternalSyncReLinkRequired` event; `provider` is
/// `"anilist"` or `"mal"`.
pub fn emit_external_sync_relink_required(state: &crate::AppState, provider: &str) {
    dispatch(
        &state.notification_providers,
        state.db.clone(),
        NotificationEvent::ExternalSyncReLinkRequired {
            provider: provider.to_string(),
        },
    );
}

/// Swaps in providers built from every enabled `notification_providers`
/// row. Run at startup and after every settings change to the table.
pub async fn rebuild_notification_providers_cache(cache: &NotificationProviders, db: &SqlitePool) {
    // One rebuild at a time, from the table read to the swap, so the
    // rebuild of an earlier save never swaps in after a later one's
    // (`download_client::rebuild_clients_cache` has the reason).
    static REBUILD_ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _in_order = REBUILD_ORDER.lock().await;
    // A failed read keeps the previous snapshot: a transient DB blip
    // shouldn't silence every provider until the next save.
    let rows = match store::list_enabled(db).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                "notification_providers: failed to load from DB; keeping previous snapshot: {e}"
            );
            return;
        }
    };
    let providers = build_providers(rows, db, script::enabled());
    *cache.write().await = Arc::new(providers);
}

/// One provider object per row; a row that fails to build (unknown kind,
/// bad config, scripts off) is logged and skipped. `scripts_enabled` is
/// [`script::enabled`], passed in so tests cover "off" without touching
/// the process environment.
fn build_providers(
    rows: Vec<store::ProviderRow>,
    db: &SqlitePool,
    scripts_enabled: bool,
) -> Vec<Arc<dyn NotificationProvider>> {
    let mut providers: Vec<Arc<dyn NotificationProvider>> = Vec::new();
    for row in rows {
        let built: Result<Arc<dyn NotificationProvider>, String> = match row.kind.as_str() {
            "webhook" => {
                webhook::WebhookProvider::from_row(row.id, row.name.clone(), &row.config_json)
                    .map(|p| Arc::new(p) as Arc<dyn NotificationProvider>)
            }
            "discord" => discord::DiscordProvider::from_row(
                row.id,
                row.name.clone(),
                &row.config_json,
                db.clone(),
            )
            .map(|p| Arc::new(p) as Arc<dyn NotificationProvider>),
            kodi::KIND => {
                kodi::KodiProvider::from_row(row.id, row.name.clone(), &row.config_json, db.clone())
                    .map(|p| Arc::new(p) as Arc<dyn NotificationProvider>)
            }
            // The row stays, so turning the switch back on restores it.
            "script" if !scripts_enabled => {
                Err(format!("custom scripts are off ({})", script::SWITCH_VAR))
            }
            "script" => script::ScriptProvider::from_row(
                row.id,
                row.name.clone(),
                &row.config_json,
                db.clone(),
            )
            .map(|p| Arc::new(p) as Arc<dyn NotificationProvider>),
            other => Err(format!("unknown kind {other:?}")),
        };
        match built {
            Ok(p) => providers.push(p),
            Err(e) => tracing::warn!(
                "notification_providers: skipping {} #{} ({}): {}",
                row.kind,
                row.id,
                row.name,
                e,
            ),
        }
    }
    providers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts the sends it receives.
    struct RecordingProvider {
        id: i64,
        name: String,
        sent: Arc<AtomicUsize>,
        behavior: Behavior,
    }

    enum Behavior {
        Ok,
        Err(String),
        Hang,
    }

    #[async_trait]
    impl NotificationProvider for RecordingProvider {
        fn id(&self) -> i64 {
            self.id
        }
        fn name(&self) -> &str {
            &self.name
        }
        fn kind(&self) -> &'static str {
            "test"
        }
        async fn send(&self, _event: &NotificationEvent) -> Result<(), SendError> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            match &self.behavior {
                Behavior::Ok => Ok(()),
                Behavior::Err(e) => Err(e.clone().into()),
                Behavior::Hang => {
                    // Hang past the dispatcher's per-provider timeout.
                    tokio::time::sleep(PROVIDER_SEND_TIMEOUT * 3).await;
                    Ok(())
                }
            }
        }
    }

    async fn build_provider(db: &SqlitePool, id: i64, name: &str, seed_defaults: bool) -> i64 {
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json)
             VALUES (?, ?, 'test', 1, '{}') RETURNING id",
        )
        .bind(id)
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap();
        if seed_defaults {
            store::seed_default_matrix(db, row.0).await.unwrap();
        }
        row.0
    }

    fn cache_with(providers: Vec<Arc<dyn NotificationProvider>>) -> NotificationProviders {
        Arc::new(RwLock::new(Arc::new(providers)))
    }

    fn grabbed() -> NotificationEvent {
        NotificationEvent::Grabbed {
            series_id: 1,
            series_title: "Test".into(),
            episode_number: 7,
            release_title: "Test - 07".into(),
            indexer: None,
            score: None,
            client_kind: None,
        }
    }

    /// The pass that imported the file goes on to its next download before
    /// the script's run is queued, and that can be the same episode.
    #[tokio::test]
    async fn an_import_with_a_script_to_run_has_claimed_its_file_on_return() {
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 9023, "Show").await;
        let library = tempfile::tempdir().unwrap();
        let folder = library.path().join("Show");
        let file = folder.join("Season 01/Show - S01E05.mkv");
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let import = || {
            emit_imported(
                &state,
                series_id,
                5,
                false,
                false,
                "",
                file.to_str().unwrap(),
            )
        };

        let sent = Arc::new(AtomicUsize::new(0));
        let id = build_provider(&db, 1, "hook", true).await;
        let hook: Arc<dyn NotificationProvider> = Arc::new(RecordingProvider {
            id,
            name: "hook".into(),
            sent: sent.clone(),
            behavior: Behavior::Ok,
        });
        *state.notification_providers.write().await = Arc::new(vec![hook]);
        import().await;
        assert!(
            script::at_work_on(&folder, 5..=5).is_none(),
            "no script, nothing to wait for"
        );

        let script =
            script::ScriptProvider::from_row(2, "post".into(), r#"{"path": "/x/post.sh"}"#, db)
                .unwrap();
        // A receiver that takes its time is no reason to hold the file.
        let slow = RecordingProvider {
            id,
            name: "slow".into(),
            sent: sent.clone(),
            behavior: Behavior::Hang,
        };
        *state.notification_providers.write().await =
            Arc::new(vec![Arc::new(slow), Arc::new(script)]);
        import().await;
        assert!(script::at_work_on(&folder, 5..=5).is_some());
        // The event is off for this script: nothing is queued, and the
        // claim ends once that is known.
        let raised = Instant::now();
        while script::at_work_on(&folder, 5..=5).is_some() {
            assert!(
                raised.elapsed() < PROVIDER_SEND_TIMEOUT / 2,
                "the claim waits for the slow receiver"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn dispatch_fans_out_to_every_opted_in_provider() {
        let db = in_memory_pool().await;
        let id_a = build_provider(&db, 1, "a", true).await;
        let id_b = build_provider(&db, 2, "b", true).await;
        let sent_a = Arc::new(AtomicUsize::new(0));
        let sent_b = Arc::new(AtomicUsize::new(0));
        let cache = cache_with(vec![
            Arc::new(RecordingProvider {
                id: id_a,
                name: "a".into(),
                sent: sent_a.clone(),
                behavior: Behavior::Ok,
            }),
            Arc::new(RecordingProvider {
                id: id_b,
                name: "b".into(),
                sent: sent_b.clone(),
                behavior: Behavior::Ok,
            }),
        ]);

        dispatch(&cache, db, grabbed());
        // Allow the spawned dispatch task to run.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(sent_a.load(Ordering::SeqCst), 1);
        assert_eq!(sent_b.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dispatch_isolates_per_provider_failures() {
        // A's Err must not stop B's send.
        let db = in_memory_pool().await;
        let id_a = build_provider(&db, 1, "a", true).await;
        let id_b = build_provider(&db, 2, "b", true).await;
        let sent_a = Arc::new(AtomicUsize::new(0));
        let sent_b = Arc::new(AtomicUsize::new(0));
        let cache = cache_with(vec![
            Arc::new(RecordingProvider {
                id: id_a,
                name: "a".into(),
                sent: sent_a.clone(),
                behavior: Behavior::Err("nope".into()),
            }),
            Arc::new(RecordingProvider {
                id: id_b,
                name: "b".into(),
                sent: sent_b.clone(),
                behavior: Behavior::Ok,
            }),
        ]);

        dispatch(&cache, db, grabbed());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(sent_a.load(Ordering::SeqCst), 1);
        assert_eq!(sent_b.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn matrix_default_deny_skips_provider_without_rows() {
        // No matrix rows: the provider is skipped, not defaulted on.
        let db = in_memory_pool().await;
        let id = build_provider(&db, 1, "a", false).await;
        let sent = Arc::new(AtomicUsize::new(0));
        let cache = cache_with(vec![Arc::new(RecordingProvider {
            id,
            name: "a".into(),
            sent: sent.clone(),
            behavior: Behavior::Ok,
        })]);
        dispatch(&cache, db, grabbed());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn matrix_skips_opted_out_event_kinds() {
        let db = in_memory_pool().await;
        let id = build_provider(&db, 1, "a", true).await;
        // Default-on includes Grabbed; flip it off to assert opt-out.
        sqlx::query(
            "UPDATE notification_settings SET enabled = 0
             WHERE provider_id = ? AND event_kind = 'Grabbed'",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        let sent = Arc::new(AtomicUsize::new(0));
        let cache = cache_with(vec![Arc::new(RecordingProvider {
            id,
            name: "a".into(),
            sent: sent.clone(),
            behavior: Behavior::Ok,
        })]);
        dispatch(&cache, db, grabbed());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dispatch_does_not_block_on_a_hung_provider() {
        // The healthy provider is sent to well before the hung one's
        // timeout: sends run concurrently, not in series.
        let db = in_memory_pool().await;
        let id_hang = build_provider(&db, 1, "hung", true).await;
        let id_ok = build_provider(&db, 2, "ok", true).await;
        let sent_ok = Arc::new(AtomicUsize::new(0));
        let cache = cache_with(vec![
            Arc::new(RecordingProvider {
                id: id_hang,
                name: "hung".into(),
                sent: Arc::new(AtomicUsize::new(0)),
                behavior: Behavior::Hang,
            }),
            Arc::new(RecordingProvider {
                id: id_ok,
                name: "ok".into(),
                sent: sent_ok.clone(),
                behavior: Behavior::Ok,
            }),
        ]);
        dispatch(&cache, db, grabbed());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            sent_ok.load(Ordering::SeqCst),
            1,
            "healthy provider must not be blocked by the hung one"
        );
    }

    #[tokio::test]
    async fn dispatch_with_empty_cache_is_a_no_op() {
        let db = in_memory_pool().await;
        let cache = empty_cache();
        // Must not panic or hang.
        dispatch(&cache, db, grabbed());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn send_to_bypasses_matrix() {
        // Send test fires for an event kind that is off (Health), or the
        // receiver would look broken.
        let db = in_memory_pool().await;
        let id = build_provider(&db, 1, "a", false).await;
        let sent = Arc::new(AtomicUsize::new(0));
        let cache = cache_with(vec![Arc::new(RecordingProvider {
            id,
            name: "a".into(),
            sent: sent.clone(),
            behavior: Behavior::Ok,
        })]);
        send_to(
            &cache,
            id,
            NotificationEvent::Health {
                kind: "test".into(),
                message: "hello".into(),
            },
        )
        .await
        .expect("send_to ok");
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        let _ = db;
    }

    #[tokio::test]
    async fn send_to_unknown_provider_returns_err() {
        let cache = empty_cache();
        let res = send_to(
            &cache,
            999,
            NotificationEvent::Health {
                kind: "test".into(),
                message: "x".into(),
            },
        )
        .await;
        assert!(res.is_err());
    }

    #[test]
    fn truncate_handles_unicode_grapheme_count() {
        // No panic on a multi-byte boundary, and never more than `max`
        // chars: Discord rejects an embed field over its cap.
        let long = "あいうえお".repeat(100);
        let out = truncate(&long, 5);
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().count(), 5);
    }

    #[test]
    fn truncate_passes_short_strings_through_unchanged() {
        assert_eq!(truncate("hi", 100), "hi");
        assert_eq!(truncate("", 100), "");
    }

    #[test]
    fn truncate_zero_max_is_passthrough() {
        assert_eq!(truncate("hi", 0), "hi");
    }

    // A private map, so these tests don't race others on the
    // process-wide ones.
    fn private_map() -> StdMutex<HashMap<i64, Instant>> {
        StdMutex::new(HashMap::new())
    }

    #[test]
    fn dedup_check_fires_first_call() {
        let map = private_map();
        assert!(dedup_check(&map, 1));
    }

    #[test]
    fn dedup_check_suppresses_second_call_within_window() {
        let map = private_map();
        assert!(dedup_check(&map, 1));
        assert!(
            !dedup_check(&map, 1),
            "second call within HEALTH_DEDUP_WINDOW must short-circuit"
        );
    }

    #[test]
    fn dedup_check_is_per_id() {
        let map = private_map();
        assert!(dedup_check(&map, 1));
        assert!(
            dedup_check(&map, 2),
            "different id must NOT inherit id 1's stamp — per-target dedup"
        );
        assert!(!dedup_check(&map, 1));
        assert!(!dedup_check(&map, 2));
    }

    #[test]
    fn dedup_check_re_fires_after_window_elapses() {
        let map = private_map();
        let stale = Instant::now() - HEALTH_DEDUP_WINDOW - Duration::from_secs(1);
        map.lock().unwrap().insert(1, stale);
        assert!(
            dedup_check(&map, 1),
            "stamp older than HEALTH_DEDUP_WINDOW must re-fire"
        );
    }

    #[tokio::test]
    async fn an_import_runs_a_saved_script_and_a_grab_does_not() {
        // The whole path: saved row, cache rebuild, matrix, queue, run,
        // log row. The row is as the Add form saves a script: Imported
        // on, everything else off.
        use std::os::unix::fs::PermissionsExt;
        let db = in_memory_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let path = dir.path().join("after-import.sh");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"$ryokan_eventtype|$ryokan_dest_path\" >> '{}'\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json)
             VALUES (1, 'encode', 'script', 1, ?)",
        )
        .bind(serde_json::json!({"path": path}).to_string())
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO notification_settings (provider_id, event_kind, enabled)
             VALUES (1, 'Imported', 1), (1, 'Grabbed', 0)",
        )
        .execute(&db)
        .await
        .unwrap();

        let cache = empty_cache();
        rebuild_notification_providers_cache(&cache, &db).await;
        assert_eq!(cache.read().await.len(), 1);

        dispatch(&cache, db.clone(), grabbed());
        dispatch(
            &cache,
            db.clone(),
            NotificationEvent::Imported {
                series_id: 1,
                series_title: "Test".into(),
                episode_number: 7,
                special: false,
                source_path: "/downloads/Test - 07.mkv".into(),
                dest_path: "/media/Test/Test - S01E07.mkv".into(),
                quality_tag: String::new(),
                change: Default::default(),
            },
        );

        let mut rows: Vec<(String, String, String)> = Vec::new();
        for _ in 0..500 {
            rows = sqlx::query_as("SELECT level, message, detail FROM logs ORDER BY id")
                .fetch_all(&db)
                .await
                .unwrap();
            if rows.iter().any(|r| r.1 == "Script finished") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "Imported|/media/Test/Test - S01E07.mkv\n",
            "one run, for the import"
        );
        let messages: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
        assert_eq!(messages, vec!["queued", "Script finished"], "{rows:?}");
        assert!(
            rows[1]
                .2
                .starts_with("provider=encode event=Imported exit=0"),
            "{}",
            rows[1].2
        );
    }

    fn provider_row(id: i64, kind: &str, config_json: &str) -> store::ProviderRow {
        store::ProviderRow {
            id,
            name: format!("{kind}-{id}"),
            kind: kind.to_string(),
            enabled: true,
            config_json: config_json.to_string(),
        }
    }

    #[tokio::test]
    async fn a_script_row_is_built_while_scripts_are_allowed() {
        let db = in_memory_pool().await;
        let rows = vec![
            provider_row(1, "webhook", r#"{"url":"https://hooks.lan/x"}"#),
            provider_row(2, "script", r#"{"path":"/config/scripts/post.sh"}"#),
        ];
        let built = build_providers(rows, &db, true);
        let kinds: Vec<&str> = built.iter().map(|p| p.kind()).collect();
        assert_eq!(kinds, vec!["webhook", "script"]);
    }

    #[tokio::test]
    async fn the_switch_keeps_script_rows_out_of_the_cache_and_nothing_else() {
        // RYOKAN_CUSTOM_SCRIPTS=0: the row stays in the table, but no
        // provider object exists to queue a run.
        let db = in_memory_pool().await;
        let rows = vec![
            provider_row(1, "webhook", r#"{"url":"https://hooks.lan/x"}"#),
            provider_row(2, "script", r#"{"path":"/config/scripts/post.sh"}"#),
            provider_row(3, "carrier-pigeon", "{}"),
        ];
        let built = build_providers(rows, &db, false);
        let kinds: Vec<&str> = built.iter().map(|p| p.kind()).collect();
        assert_eq!(kinds, vec!["webhook"]);
    }
}
