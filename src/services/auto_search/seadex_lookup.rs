//! SeaDex (releases.moe) lookups: in-memory cache, single-flight guard
//! and SQLite persistence. Keyed by positive AniList id, so MAL-fallback
//! rows (negative ids) never enter.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::Notify;

use crate::models::config::Config;
use crate::models::log::LogCategory;
use crate::services::custom_formats::{self, CompiledCustomFormat};
use crate::services::nyaa::{self, SearchResult};
use crate::services::{logger, seadex};

/// What a search needs from one SeaDex lookup: the "best" info hashes
/// (filter bypass and score overlay) and a candidate built from each
/// curated torrent's Nyaa view page. The candidates surface picks whose
/// Nyaa titles share no alias with the target (smol's `Monogatari
/// (Season 9)` megapack for Kizumonogatari Part 2), which the text
/// queries can't find. Empty when disabled or the lookup failed.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct SeaDexPayload {
    pub(super) hashes: HashSet<String>,
    /// Merged into the candidate pool before the text queries run.
    pub(super) candidates: Vec<SearchResult>,
}

/// SeaDex picks change over days, and each lookup also fetches every
/// pick's Nyaa view page, so a day amortizes a sweep's requests without
/// missing revisions. Config (groups, resolution) only affects scoring,
/// so the AniList id alone is the key.
const SEADEX_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
// Long enough to absorb an outage without every search hammering
// releases.moe, short enough not to mask a recovery past the next RSS sync.
const SEADEX_ERROR_TTL: Duration = Duration::from_secs(5 * 60);
const SEADEX_CACHE_MAX_ENTRIES: usize = 500;

/// Stores `expires_at`, so success and error TTLs share one map.
static SEADEX_CACHE: LazyLock<StdMutex<HashMap<i64, (Instant, SeaDexPayload)>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

/// One `Notify` per AniList id being fetched. Concurrent callers wait on
/// it and re-read the cache instead of each hitting releases.moe.
static SEADEX_INFLIGHT: LazyLock<StdMutex<HashMap<i64, Arc<Notify>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn seadex_cache_get(anilist_id: i64) -> Option<SeaDexPayload> {
    let cache = SEADEX_CACHE.lock().ok()?;
    let (expires_at, payload) = cache.get(&anilist_id)?;
    if Instant::now() < *expires_at {
        Some(payload.clone())
    } else {
        None
    }
}

fn seadex_cache_put_with_ttl(anilist_id: i64, payload: SeaDexPayload, ttl: Duration) {
    if let Ok(mut cache) = SEADEX_CACHE.lock() {
        let expires_at = Instant::now() + ttl;
        cache.insert(anilist_id, (expires_at, payload));
        if cache.len() > SEADEX_CACHE_MAX_ENTRIES {
            // Drop expired first, then the entry that expires soonest.
            let now = Instant::now();
            let expired: Vec<i64> = cache
                .iter()
                .filter(|(_, (expires_at, _))| *expires_at <= now)
                .map(|(k, _)| *k)
                .collect();
            for k in &expired {
                cache.remove(k);
            }
            // Never the entry just inserted: an error entry (short TTL)
            // would always expire soonest and evict itself.
            if cache.len() > SEADEX_CACHE_MAX_ENTRIES
                && let Some((&oldest, _)) = cache
                    .iter()
                    .filter(|(k, _)| **k != anilist_id)
                    .min_by_key(|(_, (expires_at, _))| *expires_at)
            {
                cache.remove(&oldest);
            }
        }
    }
}

fn seadex_cache_put(anilist_id: i64, payload: SeaDexPayload) {
    seadex_cache_put_with_ttl(anilist_id, payload, SEADEX_CACHE_TTL);
}

fn seadex_cache_put_error(anilist_id: i64) {
    seadex_cache_put_with_ttl(anilist_id, SeaDexPayload::default(), SEADEX_ERROR_TTL);
}

