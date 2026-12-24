use crate::services::html::sanitize_rich_description;
use serde::Deserialize;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::models::log::LogCategory;
use crate::services::anilist::{AnimeDetail, AnimeEntry, RelatedEntry, StreamingEpisode};
use crate::services::http_body::CappedBody;
use crate::services::logger;

/// Default base for the MAL fallback. Tenrai's v1 API has Jikan v4's
/// schema and needs no auth; Jikan's public API closes October 1, 2026.
/// `JIKAN_API_BASE` overrides it with any Jikan-v4-compatible base.
const JIKAN_API: &str = crate::services::provider_address("https://api.tenrai.org/v1");

/// Most episode-list pages fetched for one series (100 episodes each).
const MAX_EPISODE_PAGES: i32 = 50;

/// Cache TTL in seconds (7 days).
const CACHE_TTL_SECS: i64 = 7 * 24 * 60 * 60;
const NEGATIVE_CACHE_SENTINEL: &str = "__RYOKAN_EMPTY__";
const DETAIL_CACHE_TTL_SECS: u64 = 15 * 60;
const DETAIL_CACHE_MAX_ENTRIES: usize = 500;

#[derive(Debug, Clone)]
struct DetailCacheEntry {
    detail: AnimeDetail,
    fetched_at: Instant,
}

static DETAIL_CACHE: LazyLock<RwLock<HashMap<i64, DetailCacheEntry>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// One shared client, so connections and TLS sessions are reused. The
/// timeouts keep a hung connection from holding a pool slot.
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("building the Jikan reqwest client should not fail")
});

/// Set by a 429: until then every Jikan call fails at once instead of
/// earning more 429s.
static JIKAN_COOLDOWN_UNTIL: LazyLock<StdMutex<Option<Instant>>> =
    LazyLock::new(|| StdMutex::new(None));

const JIKAN_COOLDOWN_DEFAULT: Duration = Duration::from_secs(60);
const JIKAN_COOLDOWN_MAX: Duration = Duration::from_secs(300);

fn jikan_cooldown_remaining() -> Option<Duration> {
    let guard = JIKAN_COOLDOWN_UNTIL.lock().ok()?;
    let until = (*guard)?;
    let now = Instant::now();
    if now < until { Some(until - now) } else { None }
}

fn set_jikan_cooldown(retry_after_secs: Option<u64>) {
    let dur = retry_after_secs
        .map(Duration::from_secs)
        .unwrap_or(JIKAN_COOLDOWN_DEFAULT)
        .min(JIKAN_COOLDOWN_MAX);
    if let Ok(mut guard) = JIKAN_COOLDOWN_UNTIL.lock() {
        *guard = Some(Instant::now() + dur);
    }
}

/// Jikan's JSON error body (`{"status":"429","type":"...","message":"..."}`)
/// as one line; a short snippet when it doesn't parse.
fn parse_jikan_error(status: reqwest::StatusCode, body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
        && let Some(msg) = v["message"].as_str()
    {
        // Take just the first sentence; the rest is usually a docs link.
        let short = msg.split('.').next().unwrap_or(msg).trim();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return format!("Jikan rate-limited (HTTP 429): {}", short);
        }
        return format!("Jikan HTTP {}: {}", status.as_u16(), short);
    }
    let snippet: String = body.chars().take(120).collect();
    format!("Jikan HTTP {}: {}", status.as_u16(), snippet.trim())
}

#[derive(Debug, Clone)]
pub struct EpisodeInfo {
    pub title: String,
    pub aired: String,
}

fn is_rate_limited(status: reqwest::StatusCode, body: &str) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || body.to_ascii_lowercase().contains("too many requests")
        || body.to_ascii_lowercase().contains("rate limit")
}

/// The pause before a rate-limited request's second try; each later one is
/// twice the last.
const FIRST_BACKOFF: Duration = if cfg!(any(test, feature = "test-support")) {
    Duration::from_millis(10)
} else {
    Duration::from_millis(700)
};

async fn get_text_with_retry(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let mut backoff = FIRST_BACKOFF;
    let mut last_err = String::new();

    for attempt in 0..4 {
        let resp = client
            .get(url)
            .header("User-Agent", "Ryokan/0.1")
            .send()
            .await
            .map_err(|e| format!("Jikan request failed: {}", e))?;

        let status = resp.status();
        let retry_after_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let text = resp
            .text_capped()
            .await
            .map_err(|e| format!("Failed to read Jikan response: {}", e))?;

        if status.is_success() {
            return Ok(text);
        }

        // By chars: a byte slice can split a multi-byte character and
        // panic.
        let preview: String = text.chars().take(200).collect();
        last_err = format!("HTTP {status}: {preview}");
        if is_rate_limited(status, &text) && attempt < 3 {
            tokio::time::sleep(backoff).await;
            backoff *= 2;
            continue;
        }

        // Retries spent on a rate limit: arm the cooldown so every later
        // call skips the round trip and the ~5 s of retry sleep.
        if is_rate_limited(status, &text) {
            set_jikan_cooldown(retry_after_secs);
        }
        return Err(last_err);
    }

    Err(last_err)
}

async fn get_json_with_retry<T: for<'de> serde::Deserialize<'de>>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T, String> {
    let text = get_text_with_retry(client, url).await?;
    serde_json::from_str(&text).map_err(|e| format!("Failed to parse Jikan response: {}", e))
}

#[derive(Deserialize)]
struct JikanResponse {
    data: Vec<JikanEpisode>,
}

#[derive(Deserialize)]
struct JikanEpisode {
    #[allow(dead_code)]
    mal_id: i32,
    #[serde(alias = "episode_id")]
    episode_id: Option<i32>,
    title: Option<String>,
    aired: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    data: Vec<SearchAnime>,
}

