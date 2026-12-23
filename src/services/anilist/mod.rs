use crate::process_wide::ProcessWide;
use crate::services::html::sanitize_rich_description;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::services::{anibridge, jikan};

pub mod airing_schedules;
mod patience;
mod rate_limit;
use crate::services::http_body::CappedBody;
use patience::Tries;
pub use patience::patiently;
#[cfg(any(test, feature = "test-support"))]
pub use rate_limit::reset_state_for_tests;
use rate_limit::{
    ANILIST_COOLDOWN_DEFAULT, AniListFailureKind, classify_anilist_failure, cooldown_from_headers,
    excerpt, extract_graphql_error, record_rate_limit_headers, set_anilist_cooldown,
    set_cooldown_until_now_plus, throttle_before_anilist_request,
};
pub use rate_limit::{
    anilist_cooldown_active, anilist_cooldown_left, is_rate_limit_error,
    note_external_anilist_response, recent_al_request_count_60s,
};

const ANILIST_API_DEFAULT: &str = crate::services::provider_address("https://graphql.anilist.co");

#[cfg(test)]
thread_local! {
    static API_FOR_TEST: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// AniList at `base` for this unit test until the result is dropped. A test
/// runs on a thread of its own, the tasks it spawns included, so the tests
/// beside it don't see this as they would the environment.
#[cfg(test)]
pub(crate) fn api_for_test(base: String) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            API_FOR_TEST.set(None);
        }
    }
    API_FOR_TEST.set(Some(base));
    Reset
}

/// The GraphQL endpoint, overridable by `RYOKAN_ANILIST_API_BASE`. Re-read
/// on every call so tests can flip it per fixture.
fn anilist_api_base() -> String {
    #[cfg(test)]
    if let Some(base) = API_FOR_TEST.with_borrow(Clone::clone) {
        return base;
    }
    std::env::var("RYOKAN_ANILIST_API_BASE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ANILIST_API_DEFAULT.to_string())
}

/// Referer sent on every AniList request. AniList's "temporarily disabled
/// due to severe stability issues" 403 is a Referer gate: a request with no
/// Referer gets it, one with any Referer is answered normally. The project
/// URL identifies Ryokan honestly rather than posing as anilist.co. Should
/// AniList narrow the gate to its own origin, the MAL fallback takes over.
pub const ANILIST_REFERER: &str = "https://github.com/johnthreekay/Ryokan";

/// Every AniList GraphQL POST starts here, so `User-Agent` and `Referer`
/// can't be missed at a new call site. Without the Referer AniList answers
/// 403 and the caller silently falls back to MAL.
pub fn anilist_post(client: &reqwest::Client) -> reqwest::RequestBuilder {
    client
        .post(anilist_api_base())
        .header(reqwest::header::USER_AGENT, "Ryokan/0.1")
        .header(reqwest::header::REFERER, ANILIST_REFERER)
}

/// Search cache TTL: long enough to absorb bursts of repeat queries.
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(60);

const DETAIL_CACHE_TTL_SECS: u64 = 15 * 60;

const DETAIL_CACHE_MAX_ENTRIES: usize = 500;

struct CacheEntry {
    detail: AnimeDetail,
    fetched_at: Instant,
}

static DETAIL_CACHE: ProcessWide<RwLock<HashMap<i64, CacheEntry>>> =
    ProcessWide::new(|| RwLock::new(HashMap::new()));

/// Put fetched details into the detail cache, keyed by their own id, and
/// trim it.
fn remember_details(
    cache: &mut HashMap<i64, CacheEntry>,
    details: impl IntoIterator<Item = AnimeDetail>,
) {
    for detail in details {
        cache.insert(
            detail.id,
            CacheEntry {
                detail,
                fetched_at: Instant::now(),
            },
        );
    }
    trim_detail_cache(cache);
}

/// Expired entries go first, then the oldest, until the cache holds at
/// most `DETAIL_CACHE_MAX_ENTRIES`.
fn trim_detail_cache(cache: &mut HashMap<i64, CacheEntry>) {
    if cache.len() <= DETAIL_CACHE_MAX_ENTRIES {
        return;
    }
    cache.retain(|_, e| e.fetched_at.elapsed().as_secs() < DETAIL_CACHE_TTL_SECS);
    let excess = cache.len().saturating_sub(DETAIL_CACHE_MAX_ENTRIES);
    if excess > 0 {
        let mut by_age: Vec<(Instant, i64)> =
            cache.iter().map(|(id, e)| (e.fetched_at, *id)).collect();
        by_age.sort_unstable();
        for (_, id) in by_age.into_iter().take(excess) {
            cache.remove(&id);
        }
    }
}

/// Shared client. The 30s overall timeout matters: without it a half-open
/// connection pins a pool slot until TCP keepalive gives up (about two
/// hours on Linux).
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("building the AniList reqwest client should not fail")
});

type SearchCacheEntry = (Instant, Vec<AnimeEntry>);

/// Search result cache, keyed on mode ("al", or "mal" for
/// `force_mal_fallback`) and normalized query. The modes stay apart because
/// their entries carry a different `source`, which the UI shows.
static SEARCH_CACHE: ProcessWide<StdMutex<HashMap<String, SearchCacheEntry>>> =
    ProcessWide::new(|| StdMutex::new(HashMap::new()));

fn normalize_search_key(force_fallback: bool, query: &str) -> String {
    let folded: String = query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    format!("{}::{}", if force_fallback { "mal" } else { "al" }, folded)
}

fn search_cache_get(key: &str) -> Option<Vec<AnimeEntry>> {
    let now = Instant::now();
    let mut cache = SEARCH_CACHE.lock().ok()?;
    if let Some((fetched_at, results)) = cache.get(key)
        && now.duration_since(*fetched_at) <= SEARCH_CACHE_TTL
    {
        return Some(results.clone());
    }
    cache.remove(key);
    None
}