/// Persist a complete lookup (hit or "no entry") so it survives a
/// restart. Errors are never persisted: a restart should ask again.
async fn seadex_persist_to_db(db: &SqlitePool, anilist_id: i64, payload: &SeaDexPayload) {
    let json = match serde_json::to_string(payload) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("seadex: failed to serialize payload for persistence: {e}");
            return;
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let res = sqlx::query(
        "INSERT INTO seadex_lookup_cache (anilist_id, payload_json, cached_at) \
         VALUES (?, ?, ?) \
         ON CONFLICT(anilist_id) DO UPDATE SET payload_json = excluded.payload_json, cached_at = excluded.cached_at",
    )
    .bind(anilist_id)
    .bind(&json)
    .bind(now)
    .execute(db)
    .await;
    if let Err(e) = res {
        tracing::warn!("seadex: failed to persist cache row for anilist_id={anilist_id}: {e}");
    }
}

/// Warm the in-memory cache from SQLite at startup, deleting expired rows.
pub async fn seadex_warm_cache_from_db(db: &SqlitePool) {
    let ttl_secs = SEADEX_CACHE_TTL.as_secs() as i64;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    if let Err(e) = sqlx::query("DELETE FROM seadex_lookup_cache WHERE cached_at + ? < ?")
        .bind(ttl_secs)
        .bind(now)
        .execute(db)
        .await
    {
        tracing::warn!("seadex: failed to evict expired persisted rows: {e}");
    }

    let rows = match sqlx::query_as::<_, (i64, String, i64)>(
        "SELECT anilist_id, payload_json, cached_at FROM seadex_lookup_cache",
    )
    .fetch_all(db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("seadex: failed to read persisted cache for warming: {e}");
            return;
        }
    };

    let mut warmed = 0usize;
    for (anilist_id, json, cached_at) in rows {
        let remaining_secs = (cached_at + ttl_secs).saturating_sub(now);
        if remaining_secs <= 0 {
            continue;
        }
        let payload: SeaDexPayload = match serde_json::from_str(&json) {
            Ok(p) => p,
            Err(e) => {
                // Schema drift: skip the row, the next lookup refetches it.
                tracing::warn!(
                    "seadex: skipping unparseable persisted row anilist_id={anilist_id}: {e}"
                );
                continue;
            }
        };
        // A candidate whose batch flag disagrees with `release_title` was
        // scored by an older detector: skip the row so it is refetched.
        if payload
            .candidates
            .iter()
            .any(|c| c.is_batch != crate::services::release_title::parse(&c.title).is_batch())
        {
            continue;
        }
        seadex_cache_put_with_ttl(
            anilist_id,
            payload,
            Duration::from_secs(remaining_secs as u64),
        );
        warmed += 1;
    }
    tracing::info!("seadex: warmed {warmed} persisted cache entries from SQLite");
}

/// Ask releases.moe about many ids in batched requests and cache only the
/// "no entry" answers, so a sweep skips SeaDex for most of a library.
/// Hits are not cached here: a hit's payload needs its Nyaa view-page
/// candidates, which the per-series lookup fetches. Cached and in-flight
/// ids are skipped. Failures are logged and swallowed.
pub async fn prewarm_seadex_negative(db: &SqlitePool, anilist_ids: &[i64]) {
    let to_query: Vec<i64> = anilist_ids
        .iter()
        .copied()
        .filter(|id| {
            *id > 0
                && seadex_cache_get(*id).is_none()
                // Its leader will fill the cache.
                && !seadex_inflight_contains(*id)
        })
        .collect::<HashSet<i64>>()
        .into_iter()
        .collect();
    if to_query.is_empty() {
        return;
    }
    tracing::debug!(
        "seadex: prewarming negative cache for {} anilist_id(s)",
        to_query.len()
    );
    let results = match seadex::lookup_batch(&to_query).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("seadex: batch prewarm failed: {e}");
            return;
        }
    };
    let mut cached = 0usize;
    for (anilist_id, entry) in results {
        if entry.is_none() {
            let payload = SeaDexPayload::default();
            seadex_cache_put(anilist_id, payload.clone());
            seadex_persist_to_db(db, anilist_id, &payload).await;
            cached += 1;
        }
    }
    tracing::info!(
        "seadex: prewarm cached {cached} negative entries from {} batched lookup(s)",
        to_query.len().div_ceil(seadex::SEADEX_BATCH_SIZE)
    );
}