#[derive(Debug, Deserialize)]
struct SearchAnime {
    mal_id: i64,
    #[serde(default)]
    title: Option<String>,
    title_english: Option<String>,
    title_japanese: Option<String>,
    images: Option<SearchImages>,
    #[serde(rename = "type")]
    anime_type: Option<String>,
    status: Option<String>,
    episodes: Option<i32>,
    /// MAL's 1-10 score, e.g. `7.85`; times 10 for AniList's 0-100 scale.
    score: Option<f64>,
    /// The year of a TV premiere. A search result carries it as the
    /// detail does; for a film or an OVA it is null and `aired.from`
    /// has the date.
    #[serde(default)]
    year: Option<i32>,
    #[serde(default)]
    aired: Option<AiredInfo>,
}

#[derive(Debug, Deserialize)]
struct SearchImages {
    jpg: Option<ImageSet>,
    webp: Option<ImageSet>,
}

#[derive(Debug, Deserialize)]
struct ImageSet {
    large_image_url: Option<String>,
    image_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FullResponse {
    data: FullAnime,
}

#[derive(Debug, Deserialize)]
struct RelationsResponse {
    data: Vec<RelationGroupResponse>,
}

#[derive(Debug, Deserialize)]
struct RelationGroupResponse {
    relation: String,
    entry: Vec<RelationEntryResponse>,
}

#[derive(Debug, Deserialize)]
struct RelationEntryResponse {
    mal_id: i64,
    #[serde(rename = "type")]
    media_type: String,
    name: String,
    #[allow(dead_code)]
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FullAnime {
    mal_id: i64,
    #[serde(default)]
    title: Option<String>,
    title_english: Option<String>,
    title_japanese: Option<String>,
    synopsis: Option<String>,
    background: Option<String>,
    /// MAL age-rating label, e.g. `Rx - Hentai`; the adult signal.
    #[serde(default)]
    rating: Option<String>,
    images: Option<SearchImages>,
    trailer: Option<TrailerInfo>,
    #[serde(rename = "type")]
    anime_type: Option<String>,
    status: Option<String>,
    episodes: Option<i32>,
    duration: Option<String>,
    season: Option<String>,
    year: Option<i32>,
    score: Option<f64>,
    genres: Option<Vec<NamedItem>>,
    themes: Option<Vec<NamedItem>>,
    demographics: Option<Vec<NamedItem>>,
    aired: Option<AiredInfo>,
    /// `/full` carries the relation graph, saving a `/relations` request.
    /// Empty if it ever doesn't: there is no fallback to `/relations`.
    #[serde(default)]
    relations: Option<Vec<RelationGroupResponse>>,
}

#[derive(Debug, Deserialize)]
struct TrailerInfo {
    images: Option<TrailerImages>,
    #[allow(dead_code)]
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TrailerImages {
    maximum_image_url: Option<String>,
    large_image_url: Option<String>,
    medium_image_url: Option<String>,
    image_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NamedItem {
    name: String,
}

#[derive(Debug, Deserialize)]
struct AiredInfo {
    from: Option<String>,
    to: Option<String>,
}

/// The year of a Jikan ISO-8601 air date (`YYYY-MM-DDT...`), for
/// `end_year` from `aired.to`.
fn parse_air_year(value: Option<&str>) -> Option<i32> {
    value
        .and_then(|s| s.get(0..4))
        .and_then(|y| y.parse::<i32>().ok())
}

pub async fn search_anime(query: &str) -> Result<Vec<AnimeEntry>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }

    // Honor the cooldown: when AniList is throttled every search falls
    // back here, and ignoring a 429 would drain Jikan's budget too.
    if let Some(remaining) = jikan_cooldown_remaining() {
        return Err(format!(
            "Jikan rate-limited (cooldown {}s remaining)",
            remaining.as_secs().max(1)
        ));
    }

    let client = &*HTTP_CLIENT;
    let api_base = std::env::var("JIKAN_API_BASE").unwrap_or_else(|_| JIKAN_API.to_string());
    let url = format!("{}/anime", api_base.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .query(&[("q", query), ("limit", "10")])
        .header("User-Agent", "Ryokan/0.1")
        .send()
        .await
        .map_err(|e| format!("Jikan unreachable: {}", e))?;

    let status = resp.status();
    let retry_after_secs = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    let text = resp
        .text_capped()
        .await
        .map_err(|e| format!("Failed to read Jikan search response: {}", e))?;

    if !status.is_success() {
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            set_jikan_cooldown(retry_after_secs);
        }
        return Err(parse_jikan_error(status, &text));
    }

    let body: SearchResponse = serde_json::from_str(&text)
        .map_err(|e| format!("Failed to parse Jikan search response: {}", e))?;

