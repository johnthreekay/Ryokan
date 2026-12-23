//! AniList rate-limit pacing and cooldown: the process-wide throttle state
//! (burst spacing, window reset, cooldown-until, the header snapshot) and the
//! pure helpers that decide when to sleep and for how long.
//!
//! `throttle_before_anilist_request` is the pacing strategy;
//! `classify_anilist_failure` is the failure taxonomy (throttle, unavailable,
//! not found) the MAL fallback keys on.

use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::process_wide::ProcessWide;

/// Cooldown after a 429/5xx when AniList sends no `Retry-After` (which is
/// otherwise used, capped at `ANILIST_COOLDOWN_MAX`).
pub(super) const ANILIST_COOLDOWN_DEFAULT: Duration = Duration::from_secs(60);
const ANILIST_COOLDOWN_MAX: Duration = Duration::from_secs(300);

/// Added to every cooldown and window wait. Waiting exactly what AniList
/// hands back lands the next request on the window boundary and trips a fresh
/// 429. 2s clears it.
const COOLDOWN_SAFETY_MARGIN: Duration = Duration::from_secs(2);

/// At or below this `X-RateLimit-Remaining`, wait for the window reset
/// instead of only spacing requests. Low, so pacing slows only near the cap.
const REMAINING_HEADROOM_THRESHOLD: u32 = 3;

/// Requests per minute to pace against: the fallback before any header is
/// seen, and a hard ceiling on whatever `X-RateLimit-Limit` says.
///
/// Deliberate: during degraded operation AniList keeps sending `Limit: 90`
/// while enforcing its documented 30/min, so trusting the header ate a 429
/// every 30 to 60 seconds through a sweep. `Remaining` and `Reset` are still
/// trusted, since they describe the current window, not its size.
const ANILIST_LIMIT_FALLBACK: u32 = 30;

/// The latest response's rate-limit headers.
#[derive(Clone, Copy)]
struct RateLimitState {
    /// `X-RateLimit-Limit`.
    limit: u32,
    /// `X-RateLimit-Remaining`.
    remaining: u32,
    /// `X-RateLimit-Reset` moved onto the monotonic clock. AniList normally
    /// sends it only on a 429.
    reset_at: Option<Instant>,
}

static RATE_LIMIT_STATE: ProcessWide<StdMutex<Option<RateLimitState>>> =
    ProcessWide::new(|| StdMutex::new(None));

/// When the last AniList request went out, for the minimum spacing that
/// keeps a relation walk under AniList's burst limiter (documented, but not in
/// the headers).
static LAST_AL_REQUEST: ProcessWide<StdMutex<Option<Instant>>> =
    ProcessWide::new(|| StdMutex::new(None));

/// AniList is in cooldown until this instant. Checked before every request so
/// a throttled AniList costs no round trip.
static ANILIST_COOLDOWN_UNTIL: ProcessWide<StdMutex<Option<Instant>>> =
    ProcessWide::new(|| StdMutex::new(None));

/// This process's AniList requests in the last 60 seconds, reported on a 429.
/// A count well under the cap means something else on the same IP (an
/// anilist.co tab, a second instance) spent the budget.
static RECENT_AL_REQUESTS: ProcessWide<StdMutex<std::collections::VecDeque<Instant>>> =
    ProcessWide::new(|| StdMutex::new(std::collections::VecDeque::new()));

/// Bound on `RECENT_AL_REQUESTS` against a runaway loop. Pacing keeps the
/// 60s window far below it.
const RECENT_AL_REQUESTS_MAX_LEN: usize = 256;

/// Minimum spacing for a per-minute limit: 60s / limit plus 10% against clock
/// noise, at least 100ms. 2s for a limit of 0.
fn min_inter_request(limit: u32) -> Duration {
    if limit == 0 {
        return Duration::from_secs(2);
    }
    Duration::from_millis((66_000 / limit as u64).max(100))
}