/// False on a poisoned lock, so the prewarm errs on doing the work.
fn seadex_inflight_contains(anilist_id: i64) -> bool {
    SEADEX_INFLIGHT
        .lock()
        .map(|m| m.contains_key(&anilist_id))
        .unwrap_or(false)
}

/// Removes the in-flight entry and wakes waiters even if the leader
/// panics or returns early, so a stuck entry can't block the id forever.
struct SeaDexInFlightGuard {
    anilist_id: i64,
    notify: Arc<Notify>,
}
impl Drop for SeaDexInFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = SEADEX_INFLIGHT.lock() {
            map.remove(&self.anilist_id);
        }
        self.notify.notify_waiters();
    }
}

pub(super) async fn fetch_seadex_payload(
    db: &SqlitePool,
    seadex_enabled: bool,
    anilist_id: i64,
    series_title: &str,
    preferred_groups: &[String],
    preferred_resolution: &str,
    prefer_subs: bool,
) -> SeaDexPayload {
    if !seadex_enabled {
        tracing::debug!(
            "seadex: skipping lookup — gate off (seadex_enabled=false and no SeaDex CF installed)"
        );
        // No DB log row: it would be one per search with SeaDex off.
        return SeaDexPayload::default();
    }
    if anilist_id <= 0 {
        tracing::debug!(
            "seadex: skipping lookup — no AniList ID on target (anilist_id={anilist_id})"
        );
        logger::debug(
            db,
            LogCategory::AutoSearch,
            &format!("SeaDex lookup skipped for {series_title}"),
            &format!("no AniList ID (anilist_id={anilist_id})"),
        )
        .await;
        return SeaDexPayload::default();
    }
    if let Some(cached) = seadex_cache_get(anilist_id) {
        tracing::debug!(
            "seadex: cache hit for anilist_id={anilist_id} ({} hash(es), {} candidate(s))",
            cached.hashes.len(),
            cached.candidates.len()
        );
        return cached;
    }

    // Lead the fetch, or wait for the leader and re-read the cache. Loops
    // because a leader may finish without filling the cache. `Role` keeps
    // the `!Send` `MutexGuard` out of scope before any `.await`.
    enum Role {
        Lead(SeaDexInFlightGuard),
        Wait(Arc<Notify>),
    }
    let _guard: Option<SeaDexInFlightGuard> = loop {
        let role = match SEADEX_INFLIGHT.lock() {
            Err(_) => {
                // Poisoned: fetch without coalescing rather than wedge.
                break None;
            }
            Ok(mut inflight) => {
                if let Some(existing) = inflight.get(&anilist_id) {
                    Role::Wait(existing.clone())
                } else {
                    let notify = Arc::new(Notify::new());
                    inflight.insert(anilist_id, notify.clone());
                    Role::Lead(SeaDexInFlightGuard { anilist_id, notify })
                }
            }
        };
        match role {
            Role::Lead(g) => break Some(g),
            Role::Wait(notify) => {
                // Enable the waiter before re-checking the cache:
                // `notify_waiters` leaves no permit, so a notify fired
                // between the unlock and the first poll would be lost.
                let waiter = notify.notified();
                tokio::pin!(waiter);
                waiter.as_mut().enable();
                if let Some(cached) = seadex_cache_get(anilist_id) {
                    tracing::debug!("seadex: coalesced wait hit for anilist_id={anilist_id}");
                    return cached;
                }
                waiter.await;
                if let Some(cached) = seadex_cache_get(anilist_id) {
                    tracing::debug!("seadex: coalesced wait hit for anilist_id={anilist_id}");
                    return cached;
                }
                continue;
            }
        }
    };

    tracing::debug!("seadex: fetching releases.moe entry for anilist_id={anilist_id}");
    match seadex::lookup(anilist_id).await {
        Ok(Some(entry)) => {
            let hashes = seadex::best_hashes(&entry);
            tracing::debug!(
                "seadex: releases.moe returned {} usable hash(es) for anilist_id={}",
                hashes.len(),
                anilist_id
            );
            logger::debug(
                db,
                LogCategory::AutoSearch,
                &format!(
                    "SeaDex lookup: {} usable hash(es) for {series_title}",
                    hashes.len()
                ),
                &format!("anilist_id={anilist_id}"),
            )
            .await;

            let opts_for_score = nyaa::SearchOptions {
                query: series_title.to_string(),
                category: "1_0".to_string(),
                filter: "0".to_string(),
                user: String::new(),
                preferred_groups: preferred_groups.to_vec(),
                preferred_resolution: preferred_resolution.to_string(),
                prefer_subs,
                // The pick is curated: a `v2` earns the bonus whatever
                // the proper policy says.
                prefer_revisions: true,
            };
            let view_urls = entry
                .torrents
                .iter()
                .filter(|torrent| seadex::is_usable(torrent, &entry.notes))
                .map(|torrent| seadex::to_nyaa_view_url(torrent).to_string())
                .collect();
            payload_with_candidates(
                db,
                anilist_id,
                series_title,
                hashes,
                view_urls,
                opts_for_score,
            )
            .await
        }
        Ok(None) => {
            tracing::debug!("seadex: releases.moe has no entry for anilist_id={anilist_id}");
            logger::debug(
                db,
                LogCategory::AutoSearch,
                &format!("SeaDex has no entry for {series_title}"),
                &format!("anilist_id={anilist_id}"),
            )
            .await;
            let payload = SeaDexPayload::default();
            seadex_cache_put(anilist_id, payload.clone());
            seadex_persist_to_db(db, anilist_id, &payload).await;
            payload
        }
        Err(e) => {
            tracing::warn!("seadex: releases.moe lookup failed for anilist_id={anilist_id}: {e}");
            logger::warn(
                db,
                LogCategory::AutoSearch,
                &format!("SeaDex lookup failed for {series_title}"),
                &format!("anilist_id={anilist_id}, error={e}"),
            )
            .await;
            seadex_cache_put_error(anilist_id);
            SeaDexPayload::default()
        }
    }
}