    Ok(body
        .data
        .into_iter()
        .map(|anime| {
            let (format, _) = normalize_enum_label(anime.anime_type);
            let (status, status_display) = normalize_enum_label(anime.status);
            AnimeEntry {
                id: -anime.mal_id,
                id_mal: Some(anime.mal_id),
                title_romaji: anime.title.clone().unwrap_or_default(),
                title_english: anime.title_english.unwrap_or_default(),
                title_native: anime.title_japanese.unwrap_or_default(),
                cover_url: first_image_url(anime.images.as_ref()),
                format,
                status,
                status_display,
                episodes: anime
                    .episodes
                    .and_then(|n| crate::services::anilist::plausible_episode_count(n.into())),
                // The Add New page sends this with the add, and the
                // series folder is named from it then (`{series.year}`,
                // or the year that tells two same-titled series apart).
                season_year: anime.year.or_else(|| {
                    parse_air_year(anime.aired.as_ref().and_then(|a| a.from.as_deref()))
                }),
                source: "mal".to_string(),
                // 7.85 becomes 79 on AniList's scale.
                average_score: anime
                    .score
                    .filter(|s| *s > 0.0)
                    .map(|s| (s * 10.0).round() as i32),
            }
        })
        .collect())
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

fn prettify_label(raw: &str) -> String {
    raw.replace('_', " ").to_uppercase()
}

fn normalize_enum_label(raw: Option<String>) -> (String, String) {
    let raw = raw.unwrap_or_default();
    let enum_value = raw.to_uppercase().replace(' ', "_");
    let display = prettify_label(&enum_value);
    (enum_value, display)
}

async fn fetch_relation_card_detail(mal_id: i64, fallback_name: &str) -> RelatedEntry {
    let fallback = || RelatedEntry {
        id: -mal_id,
        id_mal: Some(mal_id),
        title_romaji: fallback_name.to_string(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        format: String::new(),
        status: String::new(),
        status_display: String::new(),
        episodes: None,
        relation_type: String::new(),
        season_year: None,
        media_type: "ANIME".to_string(),
    };

    let client = &*HTTP_CLIENT;
    let api_base = std::env::var("JIKAN_API_BASE").unwrap_or_else(|_| JIKAN_API.to_string());
    let url = format!("{}/anime/{}/full", api_base.trim_end_matches('/'), mal_id);
    let body: FullResponse = match get_json_with_retry(client, &url).await {
        Ok(body) => body,
        Err(_) => return fallback(),
    };

    let anime = body.data;
    let (format, _) = normalize_enum_label(anime.anime_type);
    let (status, status_display) = normalize_enum_label(anime.status);
    RelatedEntry {
        id: -anime.mal_id,
        id_mal: Some(anime.mal_id),
        title_romaji: non_empty(anime.title.as_deref().unwrap_or(""), fallback_name),
        title_english: anime.title_english.unwrap_or_default(),
        title_native: anime.title_japanese.unwrap_or_default(),
        cover_url: first_image_url(anime.images.as_ref()),
        format,
        status,
        status_display,
        episodes: anime
            .episodes
            .and_then(|n| crate::services::anilist::plausible_episode_count(n.into())),
        relation_type: String::new(),
        season_year: anime.year,
        media_type: "ANIME".to_string(),
    }
}

/// Relation cards for the groups `/full` returned: one `/anime/{id}`
/// request per anime entry, for its cover and title.
async fn enrich_relations(groups: Vec<RelationGroupResponse>) -> Vec<RelatedEntry> {
    // Jikan allows about 3 req/s and 60 req/min anonymously, and one 429
    // here arms the cooldown for every search. 2 req/s and 8 cards keep
    // a big franchise inside the budget; the panel needs no more.
    const MAX_RELATION_FETCHES: usize = 8;
    const RELATION_FETCH_INTERVAL_MS: u64 = 500;

    let mut out = Vec::new();
    let mut request_count: usize = 0;
    'outer: for group in groups {
        let rel_type = group.relation.to_uppercase().replace(' ', "_");
        for entry in group.entry {
            if !entry.media_type.eq_ignore_ascii_case("ANIME") {
                continue;
            }
            if request_count >= MAX_RELATION_FETCHES {
                break 'outer;
            }
            if request_count > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(RELATION_FETCH_INTERVAL_MS))
                    .await;
            }
            request_count += 1;

            let mut card = fetch_relation_card_detail(entry.mal_id, &entry.name).await;
            card.relation_type = rel_type.clone();
            out.push(card);
        }
    }
    out
}

fn non_empty(value: &str, fallback: &str) -> String {
    if value.trim().is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

/// Test-only: seed the detail cache, fresh for its 15-minute TTL.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_detail_cache_for_tests(mal_id: i64, detail: AnimeDetail) {
    let mut cache = DETAIL_CACHE.write().await;
    cache.insert(
        mal_id,
        DetailCacheEntry {
            detail,
            fetched_at: Instant::now(),
        },
    );
}

/// Test-only: drop one detail-cache entry (the cache is process-wide).
#[cfg(any(test, feature = "test-support"))]
pub async fn clear_detail_cache_entry_for_tests(mal_id: i64) {
    let mut cache = DETAIL_CACHE.write().await;
    cache.remove(&mal_id);
}

/// Test-only: clear the detail cache and the cooldown. A cooldown left
/// by one test's 429 fails every later call before its mock is reached.
#[cfg(any(test, feature = "test-support"))]
pub async fn reset_state_for_tests() {
    {
        let mut cache = DETAIL_CACHE.write().await;
        cache.clear();
    }
    if let Ok(mut g) = JIKAN_COOLDOWN_UNTIL.lock() {
        *g = None;
    }
}

pub async fn get_anime_detail_cached(mal_id: i64) -> Result<AnimeDetail, String> {
    {
        let cache = DETAIL_CACHE.read().await;
        if let Some(entry) = cache.get(&mal_id)
            && entry.fetched_at.elapsed().as_secs() < DETAIL_CACHE_TTL_SECS
        {
            return Ok(entry.detail.clone());
        }
    }

    let detail = get_anime_detail(mal_id).await?;

    {
        let mut cache = DETAIL_CACHE.write().await;
        cache.insert(
            mal_id,
            DetailCacheEntry {
                detail: detail.clone(),
                fetched_at: Instant::now(),
            },
        );
        // Bounded like anilist::DETAIL_CACHE: expired first, then oldest.
        if cache.len() > DETAIL_CACHE_MAX_ENTRIES {
            let expired: Vec<i64> = cache
                .iter()
                .filter(|(_, e)| e.fetched_at.elapsed().as_secs() >= DETAIL_CACHE_TTL_SECS)
                .map(|(k, _)| *k)
                .collect();
            for k in &expired {
                cache.remove(k);
            }
            if cache.len() > DETAIL_CACHE_MAX_ENTRIES
                && let Some((&oldest_key, _)) = cache.iter().min_by_key(|(_, e)| e.fetched_at)
            {
                cache.remove(&oldest_key);
            }
        }
    }

    Ok(detail)
}

/// A MAL entry's romaji and English titles, in that order (either may be
/// empty). From the detail cache, else one `/anime/{id}` request without
/// `get_anime_detail`'s relation fetches. For split MAL entries, whose
/// titles are all the metadata refresh keeps.
pub async fn get_anime_titles(mal_id: i64) -> Result<(String, String), String> {
    {
        let cache = DETAIL_CACHE.read().await;
        if let Some(entry) = cache.get(&mal_id)
            && entry.fetched_at.elapsed().as_secs() < DETAIL_CACHE_TTL_SECS
        {
            return Ok((
                entry.detail.title_romaji.clone(),
                entry.detail.title_english.clone(),
            ));
        }
    }
    let api_base = std::env::var("JIKAN_API_BASE").unwrap_or_else(|_| JIKAN_API.to_string());
    let url = format!("{}/anime/{}", api_base.trim_end_matches('/'), mal_id);
    let body: FullResponse = get_json_with_retry(&HTTP_CLIENT, &url)
        .await
        .map_err(|e| format!("Jikan titles failed: {}", e))?;
    if body.data.mal_id != mal_id {
        return Err(format!(
            "Jikan titles failed: asked for MAL {mal_id}, got {}",
            body.data.mal_id
        ));
    }
    Ok((
        body.data.title.unwrap_or_default(),
        body.data.title_english.unwrap_or_default(),
    ))
}

/// MAL's `rating` label is the only adult signal Jikan carries. `Rx -
/// Hentai` is the tier AniList also flags `isAdult`; `R+ - Mild Nudity`
/// and below are not adult on either site.
fn is_adult_rating(rating: Option<&str>) -> bool {
    rating.is_some_and(|r| r.trim_start().starts_with("Rx"))
}

pub async fn get_anime_detail(mal_id: i64) -> Result<AnimeDetail, String> {
    let client = &*HTTP_CLIENT;
    let api_base = std::env::var("JIKAN_API_BASE").unwrap_or_else(|_| JIKAN_API.to_string());
    let url = format!("{}/anime/{}/full", api_base.trim_end_matches('/'), mal_id);
    let body: FullResponse = get_json_with_retry(client, &url)
        .await
        .map_err(|e| format!("Jikan detail failed: {}", e))?;

    let mut anime = body.data;
    let mut genres = Vec::new();
    if let Some(items) = anime.genres {
        genres.extend(items.into_iter().map(|g| g.name));
    }
    if let Some(items) = anime.themes {
        genres.extend(items.into_iter().map(|g| g.name));
    }
    if let Some(items) = anime.demographics {
        genres.extend(items.into_iter().map(|g| g.name));
    }

    let description = build_description(&anime.synopsis, &anime.background);
    let duration = parse_duration_minutes(anime.duration.as_deref());
    let next_airing = estimate_next_airing(
        &anime.status,
        anime.aired.as_ref().and_then(|a| a.from.as_deref()),
    );
    let end_year = parse_air_year(anime.aired.as_ref().and_then(|a| a.to.as_deref()));
    let (format, _) = normalize_enum_label(anime.anime_type.clone());
    let (status, status_display) = normalize_enum_label(anime.status.clone());
    // Relations come in the `/full` payload.
    let relations = enrich_relations(anime.relations.take().unwrap_or_default()).await;

    Ok(AnimeDetail {
        is_adult: is_adult_rating(anime.rating.as_deref()),
        id: -anime.mal_id,
        id_mal: Some(anime.mal_id),
        title_romaji: anime.title.clone().unwrap_or_default(),
        title_english: anime.title_english.unwrap_or_default(),
        title_native: anime.title_japanese.unwrap_or_default(),
        cover_url: first_image_url(anime.images.as_ref()),
        banner_url: anime
            .trailer
            .as_ref()
            .and_then(|t| t.images.as_ref())
            .map(first_trailer_image_url)
            .unwrap_or_default(),
        format,
        status,
        status_display,
        episodes: anime
            .episodes
            .and_then(|n| crate::services::anilist::plausible_episode_count(n.into())),
        duration,
        season: anime.season.unwrap_or_default().to_uppercase(),
        season_year: anime.year,
        end_year,
        description,
        genres,
        average_score: anime.score.map(|s| s.round() as i32),
        average_score_display: anime.score.map(format_ten_point_score),
        score_is_ten_point: true,
        score_class: score_class(anime.score.map(|s| s.round() as i32), true),
        next_airing_episode: next_airing
            .and_then(|(ep, _)| ep)
            .and_then(|n| crate::services::anilist::plausible_episode_count(n.into())),
        next_airing_at: next_airing.and_then(|(_, ts)| ts),
        synonyms: Vec::new(),
        streaming_episodes: anime
            .trailer
            .and_then(|t| t.url)
            .map(|url| {
                vec![StreamingEpisode {
                    title: "Trailer".to_string(),
                    thumbnail: String::new(),
                    url,
                    site: "Trailer".to_string(),
                }]
            })
            .unwrap_or_default(),
        relations,
    })
}

async fn fetch_relation_groups_raw(mal_id: i64) -> Result<Vec<RelationGroupResponse>, String> {
    let client = &*HTTP_CLIENT;
    let api_base = std::env::var("JIKAN_API_BASE").unwrap_or_else(|_| JIKAN_API.to_string());
    let url = format!(
        "{}/anime/{}/relations",
        api_base.trim_end_matches('/'),
        mal_id
    );
    get_json_with_retry::<RelationsResponse>(client, &url)
        .await
        .map(|body| body.data)
}

/// The sequels after `start_mal_id` in order, at most `max_extra`, and
/// whether every request for them was answered.
async fn fetch_sequel_chain_ids(start_mal_id: i64, max_extra: usize) -> (Vec<i64>, bool) {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    seen.insert(start_mal_id);
    let mut current = start_mal_id;

    for _ in 0..max_extra {
        let Ok(groups) = fetch_relation_groups_raw(current).await else {
            return (out, false);
        };
        let next_id = groups
            .into_iter()
            .find(|g| g.relation.eq_ignore_ascii_case("Sequel"))
            .and_then(|g| {
                g.entry.into_iter().find_map(|entry| {
                    if entry.media_type.eq_ignore_ascii_case("anime")
                        && !seen.contains(&entry.mal_id)
                    {
                        Some(entry.mal_id)
                    } else {
                        None
                    }
                })
            });

        let Some(next_id) = next_id else {
            break;
        };
        seen.insert(next_id);
        out.push(next_id);
        current = next_id;
    }

    (out, true)
}

pub async fn fetch_episode_titles(db: &SqlitePool, mal_id: i64) -> HashMap<i32, EpisodeInfo> {
    cached_or_fetched(db, mal_id).await.0
}

/// The cached list within its TTL, else MAL's. `false` when MAL did not
/// give all of it: see [`fetch_over_last_known`].
async fn cached_or_fetched(db: &SqlitePool, mal_id: i64) -> (HashMap<i32, EpisodeInfo>, bool) {
    if let Ok(Some(cached)) = get_cached_episodes(db, mal_id).await {
        return (cached, true);
    }
    let (episodes, complete) = fetch_over_last_known(db, mal_id).await;
    if complete {
        let _ = cache_episodes(db, mal_id, &episodes).await;
    }
    (episodes, complete)
}

/// MAL's list, asked for now, and whether all of it arrived. What did not
/// arrive comes from the last list MAL gave, however old: a request that
/// failed says nothing about an episode's title. Not cached here, and an
/// incomplete list never is, so the next caller asks again.
async fn fetch_over_last_known(db: &SqlitePool, mal_id: i64) -> (HashMap<i32, EpisodeInfo>, bool) {
    let arrived = match fetch_from_jikan(mal_id).await {
        Ok((episodes, true)) => return (episodes, true),
        Ok((first_pages, false)) => first_pages,
        Err(err) => {
            log_episode_fetch_failure(db, mal_id, &err).await;
            HashMap::new()
        }
    };
    let mut episodes = last_known_episodes(db, mal_id).await;
    episodes.extend(arrived);
    (episodes, false)
}

/// The System → Logs line for a failed episode-list fetch, which
/// explains titles that fell back to Kitsu. A cooldown refusal goes to
/// `tracing` only: the 429 that armed it was the event, and a line per
/// series for the rest of the window is noise.
async fn log_episode_fetch_failure(db: &SqlitePool, mal_id: i64, err: &str) {
    if err.starts_with(COOLDOWN_ERROR_PREFIX) {
        tracing::debug!("Jikan episode fetch skipped for mal_id {}: {}", mal_id, err);
        return;
    }
    logger::warn(
        db,
        LogCategory::Jikan,
        &format!("Episode list fetch failed for MAL {}", mal_id),
        err,
    )
    .await;
}

/// Prefix of the `Err` `fetch_from_jikan` returns without sending a
/// request because a prior 429 armed the cooldown.
const COOLDOWN_ERROR_PREFIX: &str = "Jikan rate-limited (cooldown";

pub async fn fetch_episode_titles_for_detail(
    db: &SqlitePool,
    detail: &AnimeDetail,
) -> HashMap<i32, EpisodeInfo> {
    fetch_episode_list_for_detail(db, detail).await.0
}

/// [`fetch_episode_titles_for_detail`], and whether MAL answered for the
/// whole list. After a `false`, an episode missing here may have a title
/// all the same.
pub async fn fetch_episode_list_for_detail(
    db: &SqlitePool,
    detail: &AnimeDetail,
) -> (HashMap<i32, EpisodeInfo>, bool) {
    let Some(mal_id) = detail.id_mal else {
        return (HashMap::new(), true);
    };

    // An airing series has `episodes: null`, so without
    // `nextAiringEpisode - 1` as a floor any short cached list would pass
    // and a broken partial fetch would stay cached.
    let effective_target = detail.episodes.unwrap_or(0).max(
        detail
            .next_airing_episode
            .map(|n| (n - 1).max(0))
            .unwrap_or(0),
    );

    // MAL trails AniList by an episode or so on long runners; this gap
    // doesn't refetch on every view. Keep it tight: at 10, a 12-episode
    // season with 2 cached (2 + 10 >= 12) never refetched for the 7-day
    // TTL.
    const JIKAN_LAG_TOLERANCE: i32 = 2;

    let cached = get_cached_episodes(db, mal_id).await.ok().flatten();
    if let Some(cached) = &cached {
        let cached_count = cached.len() as i32;
        // A finished entry's list is as complete as MAL makes it (MAL
        // lists fewer for some: Haruhi 2009, 14 of 28). It is asked again
        // when the TTL lapses or the manual rebuild drops it.
        if effective_target <= 0
            || cached.is_empty()
            || detail.is_finished()
            || cached_count + JIKAN_LAG_TOLERANCE >= effective_target
        {
            return (cached.clone(), true);
        }
    }

    // Fetch directly, not through `fetch_episode_titles`, which would
    // return the same short cache. A failure leaves the cache alone, so
    // the next tick asks again instead of reading a 7-day sentinel, or a
    // finished entry's cut-short list, which no count check would catch.
    let (mut merged, complete) = fetch_over_last_known(db, mal_id).await;
    if !complete {
        return (merged, false);
    }
    let target_count = effective_target;
    if target_count <= 0 || (merged.len() as i32) >= target_count {
        let _ = cache_episodes(db, mal_id, &merged).await;
        return (merged, true);
    }

    let (sequel_ids, mut chain_read) = fetch_sequel_chain_ids(mal_id, 4).await;
    let mut next_number = merged.keys().max().copied().unwrap_or(0) + 1;
    for sequel_id in sequel_ids {
        let (sequel_eps, whole) = cached_or_fetched(db, sequel_id).await;
        // The next sequel's episodes would take this one's numbers.
        if !whole {
            chain_read = false;
            break;
        }
        if sequel_eps.is_empty() {
            continue;
        }
        let mut ordered: Vec<_> = sequel_eps.into_iter().collect();
        ordered.sort_by_key(|(num, _)| *num);
        for (_, info) in ordered {
            merged.insert(next_number, info);
            next_number += 1;
            if target_count > 0 && (merged.len() as i32) >= target_count {
                let _ = cache_episodes(db, mal_id, &merged).await;
                return (merged, true);
            }
        }
    }

    // A list from before that has the sequels' episodes outlives one
    // without them.
    if !chain_read {
        let mut known = last_known_episodes(db, mal_id).await;
        if known.keys().any(|n| !merged.contains_key(n)) {
            known.extend(merged);
            return (known, false);
        }
    }
    let _ = cache_episodes(db, mal_id, &merged).await;
    (merged, chain_read)
}

/// The titled episodes of the last list MAL gave, past its TTL too. A row
/// with no title is left out: another provider may have one by now.
async fn last_known_episodes(db: &SqlitePool, mal_id: i64) -> HashMap<i32, EpisodeInfo> {
    let rows: Vec<(i32, String, String)> = sqlx::query_as(
        "SELECT episode_number, title, aired FROM episode_cache
         WHERE mal_id = ? AND episode_number > 0 AND TRIM(title) != ''",
    )
    .bind(mal_id)
    .fetch_all(db)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|(number, title, aired)| (number, EpisodeInfo { title, aired }))
        .collect()
}