/// Record the rate-limit headers of an AniList response, success or error. A
/// header that is absent keeps the previous value.
pub(super) fn record_rate_limit_headers(headers: &reqwest::header::HeaderMap) {
    let parse = |name: &str| -> Option<u64> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
    };

    let limit = parse("x-ratelimit-limit").map(|v| v as u32);
    let remaining = parse("x-ratelimit-remaining").map(|v| v as u32);
    let reset_unix = parse("x-ratelimit-reset");

    if limit.is_none() && remaining.is_none() && reset_unix.is_none() {
        return;
    }

    let reset_at = reset_unix.and_then(|reset| {
        let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        if reset > now_unix {
            // Windows are a minute long. Clamped and `checked_add`, since a
            // header of u64::MAX overflows `Instant` and panics.
            let secs = (reset - now_unix).min(3600);
            Instant::now().checked_add(Duration::from_secs(secs))
        } else {
            None
        }
    });

    if let Ok(mut guard) = RATE_LIMIT_STATE.lock() {
        let prev = *guard;
        *guard = Some(RateLimitState {
            limit: limit
                .or(prev.map(|s| s.limit))
                .unwrap_or(ANILIST_LIMIT_FALLBACK),
            remaining: remaining.or(prev.map(|s| s.remaining)).unwrap_or(0),
            reset_at: reset_at.or(prev.and_then(|s| s.reset_at)),
        });
    }
}

/// How long to sleep before the next AniList request.
///
/// - Window flip: with `remaining <= REMAINING_HEADROOM_THRESHOLD` and a
///   future `reset_at`, wait for the reset (never less than the burst guard).
/// - Burst guard: otherwise keep `min_inter_request` since the last request.
fn decide_wait(
    state: Option<RateLimitState>,
    last_request: Option<Instant>,
    now: Instant,
) -> Duration {
    // Clamped on purpose: see `ANILIST_LIMIT_FALLBACK`.
    let limit = state
        .map(|s| s.limit)
        .unwrap_or(ANILIST_LIMIT_FALLBACK)
        .min(ANILIST_LIMIT_FALLBACK);
    let min_spacing = min_inter_request(limit);

    let burst_wait = match last_request {
        Some(last) => {
            let elapsed = now.saturating_duration_since(last);
            min_spacing.saturating_sub(elapsed)
        }
        None => Duration::ZERO,
    };

    if let Some(s) = state
        && s.remaining <= REMAINING_HEADROOM_THRESHOLD
        && let Some(reset_at) = s.reset_at
        && reset_at > now
    {
        // The reset is whole seconds, truncated when recorded, so a reset
        // 0.4s away can read as 0s. A 1s margin is eaten by that and trips a
        // 429. Use the cooldown path's margin.
        let window_wait = reset_at.saturating_duration_since(now) + COOLDOWN_SAFETY_MARGIN;
        return window_wait.max(burst_wait);
    }

    burst_wait
}

/// Pace the next AniList request inside the window and burst limits. A
/// relation walk fired unpaced trips the burst limiter even under the
/// per-minute limit, and costs a minute of cooldown.
pub(super) async fn throttle_before_anilist_request() {
    // A test's mock server has no limit to keep to.
    #[cfg(any(test, feature = "test-support"))]
    if cfg!(test) || super::anilist_api_base() != super::ANILIST_API_DEFAULT {
        record_recent_al_request(Instant::now());
        return;
    }
    wait_for_turn().await;
}

async fn wait_for_turn() {
    // One caller at a time through decide / sleep / stamp. Otherwise
    // concurrent callers read the same `LAST_AL_REQUEST`, compute the same
    // wait and fire together: the burst this exists to prevent.
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = TURN.lock().await;

    let snap = RATE_LIMIT_STATE.lock().ok().and_then(|g| *g);
    let last = LAST_AL_REQUEST.lock().ok().and_then(|g| *g);
    let wait = decide_wait(snap, last, Instant::now());

    if !wait.is_zero() {
        // Log only the headroom wait. Burst-guard waits are sub-second.
        if let Some(s) = snap
            && s.remaining <= REMAINING_HEADROOM_THRESHOLD
            && wait > Duration::from_secs(1)
        {
            tracing::info!(
                target: "ryokan::anilist",
                remaining = s.remaining,
                wait_secs = wait.as_secs(),
                "AniList rate-limit headroom low; pausing until window resets"
            );
        }
        tokio::time::sleep(wait).await;
    }

    let now = Instant::now();
    if let Ok(mut guard) = LAST_AL_REQUEST.lock() {
        *guard = Some(now);
    }
    record_recent_al_request(now);
}