/// The payload for an entry: `hashes` plus a candidate fetched from
/// each curated torrent's Nyaa listing page in `view_urls`, cached and
/// persisted. A failed fetch leaves its candidate out, so that payload
/// is cached for [`SEADEX_ERROR_TTL`] only and not persisted, so the
/// missing pick isn't hidden from every seed for a day.
async fn payload_with_candidates(
    db: &SqlitePool,
    anilist_id: i64,
    series_title: &str,
    hashes: HashSet<String>,
    view_urls: Vec<String>,
    opts_for_score: nyaa::SearchOptions,
) -> SeaDexPayload {
    // In parallel. An entry has a handful of usable torrents, so no
    // semaphore is needed.
    let mut join_set: tokio::task::JoinSet<(String, Result<SearchResult, String>)> =
        tokio::task::JoinSet::new();
    for view_url in view_urls {
        let opts = opts_for_score.clone();
        join_set.spawn(async move {
            let result = nyaa::fetch_view_result(&view_url, &opts).await;
            (view_url, result)
        });
    }
    let mut candidates = Vec::new();
    let mut complete = true;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((view_url, Ok(result))) => {
                tracing::debug!(
                    "seadex: injected curated candidate from view url={} title={:?} hash={}",
                    view_url,
                    result.title,
                    result.info_hash
                );
                candidates.push(result);
            }
            Ok((view_url, Err(e))) => {
                complete = false;
                tracing::warn!("seadex: failed to fetch view page for {}: {}", view_url, e);
                logger::warn(
                    db,
                    LogCategory::AutoSearch,
                    &format!("SeaDex view-page fetch failed for {series_title}"),
                    &format!("url={view_url}, error={e}"),
                )
                .await;
            }
            Err(join_err) => {
                complete = false;
                tracing::warn!("seadex: view-page task failed to join: {join_err}");
            }
        }
    }
    let payload = SeaDexPayload { hashes, candidates };
    if complete {
        seadex_cache_put(anilist_id, payload.clone());
        seadex_persist_to_db(db, anilist_id, &payload).await;
    } else {
        seadex_cache_put_with_ttl(anilist_id, payload.clone(), SEADEX_ERROR_TTL);
    }
    payload
}