async fn get_cached_episodes(
    db: &SqlitePool,
    mal_id: i64,
) -> Result<Option<HashMap<i32, EpisodeInfo>>, sqlx::Error> {
    let rows: Vec<(i32, String, String)> = sqlx::query_as(
        r#"
        SELECT episode_number, title, aired FROM episode_cache
        WHERE mal_id = ?
        AND cached_at > datetime('now', ? || ' seconds')
        "#,
    )
    .bind(mal_id)
    .bind(-CACHE_TTL_SECS)
    .fetch_all(db)
    .await?;

    if rows.is_empty() {
        return Ok(None);
    }

    let mut map = HashMap::new();
    let mut has_negative_sentinel = false;
    for (num, title, aired) in rows {
        if num == 0 && title == NEGATIVE_CACHE_SENTINEL {
            has_negative_sentinel = true;
            continue;
        }
        map.insert(num, EpisodeInfo { title, aired });
    }

    if has_negative_sentinel || !map.is_empty() {
        Ok(Some(map))
    } else {
        Ok(None)
    }
}

async fn cache_episodes(
    db: &SqlitePool,
    mal_id: i64,
    episodes: &HashMap<i32, EpisodeInfo>,
) -> Result<(), sqlx::Error> {
    // One transaction: one fsync and one writer-lock hold instead of
    // one per row (1,100 for One Piece).
    let mut tx = db.begin().await?;

    sqlx::query("DELETE FROM episode_cache WHERE mal_id = ?")
        .bind(mal_id)
        .execute(&mut *tx)
        .await?;

    if episodes.is_empty() {
        tracing::debug!(
            "MAL lists no episodes for mal_id {}; caching that for {} days",
            mal_id,
            CACHE_TTL_SECS / 86_400
        );
        sqlx::query(
            "INSERT INTO episode_cache (mal_id, episode_number, title, aired) VALUES (?, 0, ?, '')",
        )
        .bind(mal_id)
        .bind(NEGATIVE_CACHE_SENTINEL)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(());
    }

    for (num, info) in episodes {
        sqlx::query(
            "INSERT INTO episode_cache (mal_id, episode_number, title, aired) VALUES (?, ?, ?, ?)",
        )
        .bind(mal_id)
        .bind(num)
        .bind(&info.title)
        .bind(&info.aired)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

/// End the TTL of every cached episode row for a MAL id, sentinel
/// included, so the next read fetches. The manual metadata rebuild calls
/// it: a sentinel left by a cold answer would otherwise keep Kitsu's
/// titles for its 7-day TTL. The rows stay, for a fetch that fails.
pub async fn invalidate_episode_cache(db: &SqlitePool, mal_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE episode_cache SET cached_at = '1970-01-01 00:00:00' WHERE mal_id = ?")
        .bind(mal_id)
        .execute(db)
        .await?;
    Ok(())
}

/// The episode list from `/anime/{id}/episodes`, walking pages.
///
/// `Err` means the first page failed (network, 5xx, rate limit,
/// cooldown) and must not be cached: the negative sentinel means "MAL
/// has no list", and writing it for a transient failure pins Kitsu for
/// seven days. A later page failing returns the short list with `false`:
/// serve it, don't cache it.
async fn fetch_from_jikan(mal_id: i64) -> Result<(HashMap<i32, EpisodeInfo>, bool), String> {
    if let Some(remaining) = jikan_cooldown_remaining() {
        return Err(format!(
            "{} {}s remaining)",
            COOLDOWN_ERROR_PREFIX,
            remaining.as_secs().max(1)
        ));
    }

    let mut episodes = HashMap::new();
    let mut complete = true;
    let client = &*HTTP_CLIENT;
    let mut page = 1;
    let api_base = std::env::var("JIKAN_API_BASE").unwrap_or_else(|_| JIKAN_API.to_string());

    loop {
        let url = format!(
            "{}/anime/{}/episodes?page={}",
            api_base.trim_end_matches('/'),
            mal_id,
            page
        );

        let body: JikanResponse = match get_json_with_retry(client, &url).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    "Jikan episode fetch failed for mal_id {} (page {}): {}",
                    mal_id,
                    page,
                    e
                );
                if page == 1 {
                    return Err(e);
                }
                complete = false;
                break;
            }
        };

        for (idx, ep) in body.data.iter().enumerate() {
            let aired = ep.aired.as_deref().unwrap_or("").to_string();
            // `get`, not `[..10]`: byte 10 may be inside a character.
            let aired_short = aired.get(..10).unwrap_or(&aired).to_string();

            let number = ep.episode_id.unwrap_or((page - 1) * 100 + idx as i32 + 1);
            let title = ep.title.clone().unwrap_or_default();

            episodes.insert(
                number,
                EpisodeInfo {
                    title,
                    aired: aired_short,
                },
            );
        }

        // `has_next_page` is unreliable (One Piece reports false on every
        // page): stop on a page short of 100 instead.
        if body.data.len() < 100 {
            break;
        }
        // An API that ignores `?page=` would repeat page 1 forever while
        // holding the metadata sweep's lock.
        if page >= MAX_EPISODE_PAGES {
            tracing::warn!(
                target: "ryokan::jikan",
                mal_id,
                "episode list still full at page {page}; stopping"
            );
            break;
        }

        page += 1;
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }

    Ok((episodes, complete))
}

