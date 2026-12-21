//! MyAnimeList calls the watch-list sync needs: the list fetch and the
//! access-token refresh. The link flow's own MAL calls are in
//! `handlers::oauth`.

use std::sync::LazyLock;
use std::time::Duration;

use crate::services::http_body::CappedBody;
use serde::Deserialize;

/// MAL public client ID (App Type `other`). Duplicates `handlers::oauth`'s
/// so the sync path doesn't depend on a handler; change both together.
const MAL_CLIENT_ID: &str = "5205ccde38839a4afc6b03bbecfaa9c7";

/// Pause between list pages, for politeness.
const MAL_REQUEST_DELAY: Duration = Duration::from_secs(1);

/// The documented maximum. MAL may return fewer per page; `paging.next`
/// covers the rest.
const MAL_PAGE_SIZE: u32 = 1000;

/// Most list pages followed (200,000 entries). Past it the drain is an
/// error, not a short list: external sync reads a missing entry as a
/// removal, so returning what was fetched so far would act on it.
const MAX_LIST_PAGES: usize = 200;

static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("Ryokan/0.1")
        .build()
        .expect("MAL reqwest client build")
});

/// Token-endpoint response.
#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    /// Seconds until expiry (MAL issues 30-day access tokens).
    pub expires_in: i64,
}

/// One MAL watch-list entry, reduced to the fields the sync merges.
#[derive(Debug, Clone)]
pub struct MalAnimeListEntry {
    /// MAL media id, resolved to an AniList id at merge time.
    pub media_id: i64,
    /// `watching`, `completed`, `on_hold`, `dropped` or `plan_to_watch`.
    pub status: String,
    /// `num_episodes_watched`.
    pub progress: i64,
    /// 0 to 10, whole numbers on MAL; `f64` to match the AniList entry.
    pub score: f64,
    /// Unix seconds, 0 when unknown. The sync's delta filter reads it.
    pub updated_at: i64,
}

/// Lets the sync task tell a 401 apart without parsing the message.
#[derive(Debug)]
pub enum MalFetchError {
    /// The access token is dead: refresh, store the new tokens, retry once.
    Unauthorized,
    /// Anything else (throttled, malformed, transport).
    Other(String),
}

impl std::fmt::Display for MalFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => write!(f, "MAL rejected the access token (401)"),
            Self::Other(msg) => write!(f, "MAL fetch failed: {msg}"),
        }
    }
}