/// Append `at` to `RECENT_AL_REQUESTS`, pruning entries older than 60s.
fn record_recent_al_request(at: Instant) {
    if let Ok(mut guard) = RECENT_AL_REQUESTS.lock() {
        let cutoff = at.checked_sub(Duration::from_secs(60));
        if let Some(cutoff) = cutoff {
            while matches!(guard.front(), Some(t) if *t < cutoff) {
                guard.pop_front();
            }
        }
        while guard.len() >= RECENT_AL_REQUESTS_MAX_LEN {
            guard.pop_front();
        }
        guard.push_back(at);
    }
}

/// AniList requests this process sent in the last 60 seconds, to tell
/// "Ryokan over-fired" from "something else spent the budget" on a 429.
pub fn recent_al_request_count_60s() -> usize {
    let now = Instant::now();
    let cutoff = match now.checked_sub(Duration::from_secs(60)) {
        Some(c) => c,
        None => return 0,
    };
    if let Ok(guard) = RECENT_AL_REQUESTS.lock() {
        guard.iter().filter(|t| **t >= cutoff).count()
    } else {
        0
    }
}

/// Cooldown for a 429: `X-RateLimit-Reset` (the most precise), else
/// `Retry-After`, else `default_dur`. Capped and padded like
/// `compute_cooldown_duration`.
pub(super) fn cooldown_from_headers(
    headers: &reqwest::header::HeaderMap,
    default_dur: Duration,
) -> Duration {
    let parse_u64 = |name: &str| -> Option<u64> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
    };

    if let Some(reset_unix) = parse_u64("x-ratelimit-reset") {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if reset_unix > now_unix {
            let raw = Duration::from_secs(reset_unix - now_unix).min(ANILIST_COOLDOWN_MAX);
            return raw + COOLDOWN_SAFETY_MARGIN;
        }
    }

    let retry_after = parse_u64("retry-after");
    compute_cooldown_duration(retry_after, default_dur)
}

pub fn anilist_cooldown_active() -> bool {
    anilist_cooldown_left().is_some()
}

/// How long the cooldown still lasts. `None` when there is none.
pub fn anilist_cooldown_left() -> Option<Duration> {
    let until = (*ANILIST_COOLDOWN_UNTIL.lock().ok()?)?;
    let left = until.saturating_duration_since(Instant::now());
    (!left.is_zero()).then_some(left)
}

/// Whether an AniList error means throttled: the caller defers and retries
/// rather than falling back to MAL. Matches the `AniList rate-limited` tag and
/// the cooldown short-circuit's `cooldown active`. Deliberately not 5xx, a
/// non-Cloudflare 403 or a parse error: those mean AniList is down, and MAL
/// stands in.
pub fn is_rate_limit_error(err: &str) -> bool {
    err.contains("AniList rate-limited") || err.contains("cooldown active")
}

/// Why an AniList request failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AniListFailureKind {
    /// Throttle: 429, Cloudflare challenge, or GraphQL-level "too many
    /// requests". Caller should defer-and-retry; do not substitute MAL.
    RateLimited,
    /// AniList is unhealthy: 5xx, unparseable body, or a 403 that isn't a
    /// Cloudflare page. Caller may fall back to MAL.
    Unavailable,
    /// AL responded successfully but the requested entity doesn't exist.
    NotFound,
}

/// Classify a failed AniList response by status and body (a 403 alone is
/// ambiguous). The error string starts with the tag downstream code matches
/// on: `AniList rate-limited`, `AniList unavailable` or `AniList not found`.
pub(super) fn classify_anilist_failure(
    status: reqwest::StatusCode,
    body_text: &str,
) -> (AniListFailureKind, String) {
    let parsed: Option<serde_json::Value> = serde_json::from_str(body_text).ok();
    let gql_msg = parsed.as_ref().and_then(extract_graphql_error);

    // A Cloudflare challenge page, under any status, is a throttle.
    let lower = body_text.to_ascii_lowercase();
    let is_cloudflare = lower.contains("cf-ray")
        || lower.contains("just a moment")
        || lower.contains("attention required")
        || (lower.contains("cloudflare") && lower.contains("<html"));
    if is_cloudflare {
        return (
            AniListFailureKind::RateLimited,
            format!(
                "AniList rate-limited: Cloudflare challenge (HTTP {})",
                status
            ),
        );
    }

    // GraphQL-level throttle hint, regardless of status.
    if let Some(msg) = &gql_msg {
        let lower = msg.to_ascii_lowercase();
        if lower.contains("too many requests")
            || lower.contains("rate limit")
            || lower.contains("throttled")
        {
            return (
                AniListFailureKind::RateLimited,
                format!("AniList rate-limited: {} (HTTP {})", msg, status),
            );
        }
    }

    let detail = gql_msg.unwrap_or_else(|| excerpt(body_text));
    match status.as_u16() {
        429 => (
            AniListFailureKind::RateLimited,
            format!("AniList rate-limited (HTTP 429): {}", detail),
        ),
        404 => (
            AniListFailureKind::NotFound,
            format!("AniList not found (HTTP 404): {}", detail),
        ),
        // A non-Cloudflare 403 is AniList's own refusal, like a 5xx: MAL
        // may stand in.
        _ => (
            AniListFailureKind::Unavailable,
            format!("AniList unavailable (HTTP {}): {}", status, detail),
        ),
    }
}