fn search_cache_put(key: String, results: Vec<AnimeEntry>) {
    // Never cache an empty result: failures produce one, and during an
    // AniList search-index outage every query answers an empty success.
    // Uncached, a retry works as soon as AniList recovers.
    if results.is_empty() {
        return;
    }
    if let Ok(mut cache) = SEARCH_CACHE.lock() {
        // Past 200 entries drop the expired ones, then everything if still
        // too big. Queries are long-tail anyway.
        if cache.len() > 200 {
            let now = Instant::now();
            cache.retain(|_, (t, _)| now.duration_since(*t) <= SEARCH_CACHE_TTL);
            if cache.len() > 200 {
                cache.clear();
            }
        }
        cache.insert(key, (Instant::now(), results));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct AnimeEntry {
    pub id: i64,
    pub id_mal: Option<i64>,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub cover_url: String,
    pub format: String,
    pub status: String,
    pub status_display: String,
    pub episodes: Option<i32>,
    pub season_year: Option<i32>,
    pub source: String,
    /// Average score, 0-100 (Jikan's 0-10 is multiplied by 10). `None` when
    /// there is no community score yet.
    #[serde(default)]
    pub average_score: Option<i32>,
}

/// One entry of a user's AniList watch list, as the watch-list sync reads
/// it.
#[derive(Debug, Clone)]
pub struct AniListMediaListEntry {
    pub media_id: i64,
    /// AniList's `MediaListStatus` (`CURRENT`, `PLANNING`, ...).
    pub status: String,
    /// Episodes watched.
    pub progress: i64,
    /// On the user's `scoreFormat` scale. `0.0` means unrated.
    pub score: f64,
    /// Unix seconds, for the sync's delta filter.
    pub updated_at: i64,
    pub notes: String,
    /// Custom lists the entry is on (the `true` keys of `customLists`).
    pub custom_lists: Vec<String>,
    /// The user ticked "Hide from status lists": only custom lists hold it.
    pub hidden: bool,
}

/// The watch list plus the user's current `scoreFormat`, read on every
/// sync so a format changed after linking takes effect without a re-link.
#[derive(Debug, Clone)]
pub struct MediaListCollectionFetch {
    pub entries: Vec<AniListMediaListEntry>,
    pub score_format: String,
}

static MEDIA_LIST_COLLECTION_QUERY: LazyLock<String> = LazyLock::new(|| {
    compact_gql(
        r#"
        query ($userId: Int!) {
            MediaListCollection(userId: $userId, type: ANIME) {
                lists {
                    name
                    isCustomList
                    entries {
                        mediaId
                        status
                        progress
                        score
                        updatedAt
                        notes
                        customLists
                    }
                }
                user {
                    mediaListOptions {
                        scoreFormat
                    }
                }
            }
        }
    "#,
    )
});

/// Fetch a user's whole `MediaListCollection` (one request, no paging).
/// An entry on several lists appears once, with its memberships.
/// Errors carry the usual `AniList rate-limited` / `AniList unavailable`
/// prefixes.
pub async fn fetch_media_list_collection(
    token: &str,
    user_id: i64,
) -> Result<MediaListCollectionFetch, String> {
    let body = serde_json::json!({
        "query": &*MEDIA_LIST_COLLECTION_QUERY,
        "variables": { "userId": user_id },
    });

    throttle_before_anilist_request().await;

    let resp = anilist_post(&HTTP_CLIENT)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("AniList MediaListCollection HTTP error: {e}"))?;

    let status = resp.status();
    record_rate_limit_headers(resp.headers());

    if !status.is_success() {
        let retry_after_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        // This endpoint has answered 429 while search worked. The headers
        // in the error tell a real rate limit from something else.
        let rate_limit_summary = format_rate_limit_headers_for_log(resp.headers());
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            set_anilist_cooldown(retry_after_secs, ANILIST_COOLDOWN_DEFAULT);
        }
        let body = resp.text_capped().await.unwrap_or_default();
        // A 400 with `invalid_token` / `invalid_grant` (from the OAuth
        // layer) is a dead token like a 401/403: worded as a rejection so
        // the sync asks for a re-link instead of treating it as transient.
        let body_lower = body.to_ascii_lowercase();
        let is_oauth_token_400 = status == reqwest::StatusCode::BAD_REQUEST
            && (body_lower.contains("invalid_token") || body_lower.contains("invalid_grant"));
        return Err(match status.as_u16() {
            429 => format!(
                "AniList rate-limited (status 429): {} [{}]",
                excerpt(&body),
                rate_limit_summary
            ),
            401 | 403 => format!(
                "AniList rejected the watch-list token (status {}); user may need to re-link [{}]",
                status, rate_limit_summary
            ),
            400 if is_oauth_token_400 => format!(
                "AniList rejected the watch-list token (status 400, {}); user may need to re-link [{}]",
                if body_lower.contains("invalid_token") {
                    "invalid_token"
                } else {
                    "invalid_grant"
                },
                rate_limit_summary
            ),
            code => format!(
                "AniList unavailable (status {code}): {} [{}]",
                excerpt(&body),
                rate_limit_summary
            ),
        });
    }

    let json: serde_json::Value = resp
        .json_capped()
        .await
        .map_err(|e| format!("AniList MediaListCollection parse failed: {e}"))?;

    if let Some(err_msg) = extract_graphql_error(&json) {
        // AniList answers a bad token with 200 and `errors[]`, not 401.
        // A throttle message is rate-limited; anything else unavailable.
        let lower = err_msg.to_ascii_lowercase();
        if lower.contains("too many requests") || lower.contains("rate limit") {
            set_cooldown_until_now_plus(ANILIST_COOLDOWN_DEFAULT);
            return Err(format!("AniList rate-limited: {err_msg}"));
        }
        return Err(format!("AniList unavailable: {err_msg}"));
    }

    let lists = extract_media_list_buckets(&json)?;
    let out = parse_media_list_collection_lists(&lists);

    // Empty when omitted: the sync then keeps the stored format.
    let score_format = json
        .pointer("/data/MediaListCollection/user/mediaListOptions/scoreFormat")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    Ok(MediaListCollectionFetch {
        entries: out,
        score_format,
    })
}

/// The `lists` array of a `MediaListCollection` response. An account with
/// no anime gets `MediaListCollection: null`, which is an empty list, not
/// an error. Only a missing `data` is one.
fn extract_media_list_buckets(json: &serde_json::Value) -> Result<Vec<serde_json::Value>, String> {
    if json.pointer("/data").is_none() {
        return Err("AniList MediaListCollection missing data".to_string());
    }
    Ok(json
        .pointer("/data/MediaListCollection/lists")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default())
}

