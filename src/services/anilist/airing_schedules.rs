//! `Page.airingSchedules` batch fetcher: the air dates of many AniList
//! entries in one paged query. AniList allows this query about 30 a
//! minute, so only `services::airing_refresh` calls it and stores the
//! result; calendar requests never reach AniList.

use std::sync::LazyLock;

use serde_json::json;

use super::rate_limit::{
    ANILIST_COOLDOWN_DEFAULT, extract_graphql_error, record_rate_limit_headers,
    set_anilist_cooldown, throttle_before_anilist_request,
};
use super::{HTTP_CLIENT, anilist_post, compact_gql};
use crate::services::http_body::CappedBody;

/// One row of `Page.airingSchedules`.
#[derive(Debug, Clone)]
pub struct AiringSchedule {
    pub episode: i32,
    pub airing_at: i64,
    pub media_id: i32,
    /// Episode runtime in minutes, from `Media.duration` (the same for
    /// every episode of a series). `None` when AniList has none.
    pub duration_minutes: Option<i32>,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
}

const PER_PAGE: usize = 50;

/// Every airing of `ids` with `airingAt` strictly between `from` and `to`
/// (Unix seconds), all pages of it. No request for empty `ids`. The
/// caller filters out negative (MAL-fallback) ids.
pub async fn fetch_airing_schedules(
    ids: &[i32],
    from: i64,
    to: i64,
) -> Result<Vec<AiringSchedule>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut out: Vec<AiringSchedule> = Vec::new();
    let mut page = 1;
    loop {
        let (mut chunk, has_next) = fetch_page(ids, from, to, page).await?;
        out.append(&mut chunk);
        if !has_next {
            break;
        }
        page += 1;
        // 2,500 airings is far past any real window. Past it, assume a
        // runaway `hasNextPage` and stop before it spends the budget.
        if page > 50 {
            return Err(
                "AniList airingSchedules pagination exceeded 50 pages — aborting".to_string(),
            );
        }
    }
    Ok(out)
}

pub(super) static QUERY: LazyLock<String> = LazyLock::new(|| {
    compact_gql(
        r#"
        query ($ids: [Int], $from: Int, $to: Int, $page: Int, $perPage: Int) {
          Page(page: $page, perPage: $perPage) {
            pageInfo { hasNextPage }
            airingSchedules(mediaId_in: $ids, airingAt_greater: $from, airingAt_lesser: $to, sort: TIME) {
              episode
              airingAt
              mediaId
              media {
                duration
                title { romaji english native }
              }
            }
          }
        }
    "#,
    )
});

async fn fetch_page(
    ids: &[i32],
    from: i64,
    to: i64,
    page: i32,
) -> Result<(Vec<AiringSchedule>, bool), String> {
    let gql = json!({
        "query": &*QUERY,
        "variables": {
            "ids": ids,
            "from": from,
            "to": to,
            "page": page,
            "perPage": PER_PAGE,
        },
    });

    throttle_before_anilist_request().await;
    let resp = match anilist_post(&HTTP_CLIENT).json(&gql).send().await {
        Ok(r) => r,
        Err(e) => {
            return Err(format!(
                "AniList unavailable: airingSchedules request failed: {e}"
            ));
        }
    };

    let status = resp.status();
    record_rate_limit_headers(resp.headers());

    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        let retry_after_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        set_anilist_cooldown(retry_after_secs, ANILIST_COOLDOWN_DEFAULT);
        return Err(if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            format!(
                "AniList rate-limited (airingSchedules){}",
                retry_after_secs
                    .map(|r| format!(" — retry in {r}s"))
                    .unwrap_or_default()
            )
        } else {
            format!("AniList unavailable: airingSchedules HTTP {status}")
        });
    }

    let body_text = resp
        .text_capped()
        .await
        .map_err(|e| format!("AniList unavailable: read body: {e}"))?;
    let body: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
        format!(
            "AniList unavailable: parse JSON ({}): {}",
            e,
            body_text.chars().take(200).collect::<String>()
        )
    })?;

    if !status.is_success() {
        // A 4xx: unavailable, with no cooldown (cause unknown).
        let msg = extract_graphql_error(&body).unwrap_or_else(|| body.to_string());
        return Err(format!(
            "AniList unavailable: airingSchedules HTTP {status}: {msg}"
        ));
    }
    if let Some(msg) = extract_graphql_error(&body) {
        return Err(format!(
            "AniList unavailable: airingSchedules GraphQL error: {msg}"
        ));
    }

    let page_obj = &body["data"]["Page"];
    let has_next = page_obj["pageInfo"]["hasNextPage"]
        .as_bool()
        .unwrap_or(false);
    let arr = match page_obj["airingSchedules"].as_array() {
        Some(a) => a,
        None => {
            // An error, not an empty page: the refresh removes slots a
            // whole answer no longer lists, so a cut-short answer would
            // drop every slot from here on.
            return Err(
                "AniList unavailable: Page.airingSchedules missing in the response".to_string(),
            );
        }
    };

    let mut out: Vec<AiringSchedule> = Vec::with_capacity(arr.len());
    for item in arr {
        let episode = item["episode"].as_i64().unwrap_or(0) as i32;
        let airing_at = item["airingAt"].as_i64().unwrap_or(0);
        let media_id = item["mediaId"].as_i64().unwrap_or(0) as i32;
        if episode <= 0 || airing_at <= 0 || media_id <= 0 {
            // A partial row is unusable.
            continue;
        }
        let duration_minutes = item["media"]["duration"].as_i64().map(|d| d as i32);
        let title = &item["media"]["title"];
        let title_romaji = title["romaji"].as_str().unwrap_or("").to_string();
        let title_english = title["english"].as_str().unwrap_or("").to_string();
        let title_native = title["native"].as_str().unwrap_or("").to_string();
        out.push(AiringSchedule {
            episode,
            airing_at,
            media_id,
            duration_minutes,
            title_romaji,
            title_english,
            title_native,
        });
    }
    Ok((out, has_next))
}