/// The first 200 characters of a body, for an error message.
pub(super) fn excerpt(text: &str) -> String {
    const MAX_CHARS: usize = 200;
    let trimmed = text.trim();
    let mut iter = trimmed.chars();
    let prefix: String = iter.by_ref().take(MAX_CHARS).collect();
    if iter.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}

/// `Retry-After` or `default_dur`, capped, plus the safety margin.
fn compute_cooldown_duration(retry_after_secs: Option<u64>, default_dur: Duration) -> Duration {
    let base = retry_after_secs
        .map(Duration::from_secs)
        .unwrap_or(default_dur)
        .min(ANILIST_COOLDOWN_MAX);
    base + COOLDOWN_SAFETY_MARGIN
}

pub(super) fn set_anilist_cooldown(retry_after_secs: Option<u64>, default_dur: Duration) {
    let dur = compute_cooldown_duration(retry_after_secs, default_dur);
    set_cooldown_until_now_plus(dur);
}

/// Feed an AniList response made outside this module into the shared throttle
/// state: record its headers, and start the cooldown on a 429 or 5xx.
pub fn note_external_anilist_response(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) {
    record_rate_limit_headers(headers);
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        let dur = cooldown_from_headers(headers, ANILIST_COOLDOWN_DEFAULT);
        set_cooldown_until_now_plus(dur);
    }
}

/// Start a cooldown of `dur`.
///
/// Also clears `RATE_LIMIT_STATE`, so the first request after the cooldown
/// uses the fallback spacing rather than the stale `remaining=0` snapshot of
/// the 429, whose `reset_at` near the cooldown's end would fire it on the
/// window boundary and trip a fresh 429.
pub(super) fn set_cooldown_until_now_plus(dur: Duration) {
    if let Ok(mut g) = RATE_LIMIT_STATE.lock() {
        *g = None;
    }
    if let Ok(mut guard) = ANILIST_COOLDOWN_UNTIL.lock() {
        *guard = Some(Instant::now() + dur);
    }
}

/// Clear the process-wide cooldown, header snapshot and search memo, which a
/// test's 429 or its answer to a title would otherwise leave for the next
/// test. Call at entry and exit of tests on the AniList HTTP path.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_state_for_tests() {
    if let Ok(mut g) = ANILIST_COOLDOWN_UNTIL.lock() {
        *g = None;
    }
    if let Ok(mut g) = RATE_LIMIT_STATE.lock() {
        *g = None;
    }
    super::clear_search_cache_for_tests();
}

/// The first GraphQL error message in an AniList response body.
pub(super) fn extract_graphql_error(body: &serde_json::Value) -> Option<String> {
    body["errors"]
        .as_array()
        .and_then(|errs| errs.first())
        .and_then(|err| err["message"].as_str())
        .map(|s| s.to_string())
}