/// Whether a search needs a SeaDex lookup (the toggle or a `SeaDexBest`
/// Custom Format) and whether the toggle's own boost applies. A SeaDex
/// Custom Format suppresses the boost so the two never double-count.
pub(crate) fn seadex_gates(
    config: &Config,
    cfs: &[CompiledCustomFormat],
) -> (bool /* needs_lookup */, bool /* boost_enabled */) {
    let has_cf = custom_formats::has_seadex_cf(cfs);
    // SeaDex picks are Nyaa torrents; with the built-in search off
    // they must not seed the pool through the side door.
    let needs_lookup = config.nyaa_enabled && (config.seadex_enabled || has_cf);
    let boost_enabled = config.seadex_enabled && !has_cf;
    (needs_lookup, boost_enabled)
}

/// Hash sets RSS fetched itself, with [`SEADEX_CACHE`]'s TTLs. Kept apart
/// (and out of the persisted table, which warms [`SEADEX_CACHE`]) because
/// a hashes-only entry there would hide a search's seed candidates.
static SEADEX_HASH_CACHE: LazyLock<StdMutex<HashMap<i64, HashCacheEntry>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

type HashCacheEntry = (Instant, HashSet<String>);

fn seadex_hash_cache_get(anilist_id: i64) -> Option<HashSet<String>> {
    let cache = SEADEX_HASH_CACHE.lock().ok()?;
    let (expires_at, hashes) = cache.get(&anilist_id)?;
    (Instant::now() < *expires_at).then(|| hashes.clone())
}

fn seadex_hash_cache_put(anilist_id: i64, hashes: HashSet<String>, ttl: Duration) {
    if let Ok(mut cache) = SEADEX_HASH_CACHE.lock() {
        let now = Instant::now();
        cache.insert(anilist_id, (now + ttl, hashes));
        if cache.len() > SEADEX_CACHE_MAX_ENTRIES {
            cache.retain(|_, (expires_at, _)| *expires_at > now);
        }
    }
}

/// SeaDex "best" hashes for the series RSS is about to score, by AniList
/// id. An id with no entry, no AniList id or a failed lookup is absent.
/// RSS needs only hashes: a search's cached payload is used when there is
/// one, and the rest go into one [`seadex::lookup_batch`] with no Nyaa
/// view-page fetches. A "no entry" answer is complete, so it goes into
/// the shared cache and the table.
pub(crate) async fn seadex_hashes_for_rss(
    db: &SqlitePool,
    needs_lookup: bool,
    anilist_ids: &[i64],
) -> HashMap<i64, HashSet<String>> {
    let mut out: HashMap<i64, HashSet<String>> = HashMap::new();
    if !needs_lookup {
        return out;
    }
    let mut missing: Vec<i64> = Vec::new();
    for &id in anilist_ids {
        if id <= 0 || out.contains_key(&id) || missing.contains(&id) {
            continue;
        }
        if let Some(payload) = seadex_cache_get(id) {
            out.insert(id, payload.hashes);
        } else if let Some(hashes) = seadex_hash_cache_get(id) {
            out.insert(id, hashes);
        } else {
            missing.push(id);
        }
    }
    if missing.is_empty() {
        return out;
    }
    tracing::debug!(
        "seadex: RSS looking up {} anilist_id(s) in one batch",
        missing.len()
    );
    match seadex::lookup_batch(&missing).await {
        Ok(results) => {
            for (id, entry) in results {
                match entry {
                    Some(entry) => {
                        let hashes = seadex::best_hashes(&entry);
                        seadex_hash_cache_put(id, hashes.clone(), SEADEX_CACHE_TTL);
                        out.insert(id, hashes);
                    }
                    None => {
                        let payload = SeaDexPayload::default();
                        seadex_cache_put(id, payload.clone());
                        seadex_persist_to_db(db, id, &payload).await;
                    }
                }
            }
        }
        Err(e) => {
            for id in &missing {
                seadex_hash_cache_put(*id, HashSet::new(), SEADEX_ERROR_TTL);
            }
            logger::warn(
                db,
                LogCategory::Rss,
                "SeaDex lookup failed; RSS scored this sync without it",
                &format!("{} series, error={e}", missing.len()),
            )
            .await;
        }
    }
    out
}