/// Every entry once, with its own `status` and `customLists` whichever
/// bucket it is found in. The status buckets come first: an entry only a
/// custom-list bucket holds is one the user hides from them.
fn parse_media_list_collection_lists(lists: &[serde_json::Value]) -> Vec<AniListMediaListEntry> {
    let is_custom = |list: &serde_json::Value| {
        list.get("isCustomList")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };
    let (custom, by_status): (Vec<_>, Vec<_>) = lists.iter().partition(|l| is_custom(l));
    let buckets = by_status
        .into_iter()
        .map(|l| (l, false))
        .chain(custom.into_iter().map(|l| (l, true)));
    let mut out: Vec<AniListMediaListEntry> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    for (list, hidden) in buckets {
        let entries = match list.get("entries").and_then(|v| v.as_array()) {
            Some(e) => e,
            None => continue,
        };
        for entry in entries {
            let media_id = match entry.get("mediaId").and_then(|v| v.as_i64()) {
                Some(id) => id,
                None => continue,
            };
            if !seen.insert(media_id) {
                continue;
            }
            let status = entry
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let progress = entry.get("progress").and_then(|v| v.as_i64()).unwrap_or(0);
            let score = entry.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let updated_at = entry.get("updatedAt").and_then(|v| v.as_i64()).unwrap_or(0);
            let notes = entry
                .get("notes")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let custom_lists = entry
                .get("customLists")
                .and_then(|v| v.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(name, on)| {
                            if on.as_bool().unwrap_or(false) {
                                Some(name.clone())
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            out.push(AniListMediaListEntry {
                media_id,
                status,
                progress,
                score,
                updated_at,
                notes,
                custom_lists,
                hidden,
            });
        }
    }
    out
}

/// Search AniList by title, falling back to Jikan when AniList fails.
pub async fn search_anime(query: &str) -> Result<Vec<AnimeEntry>, String> {
    search_anime_with_options(query, false).await
}

static SEARCH_QUERY: LazyLock<String> = LazyLock::new(|| {
    compact_gql(
        r#"
            query ($search: String) {
                Page(page: 1, perPage: 10) {
                    media(search: $search, type: ANIME, sort: SEARCH_MATCH) {
                        id
                        idMal
                        title {
                            romaji
                            english
                            native
                        }
                        coverImage {
                            large
                        }
                        format
                        status
                        episodes
                        isAdult
                        seasonYear
                        averageScore
                    }
                }
            }
        "#,
    )
});

pub async fn search_anime_with_options(
    query: &str,
    force_mal_fallback: bool,
) -> Result<Vec<AnimeEntry>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }

    let cache_key = normalize_search_key(force_mal_fallback, query);
    if let Some(cached) = search_cache_get(&cache_key) {
        tracing::debug!(
            "anilist search cache hit for {:?} ({} results)",
            query,
            cached.len()
        );
        return Ok(cached);
    }

    if force_mal_fallback {
        let results = fallback_jikan(query, None).await?;
        search_cache_put(cache_key, results.clone());
        return Ok(results);
    }

    let mut tries = Tries::new();
    let mut failure = None;
    // During an AniList cooldown go straight to Jikan, so a search doesn't
    // earn another 429 and spend Jikan's budget as well.
    while tries.ready().await {
        match ask_for_search(query, &cache_key).await {
            Ok(entries) => return Ok(entries),
            Err(f) => failure = Some(f),
        }
        if !tries.again().await {
            break;
        }
    }
    let reason = match failure {
        Some(SearchFailure::Unreadable(message)) => return Err(message),
        Some(SearchFailure::Down(reason)) => {
            set_anilist_cooldown(None, ANILIST_COOLDOWN_DEFAULT);
            reason
        }
        Some(SearchFailure::NoAnswer(reason)) => reason,
        None => "AniList rate-limited (skipped during cooldown)".to_string(),
    };
    tracing::debug!("anilist search asks Jikan/MAL for {query:?}: {reason}");
    let results = fallback_jikan(query, Some(reason)).await?;
    search_cache_put(cache_key, results.clone());
    Ok(results)
}

/// Why an AniList search request found nothing out.
enum SearchFailure {
    /// Unreachable, or throttled with a cooldown started.
    NoAnswer(String),
    /// A 5xx that names no time to come back. The caller starts the cooldown
    /// once it gives up: before that it would only stop its own next try.
    Down(String),
    /// An answer that is an error or not AniList's JSON. The caller shows it,
    /// and MAL isn't asked.
    Unreadable(String),
}

/// One AniList search request. What it finds goes into the cache.
async fn ask_for_search(query: &str, cache_key: &str) -> Result<Vec<AnimeEntry>, SearchFailure> {
    let gql = serde_json::json!({
        "query": &*SEARCH_QUERY,
        "variables": { "search": query }
    });

    throttle_before_anilist_request().await;

    let client = &*HTTP_CLIENT;
    let resp = match anilist_post(client).json(&gql).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("AniList request failed for query {:?}: {}", query, e);
            return Err(SearchFailure::NoAnswer(format!(
                "AniList unreachable: {}",
                e
            )));
        }
    };

    let status = resp.status();
    record_rate_limit_headers(resp.headers());

    // Fall back to Jikan on 403 (Cloudflare challenge), 429 and 5xx.
    if status == reqwest::StatusCode::FORBIDDEN
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
    {
        let retry_after_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        tracing::warn!(
            "AniList search HTTP {} for query {:?} (retry-after={:?})",
            status,
            query,
            retry_after_secs
        );
        // A cooldown, so later searches skip AniList. A Cloudflare 403
        // has no Retry-After and outlasts 60s, so it gets 5 minutes.
        let default_cooldown = if status == reqwest::StatusCode::FORBIDDEN {
            Duration::from_secs(300)
        } else {
            ANILIST_COOLDOWN_DEFAULT
        };
        let down = status.is_server_error() && retry_after_secs.is_none();
        if !down {
            set_anilist_cooldown(retry_after_secs, default_cooldown);
        }
        let reason = match status.as_u16() {
            429 => format!(
                "AniList rate-limited{}",
                retry_after_secs
                    .map(|r| format!(" (retry in {}s)", r))
                    .unwrap_or_default()
            ),
            403 => "AniList blocked our request (Cloudflare challenge)".to_string(),
            code => format!("AniList upstream error (HTTP {})", code),
        };
        return Err(if down {
            SearchFailure::Down(reason)
        } else {
            SearchFailure::NoAnswer(reason)
        });
    }

    // As text first, so a non-JSON error body makes a useful error.
    let body_text = resp.text_capped().await.map_err(|e| {
        SearchFailure::Unreadable(format!(
            "AniList response read failed (HTTP {}): {}",
            status, e
        ))
    })?;

    let body: serde_json::Value = match serde_json::from_str(&body_text) {
        Ok(v) => v,
        Err(parse_err) => {
            if !status.is_success() {
                let snippet: String = body_text.chars().take(200).collect();
                return Err(SearchFailure::Unreadable(format!(
                    "AniList search failed (HTTP {}): {}",
                    status,
                    snippet.trim()
                )));
            }
            return Err(SearchFailure::Unreadable(format!(
                "Failed to parse AniList response: {}",
                parse_err
            )));
        }
    };

    if !status.is_success() {
        let msg = extract_graphql_error(&body).unwrap_or_else(|| body.to_string());
        return Err(SearchFailure::Unreadable(format!(
            "AniList search failed (HTTP {}): {}",
            status, msg
        )));
    }

    if let Some(msg) = extract_graphql_error(&body) {
        return Err(SearchFailure::Unreadable(format!(
            "AniList search failed: {}",
            msg
        )));
    }

    let media = match body["data"]["Page"]["media"].as_array() {
        Some(arr) => arr,
        None => {
            // Schema mismatch: not cached.
            tracing::warn!(
                target: "ryokan::anilist",
                query = %query,
                "AniList response missing data.Page.media; not caching empty result"
            );
            return Ok(Vec::new());
        }
    };

    let mut entries: Vec<AnimeEntry> = media
        .iter()
        .filter_map(|m| {
            // Drop an entry with no usable id rather than keep it as 0.
            let id = m["id"].as_i64().filter(|&n| n > 0)?;
            Some(AnimeEntry {
                id,
                id_mal: m["idMal"].as_i64(),
                title_romaji: m["title"]["romaji"].as_str().unwrap_or("").to_string(),
                title_english: m["title"]["english"].as_str().unwrap_or("").to_string(),
                title_native: m["title"]["native"].as_str().unwrap_or("").to_string(),
                cover_url: m["coverImage"]["large"].as_str().unwrap_or("").to_string(),
                format: m["format"].as_str().unwrap_or("").to_string(),
                status: m["status"].as_str().unwrap_or("").to_string(),
                status_display: prettify_status(m["status"].as_str().unwrap_or("")),
                episodes: m["episodes"].as_i64().and_then(plausible_episode_count),
                season_year: m["seasonYear"].as_i64().map(|y| y as i32),
                source: "anilist".to_string(),
                average_score: m["averageScore"]
                    .as_i64()
                    .filter(|&n| n > 0)
                    .map(|s| s as i32),
            })
        })
        .collect();
    let with_zero = anibridge::counted_with_zero().await;
    for entry in &mut entries {
        leave_out_episode_zero(entry.id, &mut entry.episodes, &with_zero);
    }

    search_cache_put(cache_key.to_string(), entries.clone());
    Ok(entries)
}

/// Search Jikan. When it fails too, the error names both failures.
async fn fallback_jikan(
    query: &str,
    anilist_reason: Option<String>,
) -> Result<Vec<AnimeEntry>, String> {
    match jikan::search_anime(query).await {
        Ok(results) => Ok(results),
        Err(jikan_err) => Err(compose_search_error(anilist_reason.as_deref(), &jikan_err)),
    }
}