fn build_description(synopsis: &Option<String>, background: &Option<String>) -> String {
    let combined = match (synopsis.as_deref(), background.as_deref()) {
        (Some(s), Some(b)) if !b.trim().is_empty() => format!("{}\n\n{}", s.trim(), b.trim()),
        (Some(s), _) => s.trim().to_string(),
        (_, Some(b)) => b.trim().to_string(),
        _ => String::new(),
    };

    sanitize_rich_description(&combined, false)
}

fn first_image_url(images: Option<&SearchImages>) -> String {
    images
        .and_then(|imgs| {
            imgs.webp
                .as_ref()
                .and_then(|set| set.large_image_url.clone().or(set.image_url.clone()))
        })
        .or_else(|| {
            images.and_then(|imgs| {
                imgs.jpg
                    .as_ref()
                    .and_then(|set| set.large_image_url.clone().or(set.image_url.clone()))
            })
        })
        .unwrap_or_default()
}

fn first_trailer_image_url(images: &TrailerImages) -> String {
    images
        .maximum_image_url
        .clone()
        .or(images.large_image_url.clone())
        .or(images.medium_image_url.clone())
        .or(images.image_url.clone())
        .unwrap_or_default()
}

fn parse_duration_minutes(duration: Option<&str>) -> Option<i32> {
    let raw = duration?.trim();
    let mut total = 0;
    let mut saw = false;

    for part in raw.split(',').map(str::trim) {
        if let Some(num) = part.strip_suffix(" hr") {
            if let Ok(hours) = num.trim().parse::<i32>() {
                total += hours * 60;
                saw = true;
            }
        } else if let Some(num) = part.strip_suffix(" hrs") {
            if let Ok(hours) = num.trim().parse::<i32>() {
                total += hours * 60;
                saw = true;
            }
        } else if let Some(num) = part.strip_suffix(" min")
            && let Ok(minutes) = num.trim().parse::<i32>()
        {
            total += minutes;
            saw = true;
        }
    }

    if saw { Some(total) } else { None }
}