/// Drain `/v2/users/@me/animelist` through `paging.next`, pausing
/// [`MAL_REQUEST_DELAY`] between pages. A 401 on any page returns
/// `Unauthorized` at once; the caller refreshes and calls again.
pub async fn fetch_animelist(token: &str) -> Result<Vec<MalAnimeListEntry>, MalFetchError> {
    let mut next_url: Option<String> = Some(format!(
        "https://api.myanimelist.net/v2/users/@me/animelist?fields=list_status&limit={MAL_PAGE_SIZE}&nsfw=true"
    ));
    let mut out: Vec<MalAnimeListEntry> = Vec::new();
    let mut first_page = true;
    let mut pages = 0usize;

    while let Some(url) = next_url.take() {
        pages += 1;
        if pages > MAX_LIST_PAGES {
            return Err(MalFetchError::Other(format!(
                "MAL list still had a next page after {MAX_LIST_PAGES} pages; refusing a partial list"
            )));
        }
        if !first_page {
            tokio::time::sleep(MAL_REQUEST_DELAY).await;
        }
        first_page = false;

        let resp = HTTP_CLIENT
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .header(reqwest::header::USER_AGENT, "Ryokan/0.1")
            .send()
            .await
            .map_err(|e| MalFetchError::Other(format!("HTTP error: {e}")))?;

        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(MalFetchError::Unauthorized);
        }
        if !status.is_success() {
            let body = resp.text_capped().await.unwrap_or_default();
            return Err(MalFetchError::Other(format!(
                "status {status}: {}",
                excerpt(&body)
            )));
        }

        let body: serde_json::Value = resp
            .json_capped()
            .await
            .map_err(|e| MalFetchError::Other(format!("response parse: {e}")))?;

        let data = body
            .get("data")
            .and_then(|v| v.as_array())
            .ok_or_else(|| MalFetchError::Other("response missing `data` array".into()))?;

        for entry in data {
            let Some(node) = entry.get("node") else {
                continue;
            };
            let Some(media_id) = node.get("id").and_then(|v| v.as_i64()) else {
                continue;
            };
            let list_status = entry.get("list_status");
            let status = list_status
                .and_then(|s| s.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let progress = list_status
                .and_then(|s| s.get("num_episodes_watched"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let score = list_status
                .and_then(|s| s.get("score"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let updated_at = list_status
                .and_then(|s| s.get("updated_at"))
                .and_then(|v| v.as_str())
                .and_then(parse_rfc3339_to_unix)
                .unwrap_or(0);

            out.push(MalAnimeListEntry {
                media_id,
                status,
                progress,
                score,
                updated_at,
            });
        }

        // The bearer token goes with the next request, so follow
        // `paging.next` only to MAL's API host; anything else ends the walk.
        next_url = body
            .pointer("/paging/next")
            .and_then(|v| v.as_str())
            .filter(|s| paging_url_is_trusted(s))
            .map(|s| s.to_string());
    }

    Ok(out)
}

/// True when `url` is `https` on `api.myanimelist.net`.
fn paging_url_is_trusted(url: &str) -> bool {
    match reqwest::Url::parse(url) {
        Ok(u) => u.scheme() == "https" && u.host_str() == Some("api.myanimelist.net"),
        Err(_) => false,
    }
}

/// Exchange a refresh token for new tokens. MAL rotates the refresh token
/// on every call, so the caller must store both new values.
pub async fn refresh_access_token(refresh_token: &str) -> Result<TokenResponse, String> {
    let resp = HTTP_CLIENT
        .post("https://myanimelist.net/v1/oauth2/token")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header(reqwest::header::USER_AGENT, "Ryokan/0.1")
        .form(&[
            ("client_id", MAL_CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|e| format!("MAL refresh HTTP error: {e}"))?;

    let status = resp.status();
    let body = resp
        .text_capped()
        .await
        .map_err(|e| format!("MAL refresh response read failed: {e}"))?;

    if !status.is_success() {
        // A 400 `invalid_grant` means the refresh token is dead (revoked
        // or past its year): the user has to link again.
        return Err(format!("MAL refresh returned {status}: {}", excerpt(&body)));
    }

    serde_json::from_str::<TokenResponse>(&body).map_err(|e| {
        format!(
            "MAL refresh response parse failed: {e} (body: {})",
            excerpt(&body)
        )
    })
}

/// The first 240 characters of a body, for log lines (error pages can
/// be HTML). Counts chars, not bytes, so a multi-byte character at the
/// cut can't panic.
fn excerpt(s: &str) -> String {
    const MAX_CHARS: usize = 240;
    let mut iter = s.chars();
    let prefix: String = iter.by_ref().take(MAX_CHARS).collect();
    if iter.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}

/// Unix seconds from MAL's `YYYY-MM-DDTHH:MM:SS` plus `Z` or `±HH:MM`.
fn parse_rfc3339_to_unix(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let parse = |range: std::ops::Range<usize>| -> Option<i64> {
        std::str::from_utf8(&bytes[range])
            .ok()
            .and_then(|s| s.parse().ok())
    };
    let year: i64 = parse(0..4)?;
    let month: i64 = parse(5..7)?;
    let day: i64 = parse(8..10)?;
    let hour: i64 = parse(11..13)?;
    let minute: i64 = parse(14..16)?;
    let second: i64 = parse(17..19)?;

    let mut offset_secs: i64 = 0;
    if bytes.len() > 19 {
        let tz = &s[19..];
        if tz != "Z" && tz != "+00:00" && !tz.is_empty() {
            let sign: i64 = if tz.starts_with('-') { -1 } else { 1 };
            let tz = tz.trim_start_matches(['+', '-']);
            let parts: Vec<&str> = tz.split(':').collect();
            if parts.len() == 2 {
                let h: i64 = parts[0].parse().ok()?;
                let m: i64 = parts[1].parse().ok()?;
                offset_secs = sign * (h * 3600 + m * 60);
            }
        }
    }

    // Days since 1970-01-01 by Howard Hinnant's days-from-civil formula.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146097 + doe - 719468;

    let utc_seconds = days_since_epoch * 86400 + hour * 3600 + minute * 60 + second;
    Some(utc_seconds - offset_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rfc3339_utc_z() {
        // MAL sends both `Z` and `+00:00` for UTC.
        let z = parse_rfc3339_to_unix("2026-04-25T18:32:11Z").unwrap();
        let plus = parse_rfc3339_to_unix("2026-04-25T18:32:11+00:00").unwrap();
        assert_eq!(z, plus);
        assert_eq!(z, 1777141931);
    }

    #[test]
    fn parse_rfc3339_with_positive_offset() {
        let plus_9 = parse_rfc3339_to_unix("2026-04-25T18:32:11+09:00").unwrap();
        let utc = parse_rfc3339_to_unix("2026-04-25T09:32:11Z").unwrap();
        assert_eq!(plus_9, utc);
    }

    #[test]
    fn parse_rfc3339_with_negative_offset() {
        let minus_5 = parse_rfc3339_to_unix("2026-04-25T18:32:11-05:00").unwrap();
        let utc = parse_rfc3339_to_unix("2026-04-25T23:32:11Z").unwrap();
        assert_eq!(minus_5, utc);
    }

    #[test]
    fn parse_rfc3339_returns_none_on_garbage() {
        assert!(parse_rfc3339_to_unix("").is_none());
        assert!(parse_rfc3339_to_unix("not a date").is_none());
        assert!(parse_rfc3339_to_unix("2026-04").is_none());
        assert!(parse_rfc3339_to_unix("2026/04/25T18:32:11Z").is_none());
    }

    #[test]
    fn parse_rfc3339_handles_leap_day() {
        assert_eq!(
            parse_rfc3339_to_unix("2024-02-29T12:00:00Z").unwrap(),
            1709208000
        );
    }

    #[test]
    fn excerpt_caps_long_strings() {
        let big = "x".repeat(500);
        let short = excerpt(&big);
        // 240 ASCII bytes plus the 3-byte ellipsis.
        assert_eq!(short.len(), 243);
        assert!(short.ends_with('…'));
    }

    #[test]
    fn excerpt_passes_short_strings_through() {
        assert_eq!(excerpt("ok"), "ok");
        assert_eq!(excerpt(""), "");
    }

    #[test]
    fn excerpt_does_not_panic_on_multibyte_boundary() {
        // Byte 240 falls inside a multi-byte character.
        let mut s = "x".repeat(240);
        s.push('日');
        s.push('本');
        let got = excerpt(&s);
        assert!(got.ends_with('…'), "long input must be ellipsized");
        assert!(got.starts_with(&"x".repeat(240)));
    }

    #[test]
    fn paging_url_is_trusted_accepts_canonical_mal_api_host() {
        assert!(paging_url_is_trusted(
            "https://api.myanimelist.net/v2/users/@me/animelist?offset=300"
        ));
    }

    #[test]
    fn paging_url_is_trusted_rejects_foreign_hosts() {
        assert!(!paging_url_is_trusted("https://attacker.example/page"));
        assert!(!paging_url_is_trusted("https://myanimelist.net/page"));
        assert!(!paging_url_is_trusted("https://forum.myanimelist.net/x"));
    }

    #[test]
    fn paging_url_is_trusted_rejects_non_https_scheme() {
        assert!(!paging_url_is_trusted(
            "http://api.myanimelist.net/v2/users/@me/animelist"
        ));
    }

    #[test]
    fn paging_url_is_trusted_rejects_unparseable() {
        assert!(!paging_url_is_trusted("not a url"));
        assert!(!paging_url_is_trusted(""));
    }

    #[test]
    fn excerpt_under_cap_with_multibyte_passes_through_unchanged() {
        // 300 bytes but 100 chars: under the cap.
        let s: String = std::iter::repeat_n('日', 100).collect();
        let got = excerpt(&s);
        assert_eq!(got, s);
        assert!(!got.ends_with('…'));
    }
}