/// True if `info_hash` (non-empty) is in the SeaDex best-hashes set.
/// Both must already be lowercase (`seadex::best_hashes` and the Nyaa
/// parser lowercase them); a `debug_assert!` catches a caller that
/// doesn't, which saves an allocation per candidate per Custom Format.
pub(super) fn is_seadex_match(info_hash: &str, seadex_hashes: &HashSet<String>) -> bool {
    if info_hash.is_empty() || seadex_hashes.is_empty() {
        return false;
    }
    debug_assert!(
        !info_hash.chars().any(|c| c.is_ascii_uppercase()),
        "is_seadex_match: info_hash must be lowercase, got {info_hash:?}"
    );
    seadex_hashes.contains(info_hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ids in the 990_000_000 range keep clear of other tests' entries in
    // the process-wide caches.

    #[tokio::test]
    async fn seadex_persist_round_trips_through_warm() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();

        let anilist_id = 990_000_001;
        let mut hashes = HashSet::new();
        hashes.insert("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
        let payload = SeaDexPayload {
            hashes,
            candidates: vec![],
        };

        seadex_persist_to_db(&db, anilist_id, &payload).await;
        seadex_warm_cache_from_db(&db).await;

        let cached = seadex_cache_get(anilist_id).expect("warmed entry should be present");
        assert_eq!(cached.hashes.len(), 1);
        assert!(
            cached
                .hashes
                .contains("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef")
        );
    }

    #[tokio::test]
    async fn seadex_warm_drops_expired_persisted_rows() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();

        let anilist_id = 990_000_002;
        let stale_cached_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - (SEADEX_CACHE_TTL.as_secs() as i64 + 60);
        sqlx::query(
        "INSERT INTO seadex_lookup_cache (anilist_id, payload_json, cached_at) VALUES (?, ?, ?)",
    )
    .bind(anilist_id)
    .bind(serde_json::to_string(&SeaDexPayload::default()).unwrap())
    .bind(stale_cached_at)
    .execute(&db)
    .await
    .unwrap();

        seadex_warm_cache_from_db(&db).await;

        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM seadex_lookup_cache WHERE anilist_id = ?")
                .bind(anilist_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count.0, 0);
        assert!(seadex_cache_get(anilist_id).is_none());
    }

    // Every id below is cached before the call: a miss would be a live
    // request to releases.moe.

    fn one_hash(hash: &str) -> HashSet<String> {
        HashSet::from([hash.to_string()])
    }

    #[tokio::test]
    async fn rss_hashes_come_from_either_cache_without_a_request() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let from_search = 990_000_101;
        let from_rss = 990_000_102;
        seadex_cache_put(
            from_search,
            SeaDexPayload {
                hashes: one_hash("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                candidates: vec![],
            },
        );
        seadex_hash_cache_put(
            from_rss,
            one_hash("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            SEADEX_CACHE_TTL,
        );

        // A repeated id and the MAL-fallback sentinel cost nothing.
        let got =
            seadex_hashes_for_rss(&db, true, &[from_search, from_rss, from_search, -42]).await;
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(
            got[&from_search],
            one_hash("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            got[&from_rss],
            one_hash("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        // A hashes-only result never lands in the search cache, where it
        // would stand in for a payload with seed candidates.
        assert!(seadex_cache_get(from_rss).is_none());
    }

    #[tokio::test]
    async fn rss_hashes_are_empty_when_the_gate_is_off() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let id = 990_000_103;
        seadex_hash_cache_put(
            id,
            one_hash("cccccccccccccccccccccccccccccccccccccccc"),
            SEADEX_CACHE_TTL,
        );
        assert!(seadex_hashes_for_rss(&db, false, &[id]).await.is_empty());
    }

    #[test]
    fn an_expired_rss_hash_entry_reads_as_missing() {
        let id = 990_000_104;
        seadex_hash_cache_put(
            id,
            one_hash("dddddddddddddddddddddddddddddddddddddddd"),
            Duration::ZERO,
        );
        assert!(seadex_hash_cache_get(id).is_none());
    }

    #[tokio::test]
    async fn seadex_error_cache_is_in_memory_only() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();

        let anilist_id = 990_000_003;
        seadex_cache_put_error(anilist_id);

        let count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM seadex_lookup_cache WHERE anilist_id = ?")
                .bind(anilist_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count.0, 0);
        assert!(seadex_cache_get(anilist_id).is_some());
    }

    async fn persisted_rows(db: &SqlitePool, anilist_id: i64) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM seadex_lookup_cache WHERE anilist_id = ?")
            .bind(anilist_id)
            .fetch_one(db)
            .await
            .unwrap()
    }

    fn expires_at(anilist_id: i64) -> Instant {
        SEADEX_CACHE.lock().unwrap()[&anilist_id].0
    }

    #[tokio::test]
    async fn a_payload_missing_a_curated_candidate_is_not_kept_for_a_day() {
        // A failed view page (here a non-Nyaa link, which fails with no
        // request) leaves its pick out: short TTL, not persisted.
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let anilist_id = 990_000_005;
        let before = Instant::now();

        let payload = payload_with_candidates(
            &db,
            anilist_id,
            "Probe",
            one_hash("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"),
            vec!["http://127.0.0.1:9/view/1".to_string()],
            nyaa::SearchOptions::default(),
        )
        .await;
        assert!(payload.candidates.is_empty());
        assert_eq!(payload.hashes.len(), 1);
        assert_eq!(persisted_rows(&db, anilist_id).await, 0);
        assert!(expires_at(anilist_id) <= Instant::now() + SEADEX_ERROR_TTL);
        assert!(expires_at(anilist_id) >= before + SEADEX_ERROR_TTL);

        // Every view page fetched (here: none to fetch): a day, persisted.
        let complete_id = 990_000_006;
        payload_with_candidates(
            &db,
            complete_id,
            "Probe",
            one_hash("ffffffffffffffffffffffffffffffffffffffff"),
            vec![],
            nyaa::SearchOptions::default(),
        )
        .await;
        assert_eq!(persisted_rows(&db, complete_id).await, 1);
        assert!(expires_at(complete_id) >= before + SEADEX_CACHE_TTL);
    }

    #[tokio::test]
    async fn seadex_inflight_contains_tracks_registry() {
        let anilist_id = 990_000_004;
        assert!(!seadex_inflight_contains(anilist_id));
        {
            let mut map = SEADEX_INFLIGHT.lock().unwrap();
            map.insert(anilist_id, Arc::new(Notify::new()));
        }
        assert!(seadex_inflight_contains(anilist_id));
        SEADEX_INFLIGHT.lock().unwrap().remove(&anilist_id);
        assert!(!seadex_inflight_contains(anilist_id));
    }
}

#[cfg(test)]
mod nyaa_gate_tests {
    use super::*;

    #[test]
    fn seadex_seed_is_off_when_the_built_in_nyaa_search_is_off() {
        let mut config = Config {
            seadex_enabled: true,
            ..Default::default()
        };
        assert_eq!(seadex_gates(&config, &[]), (true, true));
        config.nyaa_enabled = false;
        assert_eq!(
            seadex_gates(&config, &[]),
            (false, true),
            "no lookup: SeaDex picks are Nyaa torrents"
        );
    }
}