fn estimate_next_airing(
    status: &Option<String>,
    aired_from: Option<&str>,
) -> Option<(Option<i32>, Option<i64>)> {
    let status = status.as_deref()?.to_ascii_lowercase();
    if !status.contains("currently") {
        return None;
    }

    let _ = aired_from;
    Some((None, None))
}

fn format_ten_point_score(score: f64) -> String {
    let rounded = (score * 100.0).round() / 100.0;
    let mut s = format!("{:.2}", rounded);
    while s.contains('.') && s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
    format!("{}/10", s)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── parse_jikan_error ────────────────────────────────────────

    #[test]
    fn parse_jikan_error_extracts_first_sentence_of_message_on_429() {
        let body = r#"{"status":429,"type":"RateLimitException","message":"You are being rate limited. See docs at https://docs.api.jikan.moe"}"#;
        let err = parse_jikan_error(reqwest::StatusCode::TOO_MANY_REQUESTS, body);
        assert!(err.starts_with("Jikan rate-limited"));
        assert!(err.contains("You are being rate limited"));
        assert!(!err.contains("https://"));
    }

    #[test]
    fn parse_jikan_error_includes_status_code_on_non_429() {
        let body = r#"{"status":404,"message":"Resource does not exist"}"#;
        let err = parse_jikan_error(reqwest::StatusCode::NOT_FOUND, body);
        assert!(err.contains("404"));
        assert!(err.contains("Resource does not exist"));
    }

    #[test]
    fn parse_jikan_error_falls_back_to_snippet_on_non_json_body() {
        // A CDN's HTML error page.
        let body = "<html><body>502 Bad Gateway</body></html>";
        let err = parse_jikan_error(reqwest::StatusCode::BAD_GATEWAY, body);
        assert!(err.contains("502"));
        assert!(err.contains("<html>") || err.contains("Bad Gateway"));
    }

    #[test]
    fn parse_jikan_error_caps_non_json_snippet_length() {
        let body = "x".repeat(500);
        let err = parse_jikan_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR, &body);
        assert!(
            err.len() < 200,
            "error should be capped; got {} bytes: {err}",
            err.len()
        );
    }

    // ─── is_rate_limited ──────────────────────────────────────────

    #[test]
    fn is_rate_limited_true_on_429_status() {
        assert!(is_rate_limited(reqwest::StatusCode::TOO_MANY_REQUESTS, ""));
    }

    #[test]
    fn is_rate_limited_false_on_other_statuses() {
        assert!(!is_rate_limited(reqwest::StatusCode::OK, ""));
        assert!(!is_rate_limited(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            ""
        ));
        assert!(!is_rate_limited(reqwest::StatusCode::NOT_FOUND, ""));
    }

    // ─── parse_air_year ───────────────────────────────────────────

    #[test]
    fn parse_air_year_extracts_year_from_iso_date() {
        assert_eq!(
            parse_air_year(Some("2024-03-15T00:00:00+00:00")),
            Some(2024)
        );
    }

    #[test]
    fn parse_air_year_returns_none_on_missing_input() {
        assert_eq!(parse_air_year(None), None);
    }

    #[test]
    fn parse_air_year_returns_none_on_malformed_input() {
        assert_eq!(parse_air_year(Some("not-a-date")), None);
        assert_eq!(parse_air_year(Some("")), None);
    }

    // ─── score_class ──────────────────────────────────────────────

    #[test]
    fn score_class_maps_ten_point_scale_to_color_tiers() {
        // Ten-point bands: 9+ purple, 7..9 green, >5..7 yellow, else red.
        assert_eq!(score_class(Some(9), true), "tag-score-purple");
        assert_eq!(score_class(Some(8), true), "tag-score-green");
        assert_eq!(score_class(Some(6), true), "tag-score-yellow");
        assert_eq!(score_class(Some(5), true), "tag-score-red");
    }

    #[test]
    fn score_class_maps_percentage_scale_to_color_tiers() {
        // Hundred-point bands: 85+ purple, 75..85 green, >65..75 yellow, else red.
        assert_eq!(score_class(Some(90), false), "tag-score-purple");
        assert_eq!(score_class(Some(80), false), "tag-score-green");
        assert_eq!(score_class(Some(70), false), "tag-score-yellow");
        assert_eq!(score_class(Some(50), false), "tag-score-red");
    }

    #[test]
    fn score_class_none_is_red_on_both_scales() {
        // Unrated is a caution, not neutral.
        assert_eq!(score_class(None, true), "tag-score-red");
        assert_eq!(score_class(None, false), "tag-score-red");
    }

    // ─── prettify_label / normalize_enum_label ────────────────────

    #[test]
    fn prettify_label_uppercases_and_unsnakes() {
        assert_eq!(prettify_label("currently_airing"), "CURRENTLY AIRING");
    }

    #[test]
    fn normalize_enum_label_handles_empty_input() {
        let (enum_value, display) = normalize_enum_label(None);
        assert_eq!(enum_value, "");
        assert_eq!(display, "");
    }

    #[test]
    fn normalize_enum_label_produces_stable_enum_and_human_display() {
        let (enum_value, display) = normalize_enum_label(Some("Currently Airing".into()));
        assert_eq!(enum_value, "CURRENTLY_AIRING");
        assert_eq!(display, "CURRENTLY AIRING");
    }

    // ─── non_empty ────────────────────────────────────────────────

    #[test]
    fn non_empty_returns_primary_when_present() {
        assert_eq!(non_empty("primary", "fallback"), "primary");
    }

    #[test]
    fn non_empty_returns_fallback_when_primary_empty() {
        assert_eq!(non_empty("", "fallback"), "fallback");
    }

    // ─── parse_duration_minutes ───────────────────────────────────

    #[test]
    fn parse_duration_minutes_handles_hr_min_combinations() {
        // Jikan writes "1 hr, 30 min"; without the comma it doesn't
        // parse.
        assert_eq!(parse_duration_minutes(Some("1 hr, 30 min")), Some(90));
        assert_eq!(parse_duration_minutes(Some("24 min")), Some(24));
        assert_eq!(parse_duration_minutes(Some("1 hr")), Some(60));
        assert_eq!(parse_duration_minutes(Some("2 hrs")), Some(120));
    }

    #[test]
    fn parse_duration_minutes_returns_none_on_unrecognized_format() {
        // None, not Some(0).
        assert_eq!(parse_duration_minutes(Some("Unknown")), None);
        assert_eq!(parse_duration_minutes(None), None);
        assert_eq!(parse_duration_minutes(Some("")), None);
    }

    // ─── first_image_url ──────────────────────────────────────────

    #[test]
    fn first_image_url_prefers_webp_large_over_webp_image() {
        let images = SearchImages {
            jpg: None,
            webp: Some(ImageSet {
                large_image_url: Some("https://cdn.example.com/large.webp".into()),
                image_url: Some("https://cdn.example.com/medium.webp".into()),
            }),
        };
        assert_eq!(
            first_image_url(Some(&images)),
            "https://cdn.example.com/large.webp"
        );
    }

    #[test]
    fn first_image_url_falls_back_from_webp_to_jpg_large() {
        let images = SearchImages {
            jpg: Some(ImageSet {
                large_image_url: Some("https://cdn.example.com/art.jpg".into()),
                image_url: None,
            }),
            webp: None,
        };
        assert_eq!(
            first_image_url(Some(&images)),
            "https://cdn.example.com/art.jpg"
        );
    }

    #[test]
    fn first_image_url_returns_empty_string_when_no_urls_present() {
        let images = SearchImages {
            jpg: Some(ImageSet {
                large_image_url: None,
                image_url: None,
            }),
            webp: None,
        };
        assert_eq!(first_image_url(Some(&images)), "");
        assert_eq!(first_image_url(None), "");
    }

    // ─── format_ten_point_score ───────────────────────────────────

    #[test]
    fn format_ten_point_score_trims_trailing_zeros() {
        assert_eq!(format_ten_point_score(8.5), "8.5/10");
        assert_eq!(format_ten_point_score(9.0), "9/10");
        assert_eq!(format_ten_point_score(7.50), "7.5/10");
    }

    #[test]
    fn format_ten_point_score_rounds_to_two_decimal_places() {
        assert_eq!(format_ten_point_score(8.456), "8.46/10");
        assert_eq!(format_ten_point_score(8.444), "8.44/10");
    }

    // ─── build_description ────────────────────────────────────────

    #[test]
    fn build_description_joins_synopsis_and_background_with_blank_line() {
        let s = Some("The story of a girl.".to_string());
        let b = Some("Based on the novel by X.".to_string());
        let result = build_description(&s, &b);
        assert!(result.contains("The story of a girl."));
        assert!(result.contains("Based on the novel by X."));
    }

    #[test]
    fn build_description_omits_background_when_empty_or_whitespace() {
        let s = Some("synopsis only".to_string());
        let b = Some("   ".to_string());
        assert_eq!(build_description(&s, &b), "synopsis only");
    }

    #[test]
    fn build_description_returns_empty_when_both_missing() {
        assert_eq!(build_description(&None, &None), "");
    }

    // ─── estimate_next_airing ─────────────────────────────────────

    #[test]
    fn estimate_next_airing_fires_only_for_currently_airing_status() {
        assert!(estimate_next_airing(&Some("Currently Airing".into()), None).is_some());
        assert!(estimate_next_airing(&Some("Finished Airing".into()), None).is_none());
        assert!(estimate_next_airing(&None, None).is_none());
    }

    #[test]
    fn is_adult_rating_only_flags_rx() {
        assert!(is_adult_rating(Some("Rx - Hentai")));
        assert!(is_adult_rating(Some("  Rx - Hentai")));
        assert!(!is_adult_rating(Some("R+ - Mild Nudity")));
        assert!(!is_adult_rating(Some("R - 17+ (violence & profanity)")));
        assert!(!is_adult_rating(Some("PG-13 - Teens 13 or older")));
        assert!(!is_adult_rating(None));
    }
}