/// A readable message from an optional AniList failure reason (e.g.
/// "AniList rate-limited (retry in 28s)") and a Jikan one.
fn compose_search_error(anilist_reason: Option<&str>, jikan_err: &str) -> String {
    let al_rate_limited = anilist_reason
        .map(|r| r.contains("rate-limited") || r.contains("429"))
        .unwrap_or(false);
    let jikan_rate_limited = jikan_err.contains("rate-limited") || jikan_err.contains("429");

    if al_rate_limited && jikan_rate_limited {
        let hint = anilist_reason
            .and_then(|r| {
                let start = r.find("retry in ")?;
                let tail = &r[start + "retry in ".len()..];
                let end = tail.find(')').unwrap_or(tail.len());
                Some(tail[..end].to_string())
            })
            .map(|s| format!(" Try again in ~{}.", s))
            .unwrap_or_else(|| " Try again in a minute.".to_string());
        return format!(
            "Both AniList and Jikan/MAL are rate-limited right now.{}",
            hint
        );
    }

    match anilist_reason {
        Some(al) => format!("{}. MAL/Jikan fallback also failed: {}", al, jikan_err),
        None => format!("MAL/Jikan search failed: {}", jikan_err),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RelatedEntry {
    pub id: i64,
    pub id_mal: Option<i64>,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub cover_url: String,
    pub format: String,
    pub status: String,
    pub status_display: String,
    pub episodes: Option<i32>,
    pub relation_type: String,
    pub season_year: Option<i32>,
    pub media_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct StreamingEpisode {
    pub title: String,
    pub thumbnail: String,
    pub url: String,
    pub site: String,
}

/// Most episodes a provider's count is believed for. The longest finite
/// runs are under 2,000, and several callers build `1..=count` whole
/// (`i32::MAX` episodes is an 8 GB vector).
pub const MAX_PLAUSIBLE_EPISODES: i32 = 5_000;

/// A provider's episode count or episode number, or `None` when it is
/// not a positive number up to [`MAX_PLAUSIBLE_EPISODES`] (read as
/// "unknown", like a missing count).
pub fn plausible_episode_count(n: i64) -> Option<i32> {
    (1..=i64::from(MAX_PLAUSIBLE_EPISODES))
        .contains(&n)
        .then_some(n as i32)
}

/// Take the episode 0 out of a count AniList includes it in
/// (`anibridge::counted_with_zero`). Any other count, a corrected one
/// too, stays.
pub fn leave_out_episode_zero(id: i64, episodes: &mut Option<i32>, with_zero: &HashMap<i64, i32>) {
    if let Some(n) = with_zero.get(&id).filter(|n| *episodes == Some(**n)) {
        *episodes = Some(n - 1);
    }
}

/// [`leave_out_episode_zero`] for details as AniList sent them, their
/// relations' counts included (the numbering offsets are summed from
/// those).
async fn own_counts(mut details: Vec<AnimeDetail>) -> Vec<AnimeDetail> {
    let with_zero = anibridge::counted_with_zero().await;
    for detail in &mut details {
        leave_out_episode_zero(detail.id, &mut detail.episodes, &with_zero);
        for related in &mut detail.relations {
            leave_out_episode_zero(related.id, &mut related.episodes, &with_zero);
        }
    }
    details
}

/// [`plausible_episode_count`] for a cached detail blob, so a count
/// stored before the check existed is read through it too.
fn de_plausible_count<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i32>, D::Error> {
    Ok(Option::<i64>::deserialize(d)?.and_then(plausible_episode_count))
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct AnimeDetail {
    pub id: i64,
    pub id_mal: Option<i64>,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub cover_url: String,
    pub banner_url: String,
    pub format: String,
    pub status: String,
    pub status_display: String,
    #[serde(default, deserialize_with = "de_plausible_count")]
    pub episodes: Option<i32>,
    pub duration: Option<i32>,
    pub season: String,
    pub season_year: Option<i32>,
    /// AniList `endDate.year` once finished. `default` for older cached
    /// blobs.
    #[serde(default)]
    pub end_year: Option<i32>,
    /// AniList `isAdult` (Jikan: a `rating` starting with `Rx`; Kitsu:
    /// `nsfw`). `default` for older cached blobs.
    #[serde(default)]
    pub is_adult: bool,
    pub description: String,
    pub genres: Vec<String>,
    pub average_score: Option<i32>,
    pub average_score_display: Option<String>,
    pub score_is_ten_point: bool,
    pub score_class: String,
    #[serde(default, deserialize_with = "de_plausible_count")]
    pub next_airing_episode: Option<i32>,
    pub next_airing_at: Option<i64>,
    pub synonyms: Vec<String>,
    pub streaming_episodes: Vec<StreamingEpisode>,
    pub relations: Vec<RelatedEntry>,
}

impl AnimeDetail {
    /// The episode count, or for an airing series with no count yet
    /// (`episodes: null`) the episodes aired so far (`nextAiringEpisode - 1`).
    pub fn effective_episode_count(&self) -> i32 {
        match self.episodes.unwrap_or(0) {
            0 => self
                .next_airing_episode
                .map(|n| (n - 1).max(0))
                .unwrap_or(0),
            n => n,
        }
    }

    /// Finished or cancelled in any provider's words (Jikan's is
    /// `FINISHED_AIRING`). Never compare against `"FINISHED"` alone.
    pub fn is_finished(&self) -> bool {
        matches!(
            self.status.as_str(),
            "FINISHED" | "FINISHED_AIRING" | "CANCELLED"
        )
    }
}

fn prettify_status(status: &str) -> String {
    status.replace('_', " ")
}

fn score_class(score: Option<i32>, is_ten_point: bool) -> String {
    let class = if is_ten_point {
        match score {
            Some(s) if s >= 9 => "tag-score-purple",
            Some(s) if s >= 7 => "tag-score-green",
            Some(s) if s > 5 => "tag-score-yellow",
            _ => "tag-score-red",
        }
    } else {
        match score {
            Some(s) if s >= 85 => "tag-score-purple",
            Some(s) if s >= 75 => "tag-score-green",
            Some(s) if s > 65 => "tag-score-yellow",
            _ => "tag-score-red",
        }
    };
    class.to_string()
}

pub async fn get_anime_detail(id: i64) -> Result<AnimeDetail, String> {
    get_anime_detail_with_options(id, None, false).await
}

/// A fresh detail from the cache, if any. Lets a caller recover the chunks
/// a failed batch fetch completed.
pub async fn cached_anime_detail(id: i64) -> Option<AnimeDetail> {
    let cache = DETAIL_CACHE.read().await;
    cache.get(&id).and_then(|entry| {
        if entry.fetched_at.elapsed().as_secs() < DETAIL_CACHE_TTL_SECS {
            Some(entry.detail.clone())
        } else {
            None
        }
    })
}

/// Test-only: forget every memoized detail, so a test can take AniList
/// down after a fetch.
#[cfg(any(test, feature = "test-support"))]
pub async fn clear_detail_cache_for_tests() {
    DETAIL_CACHE.write().await.clear();
}

/// Test-only: forget every search's hits, so a test can answer a title it
/// has searched before with another entry.
#[cfg(any(test, feature = "test-support"))]
pub fn clear_search_cache_for_tests() {
    if let Ok(mut cache) = SEARCH_CACHE.lock() {
        cache.clear();
    }
}

/// Test-only: seed the detail cache, fresh for its 15-minute TTL.
#[cfg(test)]
pub async fn seed_detail_cache_for_tests(id: i64, detail: AnimeDetail) {
    remember_details(
        &mut *DETAIL_CACHE.write().await,
        [AnimeDetail { id, ..detail }],
    );
}

pub async fn get_anime_detail_with_options(
    id: i64,
    mal_id_hint: Option<i64>,
    force_mal_fallback: bool,
) -> Result<AnimeDetail, String> {
    if id < 0 {
        return jikan::get_anime_detail_cached(-id).await;
    }
    if force_mal_fallback && let Some(mid) = mal_id_hint {
        return jikan::get_anime_detail_cached(mid).await;
    }

    {
        let cache = DETAIL_CACHE.read().await;
        if let Some(entry) = cache.get(&id)
            && entry.fetched_at.elapsed().as_secs() < DETAIL_CACHE_TTL_SECS
        {
            return Ok(entry.detail.clone());
        }
    }

    let detail = fetch_anime_detail(id).await?;

    {
        let mut cache = DETAIL_CACHE.write().await;
        cache.insert(
            id,
            CacheEntry {
                detail: detail.clone(),
                fetched_at: Instant::now(),
            },
        );
        trim_detail_cache(&mut cache);
    }

    Ok(detail)
}

/// What to look a detail up by: an AniList id (`Media(id:)`, one entry)
/// or a MAL id (`Page { media(idMal:) }`, every AniList entry on it).
/// Both shapes share `MEDIA_DETAIL_FIELDS`.
#[derive(Debug, Clone, Copy)]
enum MediaSelector {
    Id(i64),
    IdMal(i64),
}

async fn fetch_anime_detail(id: i64) -> Result<AnimeDetail, String> {
    let mut tries = Tries::new();
    loop {
        // In a cooldown the fetch itself says so.
        let asked = tries.ready().await;
        match fetch_media_detail(MediaSelector::Id(id)).await {
            Ok(found) => {
                return found
                    .into_iter()
                    .next()
                    .ok_or_else(|| "Anime not found".to_string());
            }
            // An id AniList doesn't have is an answer.
            Err(e) if !asked || e.starts_with("AniList not found") => return Err(e),
            Err(e) => {
                if !tries.again().await {
                    return Err(e);
                }
            }
        }
    }
}

/// The detail query's `variables`. The unused selector must be omitted,
/// not sent as null: AniList reads `idMal: null` as "where idMal is null"
/// and answers Not Found.
fn build_media_selector_variables(
    selector: MediaSelector,
) -> serde_json::Map<String, serde_json::Value> {
    let mut variables = serde_json::Map::new();
    match selector {
        MediaSelector::Id(v) => {
            variables.insert("id".to_string(), serde_json::json!(v));
        }
        MediaSelector::IdMal(v) => {
            variables.insert("idMal".to_string(), serde_json::json!(v));
        }
    }
    variables
}

/// The `Media` field selection every detail fetch asks for, shared by
/// the by-id, by-MAL-id and batch query shapes. No `streamingEpisodes`:
/// nothing reads them, and they were a third to a half of a response.
const MEDIA_DETAIL_FIELDS: &str = r#"
    id
    idMal
    title { romaji english native }
    synonyms
    coverImage { large extraLarge }
    bannerImage
    format
    status
    episodes
    isAdult
    duration
    season
    seasonYear
    endDate { year }
    description(asHtml: true)
    genres
    averageScore
    nextAiringEpisode {
        episode
        airingAt
    }
    relations {
        edges {
            relationType(version: 2)
            node {
                id
                idMal
                title { romaji english native }
                format
                status
                episodes
                coverImage { large }
                type
                seasonYear
            }
        }
    }
"#;

static DETAIL_BY_ID_QUERY: LazyLock<String> = LazyLock::new(|| {
    compact_gql(&format!(
        "query ($id: Int) {{ Media(id: $id, type: ANIME) {{ {MEDIA_DETAIL_FIELDS} }} }}"
    ))
});

static DETAIL_BY_MAL_ID_QUERY: LazyLock<String> = LazyLock::new(|| {
    compact_gql(&format!(
        "query ($idMal: Int) {{ Page(perPage: 10) {{ media(idMal: $idMal, type: ANIME) {{ {MEDIA_DETAIL_FIELDS} }} }} }}"
    ))
});

/// A GraphQL document as sent: every run of whitespace one space (the
/// indentation was most of a request's body). Safe only because no query
/// holds a quoted string or a `#` comment.
pub(crate) fn compact_gql(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn fetch_media_detail(selector: MediaSelector) -> Result<Vec<AnimeDetail>, String> {
    // In a cooldown, don't send: a sweep would otherwise bounce every
    // request off 429 for its whole length.
    if anilist_cooldown_active() {
        return Err("AniList rate-limit cooldown active; skipping AniList request".to_string());
    }
    let variables = build_media_selector_variables(selector);
    // `Media(idMal:)` answers with one entry even when AniList has split
    // the MAL entry, so the MAL-id shape asks a `Page` for all of them.
    let query: &str = match selector {
        MediaSelector::Id(_) => &DETAIL_BY_ID_QUERY,
        MediaSelector::IdMal(_) => &DETAIL_BY_MAL_ID_QUERY,
    };
    let gql = serde_json::json!({
        "query": query,
        "variables": variables
    });

    throttle_before_anilist_request().await;

    let client = &*HTTP_CLIENT;
    let resp = anilist_post(client)
        .json(&gql)
        .send()
        .await
        .map_err(|e| format!("AniList request failed: {}", e))?;

    let status = resp.status();
    // Cloned for the cooldown after the body is consumed.
    let headers = resp.headers().clone();
    record_rate_limit_headers(&headers);

    // As text, so a Cloudflare HTML challenge can still be classified.
    let body_text = match resp.text_capped().await {
        Ok(t) => t,
        Err(e) => {
            // Keep a 429's rate-limit signal when its body fails to read,
            // or the caller would fall back to MAL on a throttle.
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let dur = cooldown_from_headers(&headers, ANILIST_COOLDOWN_DEFAULT);
                set_cooldown_until_now_plus(dur);
                return Err(format!(
                    "AniList rate-limited (HTTP 429): body read failed: {}",
                    e
                ));
            }
            return Err(format!(
                "AniList unavailable: failed to read response: {}",
                e
            ));
        }
    };

    if !status.is_success() {
        let (kind, msg) = classify_anilist_failure(status, &body_text);
        // Cooldown only on real throttling. 5xx and AniList's own 403s
        // mean "down", and a cooldown would block the MAL fallback.
        if kind == AniListFailureKind::RateLimited {
            // A Cloudflare 403 (the only 403 classed as throttling) has
            // no Retry-After and outlasts 60s.
            let default_cooldown = if status == reqwest::StatusCode::FORBIDDEN {
                Duration::from_secs(300)
            } else {
                ANILIST_COOLDOWN_DEFAULT
            };
            let dur = cooldown_from_headers(&headers, default_cooldown);
            set_cooldown_until_now_plus(dur);
        }
        return Err(msg);
    }

    let body: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
        format!(
            "AniList unavailable: parse error: {} (body: {})",
            e,
            excerpt(&body_text)
        )
    })?;

    if extract_graphql_error(&body).is_some() {
        // Classify a 200 too: AniList sends throttle messages in
        // `errors[]` with a 200 status.
        let (kind, msg) = classify_anilist_failure(status, &body_text);
        if kind == AniListFailureKind::RateLimited {
            let dur = cooldown_from_headers(&headers, ANILIST_COOLDOWN_DEFAULT);
            set_cooldown_until_now_plus(dur);
        }
        return Err(msg);
    }

    let details = match selector {
        MediaSelector::Id(_) => parse_media_node(&body["data"]["Media"])
            .into_iter()
            .collect(),
        MediaSelector::IdMal(_) => body["data"]["Page"]["media"]
            .as_array()
            .map(|nodes| nodes.iter().filter_map(parse_media_node).collect())
            .unwrap_or_default(),
    };
    Ok(own_counts(details).await)
}

/// One `Media` node as an `AnimeDetail`, or `None` without a positive id.
fn parse_media_node(m: &serde_json::Value) -> Option<AnimeDetail> {
    let streaming_episodes = m["streamingEpisodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|ep| StreamingEpisode {
                    title: ep["title"].as_str().unwrap_or("").to_string(),
                    thumbnail: ep["thumbnail"].as_str().unwrap_or("").to_string(),
                    url: ep["url"].as_str().unwrap_or("").to_string(),
                    site: ep["site"].as_str().unwrap_or("").to_string(),
                })
                .collect()
        })
        .unwrap_or_default();

    let relations = m["relations"]["edges"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|edge| {
                    let node = &edge["node"];
                    Some(RelatedEntry {
                        id: node["id"].as_i64()?,
                        id_mal: node["idMal"].as_i64(),
                        title_romaji: node["title"]["romaji"].as_str().unwrap_or("").to_string(),
                        title_english: node["title"]["english"].as_str().unwrap_or("").to_string(),
                        title_native: node["title"]["native"].as_str().unwrap_or("").to_string(),
                        cover_url: node["coverImage"]["large"]
                            .as_str()
                            .unwrap_or("")
                            .to_string(),
                        format: node["format"].as_str().unwrap_or("").to_string(),
                        status: node["status"].as_str().unwrap_or("").to_string(),
                        status_display: prettify_status(node["status"].as_str().unwrap_or("")),
                        episodes: node["episodes"].as_i64().and_then(plausible_episode_count),
                        relation_type: edge["relationType"].as_str().unwrap_or("").to_string(),
                        season_year: node["seasonYear"].as_i64().map(|y| y as i32),
                        media_type: node["type"].as_str().unwrap_or("").to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let id = m["id"].as_i64().filter(|&n| n > 0)?;
    Some(AnimeDetail {
        is_adult: m["isAdult"].as_bool().unwrap_or(false),
        id,
        id_mal: m["idMal"].as_i64(),
        title_romaji: m["title"]["romaji"].as_str().unwrap_or("").to_string(),
        title_english: m["title"]["english"].as_str().unwrap_or("").to_string(),
        title_native: m["title"]["native"].as_str().unwrap_or("").to_string(),
        cover_url: m["coverImage"]["extraLarge"]
            .as_str()
            .or_else(|| m["coverImage"]["large"].as_str())
            .unwrap_or("")
            .to_string(),
        banner_url: m["bannerImage"].as_str().unwrap_or("").to_string(),
        format: m["format"].as_str().unwrap_or("").to_string(),
        status: m["status"].as_str().unwrap_or("").to_string(),
        episodes: m["episodes"].as_i64().and_then(plausible_episode_count),
        duration: m["duration"].as_i64().map(|d| d as i32),
        season: m["season"].as_str().unwrap_or("").to_string(),
        season_year: m["seasonYear"].as_i64().map(|y| y as i32),
        end_year: m["endDate"]["year"].as_i64().map(|y| y as i32),
        description: sanitize_rich_description(m["description"].as_str().unwrap_or(""), true),
        genres: m["genres"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| g.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        average_score: m["averageScore"].as_i64().map(|s| s as i32),
        average_score_display: m["averageScore"].as_i64().map(|s| format!("{}%", s)),
        score_is_ten_point: false,
        score_class: score_class(m["averageScore"].as_i64().map(|s| s as i32), false),
        status_display: prettify_status(m["status"].as_str().unwrap_or("")),
        next_airing_episode: m["nextAiringEpisode"]["episode"]
            .as_i64()
            .and_then(plausible_episode_count),
        next_airing_at: m["nextAiringEpisode"]["airingAt"].as_i64(),
        synonyms: m["synonyms"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| s.as_str().map(|v| v.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        streaming_episodes,
        relations,
    })
}

/// Every AniList entry on MAL id `mal_id`, with full detail, in one round
/// trip. Usually one, but AniList splits some MAL entries (Steel Ball
/// Run's stages share MAL 61469), so a caller that needs the entry must
/// treat more than one as ambiguous. Each lands in `DETAIL_CACHE`.
pub async fn find_anime_details_by_mal_id(mal_id: i64) -> Result<Vec<AnimeDetail>, String> {
    let found = fetch_media_detail(MediaSelector::IdMal(mal_id)).await?;
    remember_details(
        &mut *DETAIL_CACHE.write().await,
        found.iter().filter(|d| d.id > 0).cloned(),
    );
    Ok(found)
}

/// Ids per batched detail request. `Page` allows 50, but with each
/// `Media`'s relations 50 exceeds AniList's query complexity cap.
const ANILIST_BATCH_SIZE: usize = 25;

/// The batch detail query, with [`ANILIST_BATCH_SIZE`] as its `perPage` so
/// the two can't drift apart (extra ids would silently go missing).
static BATCH_QUERY: LazyLock<String> = LazyLock::new(|| {
    compact_gql(&format!(
        "query ($ids: [Int]) {{ Page(perPage: {ANILIST_BATCH_SIZE}) {{ \
         media(id_in: $ids, type: ANIME) {{ {MEDIA_DETAIL_FIELDS} }} }} }}"
    ))
});

/// `ids` less those `DETAIL_CACHE` holds a fresh detail for, so a
/// prefetch asks AniList only for what the per-id path would fetch.
pub async fn ids_without_fresh_detail(ids: &[i64]) -> Vec<i64> {
    let cache = DETAIL_CACHE.read().await;
    ids.iter()
        .copied()
        .filter(|id| {
            !cache
                .get(id)
                .is_some_and(|e| e.fetched_at.elapsed().as_secs() < DETAIL_CACHE_TTL_SECS)
        })
        .collect()
}

/// Full details for many AniList ids, [`ANILIST_BATCH_SIZE`] per request.
/// Non-positive ids are dropped, and an id AniList has no entry for is
/// absent from the map.
///
/// The first failing chunk ends the call with `Err`, but the chunks done
/// before it are already in `DETAIL_CACHE`: a caller that wants them reads
/// [`cached_anime_detail`] per id.
pub async fn get_anime_details_batch(ids: &[i64]) -> Result<HashMap<i64, AnimeDetail>, String> {
    let unique_ids: Vec<i64> = ids
        .iter()
        .copied()
        .filter(|id| *id > 0)
        .collect::<HashSet<i64>>()
        .into_iter()
        .collect();
    if unique_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut out: HashMap<i64, AnimeDetail> = HashMap::with_capacity(unique_ids.len());
    let client = &*HTTP_CLIENT;

    for chunk in unique_ids.chunks(ANILIST_BATCH_SIZE) {
        if anilist_cooldown_active() {
            return Err("AniList rate-limit cooldown active; skipping AniList request".to_string());
        }

        let gql = serde_json::json!({
            "query": &*BATCH_QUERY,
            "variables": { "ids": chunk }
        });

        throttle_before_anilist_request().await;

        let resp = anilist_post(client)
            .json(&gql)
            .send()
            .await
            .map_err(|e| format!("AniList batch request failed: {}", e))?;

        let status = resp.status();
        let headers = resp.headers().clone();
        record_rate_limit_headers(&headers);

        let body_text = resp
            .text_capped()
            .await
            .map_err(|e| format!("AniList batch unavailable: failed to read response: {}", e))?;

        if !status.is_success() {
            let (kind, msg) = classify_anilist_failure(status, &body_text);
            if kind == AniListFailureKind::RateLimited {
                let default_cooldown = if status == reqwest::StatusCode::FORBIDDEN {
                    Duration::from_secs(300)
                } else {
                    ANILIST_COOLDOWN_DEFAULT
                };
                let dur = cooldown_from_headers(&headers, default_cooldown);
                set_cooldown_until_now_plus(dur);
            }
            return Err(msg);
        }

        let body: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
            format!(
                "AniList batch parse error: {} (body: {})",
                e,
                excerpt(&body_text)
            )
        })?;

        if extract_graphql_error(&body).is_some() {
            let (kind, msg) = classify_anilist_failure(status, &body_text);
            if kind == AniListFailureKind::RateLimited {
                let dur = cooldown_from_headers(&headers, ANILIST_COOLDOWN_DEFAULT);
                set_cooldown_until_now_plus(dur);
            }
            return Err(msg);
        }

        let media_arr = body["data"]["Page"]["media"].as_array();
        if let Some(media) = media_arr {
            let details = own_counts(media.iter().filter_map(parse_media_node).collect()).await;
            remember_details(&mut *DETAIL_CACHE.write().await, details.iter().cloned());
            out.extend(details.into_iter().map(|d| (d.id, d)));
        }
    }

    Ok(out)
}

/// AniList's rate-limit headers in one line for an error message, only
/// those present, so a log tells a real rate limit (`remaining=0`) from a
/// 429 of some other origin.
fn format_rate_limit_headers_for_log(headers: &reqwest::header::HeaderMap) -> String {
    let mut parts: Vec<String> = Vec::new();
    let read = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    };
    if let Some(v) = read("x-ratelimit-limit") {
        parts.push(format!("limit={v}"));
    }
    if let Some(v) = read("x-ratelimit-remaining") {
        parts.push(format!("remaining={v}"));
    }
    if let Some(v) = read("x-ratelimit-reset") {
        parts.push(format!("reset={v}"));
    }
    if let Some(v) = read("retry-after") {
        parts.push(format!("retry_after={v}"));
    }
    // Ryokan's own AniList requests in the last minute: with
    // `remaining=0` and this well under 30, something else on the same IP
    // spent the budget. Kept out of `parts` so "no rate-limit headers"
    // stays meaningful.
    let ryokan_60s = format!("ryokan_60s={}", rate_limit::recent_al_request_count_60s());
    if parts.is_empty() {
        // Likely not AniList's rate limiter (Cloudflare, a proxy).
        format!("no rate-limit headers; {ryokan_60s}")
    } else {
        parts.push(ryokan_60s);
        parts.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_implausible_episode_count_reads_as_unknown() {
        let node = serde_json::json!({
            "id": 1,
            "title": {"romaji": "Show"},
            "episodes": 2_147_483_647_i64,
            "nextAiringEpisode": {"episode": 9_999_999, "airingAt": 1},
        });
        let detail = parse_media_node(&node).expect("parses");
        assert_eq!(detail.episodes, None);
        assert_eq!(detail.next_airing_episode, None);
        assert_eq!(detail.effective_episode_count(), 0);

        // A cached blob from before the bound reads through it too.
        let mut blob = serde_json::to_value(&detail).unwrap();
        blob["episodes"] = serde_json::json!(2_147_483_647_i64);
        blob["next_airing_episode"] = serde_json::json!(-5);
        let cached: AnimeDetail = serde_json::from_value(blob.clone()).unwrap();
        assert_eq!((cached.episodes, cached.next_airing_episode), (None, None));
        blob["episodes"] = serde_json::json!(MAX_PLAUSIBLE_EPISODES);
        let cached: AnimeDetail = serde_json::from_value(blob.clone()).unwrap();
        assert_eq!(cached.episodes, Some(MAX_PLAUSIBLE_EPISODES));
        blob.as_object_mut().unwrap().remove("episodes");
        let cached: AnimeDetail = serde_json::from_value(blob).unwrap();
        assert_eq!(cached.episodes, None, "a missing count is still unknown");

        assert_eq!(plausible_episode_count(0), None);
        assert_eq!(plausible_episode_count(1), Some(1));
        assert_eq!(
            plausible_episode_count(i64::from(MAX_PLAUSIBLE_EPISODES) + 1),
            None
        );
    }

    #[test]
    fn anilist_post_carries_user_agent_and_referer() {
        let client = reqwest::Client::new();
        let req = anilist_post(&client).build().expect("request builds");
        assert_eq!(req.method(), reqwest::Method::POST);
        assert_eq!(
            req.headers()
                .get(reqwest::header::REFERER)
                .and_then(|v| v.to_str().ok()),
            Some(ANILIST_REFERER),
            "AniList refuses a request with no Referer as \"temporarily disabled\""
        );
        assert_eq!(
            req.headers()
                .get(reqwest::header::USER_AGENT)
                .and_then(|v| v.to_str().ok()),
            Some("Ryokan/0.1")
        );
    }

    #[test]
    fn format_rate_limit_headers_renders_present_fields_only() {
        use reqwest::header::HeaderMap;
        let mut h = HeaderMap::new();
        h.insert("x-ratelimit-limit", "30".parse().unwrap());
        h.insert("x-ratelimit-remaining", "0".parse().unwrap());
        h.insert("retry-after", "5".parse().unwrap());
        let out = format_rate_limit_headers_for_log(&h);
        assert!(out.contains("limit=30"), "got: {out}");
        assert!(out.contains("remaining=0"), "got: {out}");
        assert!(out.contains("retry_after=5"), "got: {out}");
        assert!(
            !out.contains("reset="),
            "absent header fields must be omitted; got: {out}"
        );
        assert!(
            out.contains("ryokan_60s="),
            "local request counter must always surface so the user can tell whether Ryokan or external traffic burned the AL budget; got: {out}"
        );
    }

    #[test]
    fn format_rate_limit_headers_falls_back_when_no_headers_present() {
        let h = reqwest::header::HeaderMap::new();
        let out = format_rate_limit_headers_for_log(&h);
        assert!(out.starts_with("no rate-limit headers"), "got: {out}");
        assert!(
            out.contains("ryokan_60s="),
            "local counter must surface even on the no-headers path; got: {out}"
        );
    }

    #[test]
    fn media_selector_omits_unused_var() {
        // AniList answers `{id: null, idMal: 1}` with Not Found.
        let by_id = build_media_selector_variables(MediaSelector::Id(42));
        assert_eq!(by_id.get("id").and_then(|v| v.as_i64()), Some(42));
        assert!(
            !by_id.contains_key("idMal"),
            "Id selector must NOT include idMal var (even as null) — sending null trips an AniList 404"
        );

        let by_mal = build_media_selector_variables(MediaSelector::IdMal(1));
        assert_eq!(by_mal.get("idMal").and_then(|v| v.as_i64()), Some(1));
        assert!(
            !by_mal.contains_key("id"),
            "IdMal selector must NOT include id var (even as null) — sending null trips an AniList 404"
        );
    }

    /// Compacting joins the lines, so a quoted string would change and a
    /// `#` comment would swallow the rest of the query. The detail queries
    /// leave out `streamingEpisodes` (unread, and a third to a half of a
    /// response) and share one field list.
    #[test]
    fn detail_queries_are_compact_and_lean() {
        for query in [
            &*DETAIL_BY_ID_QUERY,
            &*DETAIL_BY_MAL_ID_QUERY,
            &*BATCH_QUERY,
            &*SEARCH_QUERY,
            &*MEDIA_LIST_COLLECTION_QUERY,
            &*airing_schedules::QUERY,
        ] {
            assert!(query.starts_with("query ("), "{query}");
            assert!(!query.contains('\n'), "{query}");
            assert!(!query.contains("  "), "{query}");
            assert!(!query.contains('"'), "no string literal: {query}");
            assert!(!query.contains('#'), "no comment: {query}");
        }
        let fields = compact_gql(MEDIA_DETAIL_FIELDS);
        for query in [
            &*DETAIL_BY_ID_QUERY,
            &*DETAIL_BY_MAL_ID_QUERY,
            &*BATCH_QUERY,
        ] {
            assert!(!query.contains("streamingEpisodes"), "{query}");
            assert!(query.contains(&fields), "{query}");
        }
        assert!(
            BATCH_QUERY.contains(&format!("Page(perPage: {ANILIST_BATCH_SIZE})")),
            "{}",
            *BATCH_QUERY
        );
        assert!(DETAIL_BY_ID_QUERY.starts_with("query ($id: Int) { Media(id: $id, type: ANIME) {"));
        assert_eq!(compact_gql("\n  a {\n\tb\n  }\n"), "a { b }");
    }

    #[test]
    fn normalize_search_key_folds_whitespace_and_case() {
        assert_eq!(
            normalize_search_key(false, "  Jojo  Part  3 "),
            "al::jojo part 3"
        );
        assert_eq!(normalize_search_key(true, "\tFrieren\n"), "mal::frieren");
    }

    #[test]
    fn normalize_search_key_separates_al_from_mal_modes() {
        assert_ne!(
            normalize_search_key(false, "Bleach"),
            normalize_search_key(true, "Bleach")
        );
    }

    #[test]
    fn compose_error_when_both_rate_limited_suggests_retry() {
        let msg = compose_search_error(
            Some("AniList rate-limited (retry in 28s)"),
            "Jikan rate-limited (HTTP 429): You are being rate-limited",
        );
        assert!(
            msg.contains("Both AniList and Jikan/MAL are rate-limited"),
            "msg was: {}",
            msg
        );
        assert!(msg.contains("28s"), "retry hint lost: {}", msg);
    }

    #[test]
    fn compose_error_falls_back_when_only_one_rate_limited() {
        let msg = compose_search_error(
            Some("AniList rate-limited (retry in 28s)"),
            "Jikan unreachable: connection refused",
        );
        assert!(msg.starts_with("AniList rate-limited"), "msg was: {}", msg);
        assert!(
            msg.contains("connection refused"),
            "jikan detail lost: {}",
            msg
        );
        assert!(
            !msg.contains("Both AniList and Jikan/MAL"),
            "wrong branch: {}",
            msg
        );
    }

    #[test]
    fn compose_error_without_anilist_reason_uses_mal_prefix() {
        let msg = compose_search_error(None, "Jikan HTTP 500: upstream down");
        assert!(
            msg.starts_with("MAL/Jikan search failed"),
            "msg was: {}",
            msg
        );
        assert!(msg.contains("upstream down"));
    }

    #[test]
    fn search_cache_roundtrips_and_expires_on_ttl_mismatch() {
        let key = normalize_search_key(false, "test query unique 1");
        let entries = vec![AnimeEntry {
            id: 42,
            id_mal: None,
            title_romaji: "Test".into(),
            title_english: "".into(),
            title_native: "".into(),
            cover_url: "".into(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(12),
            season_year: Some(2020),
            source: "anilist".into(),
            average_score: Some(85),
        }];
        search_cache_put(key.clone(), entries.clone());
        let got = search_cache_get(&key).expect("cached value should be present");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, 42);

        let other = normalize_search_key(false, "completely different");
        assert!(search_cache_get(&other).is_none());
    }

    #[test]
    fn parse_media_list_collection_counts_an_entry_on_several_lists_once() {
        let lists = serde_json::json!([
            {
                "isCustomList": false,
                "entries": [
                    {
                        "mediaId": 100,
                        "status": "CURRENT",
                        "progress": 4,
                        "score": 8.5,
                        "updatedAt": 1_700_000_000_i64,
                        "notes": "",
                        "customLists": {"My picks": true, "On hold": false},
                    },
                    {
                        "mediaId": 200,
                        "status": "PLANNING",
                        "progress": 0,
                        "score": 0,
                        "updatedAt": 1_700_000_001_i64,
                        "notes": "",
                        "customLists": {},
                    }
                ]
            },
            {
                "isCustomList": true,
                "entries": [
                    {"mediaId": 100, "status": "CURRENT", "progress": 4}
                ]
            }
        ]);
        let arr = lists.as_array().unwrap();
        let out = parse_media_list_collection_lists(arr);
        assert_eq!(out.len(), 2, "custom-list bucket must not double-count");
        assert_eq!(out[0].media_id, 100);
        assert_eq!(out[0].status, "CURRENT");
        assert_eq!(out[0].progress, 4);
        assert!((out[0].score - 8.5).abs() < f64::EPSILON);
        assert_eq!(out[0].custom_lists, vec!["My picks".to_string()]);
        assert_eq!(out[1].media_id, 200);
        assert_eq!(out[1].status, "PLANNING");
        assert!(out[1].custom_lists.is_empty());
    }

    /// An entry hidden from the status lists comes in its custom lists'
    /// buckets alone. One in a status bucket is not hidden, whichever
    /// bucket AniList lists first.
    #[test]
    fn parse_media_list_collection_marks_entries_only_custom_lists_hold() {
        let entry = |id: i64, status: &str| {
            serde_json::json!({
                "mediaId": id,
                "status": status,
                "customLists": {"Airing": true, "Favorites": true},
            })
        };
        let lists = serde_json::json!([
            {
                "isCustomList": true,
                "entries": [entry(300, "CURRENT"), entry(400, "PLANNING"), entry(500, "CURRENT")]
            },
            {"isCustomList": false, "entries": [entry(500, "CURRENT")]},
            {"isCustomList": true, "entries": [entry(300, "CURRENT")]}
        ]);
        let out = parse_media_list_collection_lists(lists.as_array().unwrap());
        let read: Vec<(i64, &str, bool)> = out
            .iter()
            .map(|e| (e.media_id, e.status.as_str(), e.hidden))
            .collect();
        assert_eq!(
            read,
            [
                (500, "CURRENT", false),
                (300, "CURRENT", true),
                (400, "PLANNING", true)
            ]
        );
        assert_eq!(out[1].custom_lists.len(), 2);
    }

    #[test]
    fn parse_media_list_collection_handles_missing_optional_fields() {
        let lists = serde_json::json!([{
            "isCustomList": false,
            "entries": [{"mediaId": 7}]
        }]);
        let out = parse_media_list_collection_lists(lists.as_array().unwrap());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].media_id, 7);
        assert_eq!(out[0].progress, 0);
        assert!(out[0].notes.is_empty());
        assert!(out[0].custom_lists.is_empty());
    }

    #[test]
    fn parse_media_list_collection_drops_entries_without_media_id() {
        let lists = serde_json::json!([{
            "isCustomList": false,
            "entries": [
                {"status": "CURRENT"},
                {"mediaId": 99, "status": "CURRENT"}
            ]
        }]);
        let out = parse_media_list_collection_lists(lists.as_array().unwrap());
        assert_eq!(out.len(), 1, "entry without mediaId must be dropped");
        assert_eq!(out[0].media_id, 99);
    }

    #[test]
    fn extract_media_list_buckets_succeeds_for_populated_response() {
        let json = serde_json::json!({
            "data": {
                "MediaListCollection": {
                    "lists": [
                        {"isCustomList": false, "entries": []}
                    ],
                    "user": {"mediaListOptions": {"scoreFormat": "POINT_10"}}
                }
            }
        });
        let lists = extract_media_list_buckets(&json).unwrap();
        assert_eq!(lists.len(), 1);
    }

    #[test]
    fn extract_media_list_buckets_returns_empty_when_collection_is_null() {
        let json = serde_json::json!({
            "data": {
                "MediaListCollection": null
            }
        });
        let lists = extract_media_list_buckets(&json).unwrap();
        assert!(
            lists.is_empty(),
            "null MediaListCollection should yield empty lists"
        );
    }

    #[test]
    fn extract_media_list_buckets_returns_empty_when_lists_field_is_missing() {
        let json = serde_json::json!({
            "data": {
                "MediaListCollection": {
                    "user": {"mediaListOptions": {"scoreFormat": "POINT_10"}}
                }
            }
        });
        let lists = extract_media_list_buckets(&json).unwrap();
        assert!(lists.is_empty());
    }

    #[test]
    fn extract_media_list_buckets_errors_when_data_field_missing() {
        let json = serde_json::json!({});
        let err = extract_media_list_buckets(&json).unwrap_err();
        assert!(err.contains("missing data"), "got: {err}");
    }

    #[test]
    fn parse_media_node_reads_is_adult_and_defaults_false() {
        let adult = serde_json::json!({
            "id": 21521,
            "title": { "romaji": "Kowaremono: Risa THE ANIMATION" },
            "format": "OVA",
            "status": "FINISHED",
            "episodes": 1,
            "isAdult": true
        });
        assert!(parse_media_node(&adult).expect("parses").is_adult);

        let plain = serde_json::json!({
            "id": 1,
            "title": { "romaji": "Cowboy Bebop" },
            "format": "TV",
            "status": "FINISHED",
            "episodes": 26
        });
        assert!(!parse_media_node(&plain).expect("parses").is_adult);

        // Cached blobs written before the field existed still load.
        let mut detail = parse_media_node(&plain).expect("parses");
        detail.is_adult = true;
        let mut blob: serde_json::Value = serde_json::to_value(&detail).unwrap();
        blob.as_object_mut().unwrap().remove("is_adult");
        let back: AnimeDetail = serde_json::from_value(blob).unwrap();
        assert!(!back.is_adult);
    }

    #[test]
    fn the_detail_cache_stays_at_its_cap_when_batches_come_faster_than_it_expires() {
        // A sweep sends batch after batch inside the TTL. Each must trim
        // back to the cap, not drop one entry.
        let base = parse_media_node(&serde_json::json!({
            "id": 1,
            "title": { "romaji": "Batch Entry" },
            "format": "TV",
            "status": "FINISHED",
            "episodes": 12
        }))
        .expect("parses");
        let mut cache: HashMap<i64, CacheEntry> = HashMap::new();
        let batches = DETAIL_CACHE_MAX_ENTRIES / ANILIST_BATCH_SIZE + 10;
        for batch in 0..batches {
            let first = (batch * ANILIST_BATCH_SIZE) as i64 + 1;
            let ids = first..first + ANILIST_BATCH_SIZE as i64;
            remember_details(&mut cache, ids.map(|id| AnimeDetail { id, ..base.clone() }));
            assert!(
                cache.len() <= DETAIL_CACHE_MAX_ENTRIES,
                "after batch {batch}: {} entries",
                cache.len()
            );
        }
        assert_eq!(cache.len(), DETAIL_CACHE_MAX_ENTRIES);
        // The oldest went, and the newest batch is all there.
        let last = (batches * ANILIST_BATCH_SIZE) as i64;
        assert!(!cache.contains_key(&1));
        assert!((last - ANILIST_BATCH_SIZE as i64 + 1..=last).all(|id| cache.contains_key(&id)));
    }
}