/// Held by every test that touches this module's globals.
#[cfg(test)]
pub(super) static COOLDOWN_TEST_LOCK: StdMutex<()> = StdMutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absurd_reset_header_does_not_panic() {
        // Writes the global snapshot: hold the lock and clear it before
        // asserting, since a leftover reset an hour out makes the next
        // throttle sleep the hour. `remaining` sits above the threshold so no
        // other test waits on it meanwhile.
        let _g = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_state_for_tests();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-ratelimit-limit", "90".parse().unwrap());
        headers.insert("x-ratelimit-remaining", "60".parse().unwrap());
        headers.insert("x-ratelimit-reset", u64::MAX.to_string().parse().unwrap());
        record_rate_limit_headers(&headers);
        let reset = RATE_LIMIT_STATE.lock().unwrap().and_then(|s| s.reset_at);
        reset_state_for_tests();
        let reset = reset.expect("a clamped reset is still recorded");
        assert!(reset <= Instant::now() + Duration::from_secs(3601));
    }

    #[test]
    fn classify_429_is_rate_limited() {
        let (kind, msg) = classify_anilist_failure(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            r#"{"errors":[{"message":"Too Many Requests"}]}"#,
        );
        assert_eq!(kind, AniListFailureKind::RateLimited);
        assert!(is_rate_limit_error(&msg), "tag missing: {}", msg);
    }

    #[test]
    fn classify_5xx_is_unavailable_not_throttle() {
        let (kind, msg) = classify_anilist_failure(
            reqwest::StatusCode::BAD_GATEWAY,
            "<html><body>502 Bad Gateway</body></html>",
        );
        assert_eq!(kind, AniListFailureKind::Unavailable);
        assert!(
            !is_rate_limit_error(&msg),
            "5xx must not match throttle: {}",
            msg
        );
    }

    #[test]
    fn classify_403_with_cloudflare_body_is_rate_limited() {
        let body = r#"<html><head><title>Just a moment...</title></head>
                      <body data-translate="checking_browser">
                      cf-ray: abc123 cloudflare</body></html>"#;
        let (kind, msg) = classify_anilist_failure(reqwest::StatusCode::FORBIDDEN, body);
        assert_eq!(kind, AniListFailureKind::RateLimited);
        assert!(is_rate_limit_error(&msg), "tag missing: {}", msg);
    }

    #[test]
    fn classify_403_without_cloudflare_body_is_unavailable() {
        let (kind, msg) = classify_anilist_failure(
            reqwest::StatusCode::FORBIDDEN,
            r#"{"errors":[{"message":"Forbidden"}]}"#,
        );
        assert_eq!(kind, AniListFailureKind::Unavailable);
        assert!(
            !is_rate_limit_error(&msg),
            "non-CF 403 must not match throttle: {}",
            msg
        );
    }

    /// AniList's "temporarily disabled" 403 must be `Unavailable`, so MAL
    /// stands in. As a throttle, the sweep would defer forever and every series
    /// would keep its stale row.
    #[test]
    fn classify_403_disabled_outage_message_is_unavailable() {
        let body = r#"{"errors":[{"message":"The AniList API has been temporarily disabled due to severe stability issues. Please check the announcements channel in the official AniList Discord for more information.","status":403,"locations":[{"line":1,"column":1}]}],"data":null}"#;
        let (kind, msg) = classify_anilist_failure(reqwest::StatusCode::FORBIDDEN, body);
        assert_eq!(kind, AniListFailureKind::Unavailable);
        assert!(
            !is_rate_limit_error(&msg),
            "AL outage must not be classified as throttle: {}",
            msg
        );
    }

    #[test]
    fn classify_404_is_not_found() {
        let (kind, _msg) = classify_anilist_failure(
            reqwest::StatusCode::NOT_FOUND,
            r#"{"errors":[{"message":"Not Found"}]}"#,
        );
        assert_eq!(kind, AniListFailureKind::NotFound);
    }

    #[test]
    fn classify_graphql_throttle_message_overrides_status() {
        let (kind, _msg) = classify_anilist_failure(
            reqwest::StatusCode::OK,
            r#"{"errors":[{"message":"Too Many Requests"}]}"#,
        );
        assert_eq!(kind, AniListFailureKind::RateLimited);
    }

    #[test]
    fn is_rate_limit_error_matches_cooldown_string() {
        assert!(is_rate_limit_error(
            "AniList rate-limit cooldown active; skipping AniList request"
        ));
    }

    #[test]
    fn cooldown_pads_retry_after_with_safety_margin() {
        let dur = compute_cooldown_duration(Some(60), ANILIST_COOLDOWN_DEFAULT);
        assert_eq!(dur, Duration::from_secs(60) + COOLDOWN_SAFETY_MARGIN);
    }

    #[test]
    fn cooldown_falls_back_to_default_when_no_retry_after() {
        let dur = compute_cooldown_duration(None, Duration::from_secs(45));
        assert_eq!(dur, Duration::from_secs(45) + COOLDOWN_SAFETY_MARGIN);
    }

    #[test]
    fn cooldown_caps_retry_after_at_max_then_pads() {
        let dur = compute_cooldown_duration(Some(3600), ANILIST_COOLDOWN_DEFAULT);
        assert_eq!(dur, ANILIST_COOLDOWN_MAX + COOLDOWN_SAFETY_MARGIN);
    }

    /// The failure is silent otherwise: `decide_wait` takes the wrong branch
    /// and a sweep eats more 429s.
    #[test]
    fn set_cooldown_clears_rate_limit_state() {
        let _g = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        if let Ok(mut g) = RATE_LIMIT_STATE.lock() {
            *g = Some(RateLimitState {
                limit: 30,
                remaining: 0,
                reset_at: Some(Instant::now() + Duration::from_secs(10)),
            });
        }
        set_cooldown_until_now_plus(Duration::from_millis(1));
        let snap = RATE_LIMIT_STATE.lock().ok().and_then(|g| *g);
        assert!(
            snap.is_none(),
            "RATE_LIMIT_STATE must be cleared after cooldown set; got {:?}",
            snap.map(|s| (s.limit, s.remaining))
        );
        // Don't leave even the 1ms cooldown for later tests.
        if let Ok(mut g) = ANILIST_COOLDOWN_UNTIL.lock() {
            *g = None;
        }
    }

    fn state(limit: u32, remaining: u32, reset_at: Option<Instant>) -> RateLimitState {
        RateLimitState {
            limit,
            remaining,
            reset_at,
        }
    }

    #[test]
    fn concurrent_callers_are_spaced_not_fired_together() {
        // A request went out 1 s ago, so both callers wait. With no headers
        // the spacing is about 2 s, and the second must come that long after
        // the first, not with it.
        //
        // Runs under the lock from a cleared snapshot (a leftover reset an
        // hour out would sleep the hour). It drives its own runtime, so the
        // lock is never held across an `.await`.
        let _g = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_state_for_tests();
        *LAST_AL_REQUEST.lock().unwrap() = Some(Instant::now() - Duration::from_secs(1));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let start = Instant::now();
        let (a, b) = runtime.block_on(async {
            tokio::join!(
                async {
                    wait_for_turn().await;
                    start.elapsed()
                },
                async {
                    wait_for_turn().await;
                    start.elapsed()
                },
            )
        });
        *LAST_AL_REQUEST.lock().unwrap() = None;
        let gap = a.max(b) - a.min(b);
        assert!(
            gap >= Duration::from_millis(1900),
            "second call started {gap:?} after the first"
        );
    }

    #[test]
    fn decide_wait_no_state_no_last_request_is_zero() {
        let now = Instant::now();
        assert_eq!(decide_wait(None, None, now), Duration::ZERO);
    }

    #[test]
    fn decide_wait_burst_guard_applies_when_recent_request() {
        let now = Instant::now();
        let last = now - Duration::from_millis(500);
        let s = state(30, 25, None);
        let w = decide_wait(Some(s), Some(last), now);
        assert!(w >= Duration::from_millis(1500), "got {:?}", w);
        assert!(w <= Duration::from_millis(2000), "got {:?}", w);
    }

    #[test]
    fn decide_wait_burst_guard_zero_when_enough_elapsed() {
        let now = Instant::now();
        let last = now - Duration::from_secs(10);
        let s = state(30, 25, None);
        assert_eq!(decide_wait(Some(s), Some(last), now), Duration::ZERO);
    }

    /// A header `Limit: 90` is clamped to 30: about 2200ms spacing, not 733ms.
    /// See `ANILIST_LIMIT_FALLBACK`.
    #[test]
    fn decide_wait_clamps_limit_to_fallback_when_header_reports_higher() {
        let now = Instant::now();
        let s = state(90, 50, None);
        let last = now - Duration::from_millis(0);
        let w = decide_wait(Some(s), Some(last), now);
        assert!(
            w >= Duration::from_millis(2000),
            "expected ~2200ms (limit clamped to 30) but got {:?} — clamp may have regressed back to header-trusts",
            w
        );
        assert!(
            w <= Duration::from_millis(2500),
            "expected ~2200ms (limit clamped to 30) but got {:?}",
            w
        );
    }

    #[test]
    fn decide_wait_window_flip_fires_when_remaining_low_and_reset_in_future() {
        let now = Instant::now();
        let s = state(30, 2, Some(now + Duration::from_secs(30)));
        let w = decide_wait(Some(s), None, now);
        assert!(w >= Duration::from_secs(30), "got {:?}", w);
        assert!(w <= Duration::from_secs(32), "got {:?}", w);
    }

    /// The window wait carries the full safety margin: a 1s margin lands on
    /// the boundary and trips a 429.
    #[test]
    fn decide_wait_window_flip_uses_cooldown_safety_margin() {
        let now = Instant::now();
        let s = state(30, 0, Some(now + Duration::from_secs(30)));
        let w = decide_wait(Some(s), None, now);
        assert_eq!(w, Duration::from_secs(30) + COOLDOWN_SAFETY_MARGIN);
    }

    #[test]
    fn decide_wait_stale_reset_falls_through_to_burst_guard() {
        let now = Instant::now();
        let s = state(30, 0, Some(now - Duration::from_secs(5)));
        assert_eq!(decide_wait(Some(s), None, now), Duration::ZERO);
    }

    #[test]
    fn decide_wait_no_reset_at_with_low_remaining_falls_to_burst_guard() {
        let now = Instant::now();
        let s = state(30, 0, None);
        assert_eq!(decide_wait(Some(s), None, now), Duration::ZERO);
    }

    #[test]
    fn decide_wait_window_flip_dominates_over_burst_guard() {
        let now = Instant::now();
        let last = now - Duration::from_millis(100);
        let s = state(30, 1, Some(now + Duration::from_secs(30)));
        let w = decide_wait(Some(s), Some(last), now);
        assert!(w >= Duration::from_secs(30), "got {:?}", w);
    }

    #[test]
    fn min_inter_request_scales_with_limit() {
        let degraded = min_inter_request(30);
        let normal = min_inter_request(90);
        assert!(degraded >= Duration::from_millis(2000));
        assert!(degraded <= Duration::from_millis(2500));
        assert!(normal >= Duration::from_millis(700));
        assert!(normal <= Duration::from_millis(800));
        assert_eq!(min_inter_request(0), Duration::from_secs(2));
    }

    #[test]
    fn cooldown_from_headers_prefers_x_ratelimit_reset() {
        use reqwest::header::HeaderMap;
        let mut h = HeaderMap::new();
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        h.insert(
            "x-ratelimit-reset",
            (now_unix + 30).to_string().parse().unwrap(),
        );
        h.insert("retry-after", "999".parse().unwrap());
        let dur = cooldown_from_headers(&h, ANILIST_COOLDOWN_DEFAULT);
        let lower = Duration::from_secs(30) + COOLDOWN_SAFETY_MARGIN - Duration::from_secs(2);
        let upper = Duration::from_secs(30) + COOLDOWN_SAFETY_MARGIN + Duration::from_secs(2);
        assert!(dur >= lower && dur <= upper, "expected ~32s, got {:?}", dur);
    }

    #[test]
    fn cooldown_from_headers_falls_back_to_retry_after() {
        use reqwest::header::HeaderMap;
        let mut h = HeaderMap::new();
        h.insert("retry-after", "45".parse().unwrap());
        let dur = cooldown_from_headers(&h, ANILIST_COOLDOWN_DEFAULT);
        assert_eq!(dur, Duration::from_secs(45) + COOLDOWN_SAFETY_MARGIN);
    }

    #[test]
    fn cooldown_from_headers_falls_back_to_default_when_no_headers() {
        use reqwest::header::HeaderMap;
        let h = HeaderMap::new();
        let dur = cooldown_from_headers(&h, Duration::from_secs(60));
        assert_eq!(dur, Duration::from_secs(60) + COOLDOWN_SAFETY_MARGIN);
    }

    #[test]
    fn cooldown_from_headers_caps_runaway_reset_at_max() {
        use reqwest::header::HeaderMap;
        let mut h = HeaderMap::new();
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        h.insert(
            "x-ratelimit-reset",
            (now_unix + 3600).to_string().parse().unwrap(),
        );
        let dur = cooldown_from_headers(&h, ANILIST_COOLDOWN_DEFAULT);
        assert_eq!(dur, ANILIST_COOLDOWN_MAX + COOLDOWN_SAFETY_MARGIN);
    }

    #[test]
    fn excerpt_is_char_boundary_safe() {
        let s: String = std::iter::repeat_n('日', 300).collect();
        let out = excerpt(&s);
        assert!(out.ends_with('…'));
    }
}
