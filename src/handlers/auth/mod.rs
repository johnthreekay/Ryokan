use askama::Template;
use axum::{
    Form,
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, Method, Request, StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, SocketAddr};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, login_device, session, user};
use crate::services::logger;

// ---------- Login rate limiting ----------
//
// In memory: a key is throttled after 5 failures in a sliding 60-second
// window. Each attempt counts against its username and its client IP (or
// a known device), so neither a per-account nor a many-usernames-from-one-
// box brute force slips through. A restart resets the counts, which buys
// an attacker nothing worth having.

pub(crate) const LOGIN_WINDOW: Duration = Duration::from_secs(60);
pub(crate) const LOGIN_MAX_FAILURES: usize = 5;
/// Past this many failures in the window, `verify_user` is skipped and the
/// throttled answer is immediate. Between the soft cap and this one a
/// bcrypt still runs, so timing doesn't show the throttle tripped. The
/// hard cap is a DoS guard: a faint timing signal is cheaper than 50 ms of
/// CPU per attempt forever.
pub(crate) const LOGIN_HARD_CAP: usize = 20;

/// Most API-key buckets (`key:`) the map holds.
pub(crate) const MAX_API_KEY_BUCKETS: usize = 10_000;
/// Most login buckets (`ip:`, `u:`, `d:`) the map holds.
pub(crate) const MAX_LOGIN_BUCKETS: usize = 10_000;
/// How many buckets a full class evicts at once, so one pass over the
/// class pays for this many new buckets.
const EVICTION_BATCH: usize = 512;
/// The prefix that puts a bucket in the API-key class.
const API_KEY_BUCKET_PREFIX: &str = "key:";

static LOGIN_FAILURES: LazyLock<Mutex<FailureBuckets>> =
    LazyLock::new(|| Mutex::new(FailureBuckets::default()));

/// One class of buckets, by the hash of each bucket's key.
type BucketMap = HashMap<u64, Vec<Instant>>;

/// The failure buckets, one map per class, each with its own cap. Wrong
/// API keys cost no bcrypt and can come from any number of addresses, so
/// a flood of them fills its own class and can never evict the `u:`
/// bucket that guards an account. Buckets are keyed by a seeded hash of
/// the key, so a bucket costs eight bytes and no allocation.
#[derive(Default)]
struct FailureBuckets {
    seed: RandomState,
    api_keys: BucketMap,
    logins: BucketMap,
}

impl FailureBuckets {
    /// The class `key` belongs to, that class's cap, and the key's hash.
    fn class(&mut self, key: &str) -> (&mut BucketMap, usize, u64) {
        let id = self.seed.hash_one(key);
        if key.starts_with(API_KEY_BUCKET_PREFIX) {
            (&mut self.api_keys, MAX_API_KEY_BUCKETS, id)
        } else {
            (&mut self.logins, MAX_LOGIN_BUCKETS, id)
        }
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Vec<Instant>> {
        let (map, _, id) = self.class(key);
        map.get_mut(&id)
    }

    fn remove(&mut self, key: &str) {
        let (map, _, id) = self.class(key);
        map.remove(&id);
    }

    /// The bucket for `key`, created when missing. A new bucket in a
    /// class at its cap first makes room ([`make_room`]).
    fn bucket(&mut self, key: &str, cutoff: Instant) -> &mut Vec<Instant> {
        let (map, cap, id) = self.class(key);
        if map.len() >= cap && !map.contains_key(&id) {
            make_room(map, cap, cutoff);
        }
        // Most buckets only ever hold one failure.
        map.entry(id).or_insert_with(|| Vec::with_capacity(1))
    }

    fn sweep(&mut self, cutoff: Instant) {
        sweep_class(&mut self.api_keys, cutoff);
        sweep_class(&mut self.logins, cutoff);
    }

    /// [`login_attempt`] at `now`.
    fn attempt(&mut self, keys: &[String], now: Instant) -> Vec<LoginCheck> {
        let cutoff = now - LOGIN_WINDOW;
        let tiers: Vec<LoginCheck> = keys
            .iter()
            .map(|key| {
                let count = self.get_mut(key).map_or(0, |times| {
                    times.retain(|t| *t > cutoff);
                    times.len()
                });
                classify_login_count(count)
            })
            .collect();
        let allowed = tiers.iter().all(|tier| *tier == LoginCheck::Allow);
        for key in keys {
            let times = if allowed {
                Some(self.bucket(key, cutoff))
            } else {
                self.get_mut(key)
            };
            if let Some(times) = times
                && times.len() < LOGIN_HARD_CAP
            {
                times.push(now);
            }
        }
        tiers
    }

    /// Count a failure against `key` at `now` ([`api_key_failed`]).
    fn count_failure(&mut self, key: &str, now: Instant) {
        let cutoff = now - LOGIN_WINDOW;
        let times = self.bucket(key, cutoff);
        times.retain(|t| *t > cutoff);
        if times.len() < LOGIN_HARD_CAP {
            times.push(now);
        }
    }
}

/// Drop expired failures, and the buckets they leave empty.
fn sweep_class(map: &mut BucketMap, cutoff: Instant) {
    map.retain(|_, times| {
        times.retain(|t| *t > cutoff);
        !times.is_empty()
    });
}

/// Make room in a full class: drop its expired buckets, and when none had
/// expired, evict the [`EVICTION_BATCH`] with the oldest newest-failure.
/// Buckets that are throttling go last: a hard-capped bucket stops taking
/// failures, so it would otherwise look stale and go first.
fn make_room(map: &mut BucketMap, cap: usize, cutoff: Instant) {
    let mut stalest = BinaryHeap::with_capacity(EVICTION_BATCH);
    map.retain(|id, times| {
        times.retain(|t| *t > cutoff);
        if times.is_empty() {
            return false;
        }
        let rank = (times.len() >= LOGIN_MAX_FAILURES, times.last().copied());
        if stalest.len() < EVICTION_BATCH {
            stalest.push((rank, *id));
        } else if let Some(mut freshest) = stalest.peek_mut()
            && rank < freshest.0
        {
            *freshest = (rank, *id);
        }
        true
    });
    if map.len() < cap {
        return;
    }
    for (_, id) in stalest {
        map.remove(&id);
    }
}

/// Outcome of a rate-limit check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginCheck {
    /// Under the soft cap: run the full verify path.
    Allow,
    /// Over the soft cap but under the hard cap. The caller still runs
    /// `verify_user` to equalize wall time, then ignores the result.
    SoftThrottled,
    /// Over the hard cap. Skip bcrypt entirely and return throttled.
    HardThrottled,
}

/// Classifies `key` against the window, pruning its expired failures and
/// dropping the bucket when it empties.
#[cfg(test)]
pub(crate) fn login_check(key: &str) -> LoginCheck {
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    let cutoff = Instant::now() - LOGIN_WINDOW;
    let count = guard.get_mut(key).map_or(0, |entry| {
        entry.retain(|t| *t > cutoff);
        entry.len()
    });
    if count == 0 {
        guard.remove(key);
    }
    classify_login_count(count)
}

/// Count an attempt against every bucket in `keys` as it starts, and
/// classify each, in one critical section. Recording only after the
/// ~50 ms bcrypt would let a parallel burst all pass the check. A success
/// calls [`login_clear`], so only failures stick. Past the hard cap a
/// bucket stops growing.
///
/// Only an attempt every bucket allows creates a bucket. A throttled one
/// gets no verdict, so it counts only against existing buckets: otherwise
/// a fresh username per request would add a bucket per request.
pub(crate) fn login_attempt(keys: &[String]) -> Vec<LoginCheck> {
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    guard.attempt(keys, Instant::now())
}

/// The tier for a bucket that already holds `count` attempts.
fn classify_login_count(count: usize) -> LoginCheck {
    if count >= LOGIN_HARD_CAP {
        LoginCheck::HardThrottled
    } else if count >= LOGIN_MAX_FAILURES {
        LoginCheck::SoftThrottled
    } else {
        LoginCheck::Allow
    }
}

/// Prune expired failures from every bucket and drop the empty ones. Run
/// by the hourly cleanup task: requests prune only the buckets they touch,
/// so idle ones would otherwise linger.
pub fn sweep_login_failures() {
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    guard.sweep(Instant::now() - LOGIN_WINDOW);
}

/// Record a failed login attempt against `key`.
#[cfg(test)]
pub(crate) fn login_record_failure(key: &str) {
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    let cutoff = Instant::now() - LOGIN_WINDOW;
    let entry = guard.bucket(key, cutoff);
    entry.retain(|t| *t > cutoff);
    entry.push(Instant::now());
}

/// The per-IP bucket for wrong API keys, one per shim (`scope`: "Sonarr",
/// "Radarr"). Seerr calls both from one address, and a shared bucket
/// would let a stale Radarr key lock out correct Sonarr calls.
fn api_key_bucket(req: &Request<Body>, scope: &str) -> String {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let ip = client_ip_from_request(req.headers(), peer);
    format!(
        "{API_KEY_BUCKET_PREFIX}{}:{}",
        scope.to_ascii_lowercase(),
        ip_bucket(&ip)
    )
}

/// The address part of an `ip:` or `key:` bucket: the whole address, an
/// IPv4-mapped IPv6 one as IPv4, IPv6 in canonical spelling. Deliberately
/// not grouped by /64 (Sonarr keys by exact address too): one LAN or
/// Docker IPv6 network is a single /64, and one device's wrong keys or
/// passwords would throttle every other device on it.
fn ip_bucket(ip: &str) -> String {
    match ip.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => v6.to_string(),
        },
        _ => ip.to_string(),
    }
}

/// Whether this client has sent too many wrong `scope` API keys lately
/// (the login window and soft cap). The shim keys are whatever the user
/// typed, so guessing must be slowed. Only failures count, so a working
/// client is never slowed.
pub(crate) fn api_key_throttled(req: &Request<Body>, scope: &str) -> bool {
    let key = api_key_bucket(req, scope);
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    let cutoff = Instant::now() - LOGIN_WINDOW;
    match guard.get_mut(&key) {
        Some(times) => {
            times.retain(|t| *t > cutoff);
            times.len() >= LOGIN_MAX_FAILURES
        }
        None => false,
    }
}

/// Count a wrong `scope` API key against this client.
pub(crate) fn api_key_failed(req: &Request<Body>, scope: &str) {
    let key = api_key_bucket(req, scope);
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    guard.count_failure(&key, Instant::now());
}

/// Reset `key` after a successful login, so earlier typos don't count.
pub(crate) fn login_clear(key: &str) {
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    guard.remove(key);
}

/// Whether to honor `X-Forwarded-For` / `X-Real-IP` / `X-Forwarded-Host`
/// (`RYOKAN_TRUSTED_PROXY`, read once). Off by default: the default bind
/// is direct exposure, where any client sets these headers, and trusting
/// them would let an attacker spoof a fresh IP per attempt past the login
/// throttle. Turn it on only behind a proxy that overwrites them.
pub(crate) static TRUST_PROXY_HEADERS: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("RYOKAN_TRUSTED_PROXY")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
});

/// The client's IP. With proxy trust on: the leftmost `X-Forwarded-For`
/// entry, then `X-Real-IP`, then the TCP peer, a header counting only when
/// it holds an IP ([`forwarded_ip`]). With it off, always the TCP peer.
/// Tests call [`client_ip_from_request_with_trust`] to set the trust.
fn client_ip_from_request(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    client_ip_from_request_with_trust(headers, peer, *TRUST_PROXY_HEADERS)
}

pub(crate) fn client_ip_from_request_with_trust(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trust: bool,
) -> String {
    if trust {
        let forwarded = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|h| h.split(',').next());
        let real_ip = headers.get("x-real-ip").and_then(|v| v.to_str().ok());
        if let Some(ip) = forwarded
            .and_then(forwarded_ip)
            .or_else(|| real_ip.and_then(forwarded_ip))
        {
            return ip.to_string();
        }
    }
    match peer {
        Some(addr) => addr.ip().to_string(),
        None => "unknown".to_string(),
    }
}

/// A forwarded client address, when the value is one. Anything else (a
/// name, `unknown`, text a client put before an appending proxy) would be
/// a bucket key of the client's choosing. `address:port` keeps its
/// address.
fn forwarded_ip(value: &str) -> Option<IpAddr> {
    let value = value.trim();
    value
        .parse::<IpAddr>()
        .ok()
        .or_else(|| value.parse::<SocketAddr>().ok().map(|addr| addr.ip()))
}

/// Strip control characters and cap at 64 chars before putting
/// client-supplied text (a username) in a log line, so newlines, terminal
/// escapes and multi-KB probes stay out of the logs. Longer fields
/// (release titles, indexer names) use [`sanitize_for_log_capped`] so
/// their tail survives.
pub(crate) fn sanitize_for_log(s: &str) -> String {
    sanitize_for_log_capped(s, 64)
}

/// [`sanitize_for_log`] with a chosen cap. 256 keeps a release title whole
/// and still cuts a multi-KB probe.
pub(crate) fn sanitize_for_log_capped(s: &str, max_len: usize) -> String {
    let trimmed = s.trim();
    trimmed
        .chars()
        .filter(|c| !c.is_control())
        .take(max_len)
        .collect()
}

/// Force `Secure` onto the session cookie (`RYOKAN_COOKIE_SECURE`, read
/// once). Off by default so HTTP localhost works. Behind a trusted proxy
/// [`cookie_secure_for`] infers it from `X-Forwarded-Proto`; this is for a
/// proxy that doesn't send that header.
static COOKIE_SECURE: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("RYOKAN_COOKIE_SECURE")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
});

// ---------- Templates ----------

#[derive(Template)]
#[template(path = "login.html")]
struct LoginTemplate {
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "setup.html")]
struct SetupTemplate {
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "forgot_password.html")]
struct ForgotPasswordTemplate;

// ---------- Form data ----------

#[derive(Deserialize)]
pub struct LoginForm {
    username: String,
    password: String,
}

#[derive(Deserialize)]
pub struct SetupForm {
    username: String,
    password: String,
    confirm: String,
}

// ---------- Helpers ----------

fn get_session_token(req: &Request<Body>) -> Option<String> {
    let cookie_header = req.headers().get(header::COOKIE)?.to_str().ok()?;
    for pair in cookie_header.split(';') {
        let pair = pair.trim();
        if let Some(value) = pair.strip_prefix("session=") {
            return Some(value.to_string());
        }
    }
    None
}

/// The value of cookie `name` in the request's `Cookie` header.
pub(crate) fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let header = headers.get(header::COOKIE)?.to_str().ok()?;
    header
        .split(';')
        .find_map(|pair| pair.trim().strip_prefix(name)?.strip_prefix('='))
}

/// The per-username throttle bucket. Hashed, so a username of any length
/// (up to the 2 MB form limit) costs the map a fixed 66 bytes.
fn user_bucket_key(username: &str) -> String {
    use sha2::Digest;
    let normalized = username.trim().to_ascii_lowercase();
    format!(
        "u:{}",
        hex::encode(sha2::Sha256::digest(normalized.as_bytes()))
    )
}

/// Mint a device for `user_id` and return its `Set-Cookie` value, or
/// `None` (logged) when the insert fails; the login itself still works.
async fn new_device_cookie(
    db: &sqlx::SqlitePool,
    user_id: i64,
    headers: &HeaderMap,
) -> Option<String> {
    match login_device::create(db, user_id).await {
        Ok(token) => Some(device_cookie(&token, headers)),
        Err(e) => {
            tracing::warn!("could not record the login device: {e}");
            None
        }
    }
}

/// The `Set-Cookie` value that hands a browser its device token for
/// another [`login_device::MAX_AGE_DAYS`].
fn device_cookie(token: &str, headers: &HeaderMap) -> String {
    let secure = if cookie_secure_for(headers) {
        "; Secure"
    } else {
        ""
    };
    format!(
        "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{}",
        login_device::COOKIE,
        token,
        login_device::MAX_AGE_DAYS * 86_400,
        secure
    )
}

/// Whether the session cookie carries `Secure` for this request: forced by
/// `RYOKAN_COOKIE_SECURE`, else only when a trusted proxy says
/// `X-Forwarded-Proto: https` (Sonarr's rule). Without proxy trust the
/// header is ignored: any client can send it, and a `Secure` cookie handed
/// out over plain HTTP is never sent back, which locks the user out.
fn cookie_secure_for(headers: &HeaderMap) -> bool {
    cookie_secure_for_with(headers, *COOKIE_SECURE, *TRUST_PROXY_HEADERS)
}

pub(crate) fn cookie_secure_for_with(headers: &HeaderMap, forced: bool, trust_proxy: bool) -> bool {
    if forced {
        return true;
    }
    if !trust_proxy {
        return false;
    }
    // Chained proxies append: the leftmost entry is the client's scheme.
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|first| first.trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

fn set_session_cookie(token: &str, headers: &HeaderMap) -> String {
    set_session_cookie_with_secure(token, cookie_secure_for(headers))
}

pub(crate) fn set_session_cookie_with_secure(token: &str, secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "session={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=604800{}",
        token, secure_attr
    )
}

fn clear_session_cookie(headers: &HeaderMap) -> String {
    clear_session_cookie_with_secure(cookie_secure_for(headers))
}

pub(crate) fn clear_session_cookie_with_secure(secure: bool) -> String {
    // Same `Secure` as the set path: some browsers refuse to clear a
    // `Secure` cookie from a non-`Secure` response.
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{}",
        secure_attr
    )
}

// ---------- CSRF helpers ----------

/// The lowercased host of an Origin or Referer value.
#[cfg(test)]
pub(crate) fn url_host(value: &str) -> Option<String> {
    url_authority(value).map(|(host, _)| host)
}

/// A host and its port, as compared by the CSRF check.
type Authority = (String, Option<u16>);

/// Host and port of an `Origin` / `Referer` value. The port is the URL's
/// own, else the scheme's default (80 / 443), so `https://x` and
/// `https://x:443` compare equal.
pub(crate) fn url_authority(value: &str) -> Option<Authority> {
    let (scheme, after_scheme) = value.split_once("://")?;
    let end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..end];
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let (host, port) = split_authority(authority)?;
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    Some((host, port.or(default_port)))
}

/// `host[:port]` as a lowercased host (an IPv6 literal keeps its
/// brackets) and the port, if any.
pub(crate) fn split_authority(authority: &str) -> Option<Authority> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (inner, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':')?.parse().ok()?),
        };
        return Some((format!("[{}]", inner.to_ascii_lowercase()), port));
    }
    match authority.split_once(':') {
        Some((host, port)) if !host.is_empty() => {
            Some((host.to_ascii_lowercase(), Some(port.parse().ok()?)))
        }
        Some(_) => None,
        None => Some((authority.to_ascii_lowercase(), None)),
    }
}

pub(crate) fn allowed_host_matches_with_trust(req: &Request<Body>, trust: bool) -> Vec<Authority> {
    hosts_from_headers(req.headers(), trust)
}

fn hosts_from_headers(headers: &HeaderMap, trust: bool) -> Vec<Authority> {
    let mut hosts = Vec::new();
    if let Some(h) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(split_authority)
    {
        hosts.push(h);
    }
    if trust
        && let Some(raw) = headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
    {
        // Proxies disagree on whether this carries their own listen port,
        // so a forwarded host is compared without one.
        hosts.extend(
            raw.split(',')
                .filter_map(split_authority)
                .map(|(host, _)| (host, None)),
        );
    }
    hosts
}

/// Whether the browser's `origin` is one of the hosts this request was
/// addressed to. When the Host header names a port, the origin's port
/// must match it: `SameSite` ignores ports, so another app on the same
/// machine (`:8080` posting to Ryokan on `:8978`) gets the cookie sent,
/// and this is what tells them apart. A portless Host (a proxy forwarding
/// `$host`) compares hosts only.
///
/// 80 and 443 match each other. A browser never writes a default port
/// into Host, so `example.com:80` comes from a proxy appending its listen
/// port behind a TLS edge whose origin is 443. That admits nothing a
/// portless Host doesn't; any other port must match exactly.
fn origin_matches(origin: &Authority, hosts: &[Authority]) -> bool {
    let is_default = |port: u16| port == 80 || port == 443;
    hosts.iter().any(|(host, port)| {
        host == &origin.0
            && match (port, origin.1) {
                (Some(port), Some(origin_port)) => {
                    *port == origin_port || (is_default(*port) && is_default(origin_port))
                }
                _ => true,
            }
    })
}

/// CSRF check (OWASP "Verifying Origin With Standard Headers"): a
/// state-changing request must carry a same-origin `Origin`, or failing
/// that a same-origin `Referer`. A cross-origin page cannot forge either.
/// Safe methods (GET/HEAD/OPTIONS) pass, so nothing that changes state may
/// be a GET. `Err` carries a short reason.
fn verify_same_origin(req: &Request<Body>) -> Result<(), &'static str> {
    verify_same_origin_with_trust(req, *TRUST_PROXY_HEADERS)
}

pub(crate) fn verify_same_origin_with_trust(
    req: &Request<Body>,
    trust: bool,
) -> Result<(), &'static str> {
    match *req.method() {
        Method::GET | Method::HEAD | Method::OPTIONS => return Ok(()),
        _ => {}
    }

    let hosts = allowed_host_matches_with_trust(req, trust);
    if hosts.is_empty() {
        return Err("missing Host header");
    }

    if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) {
        // Sent by sandboxed iframes and the like: never same-origin.
        if origin == "null" {
            return Err("null origin");
        }
        return match url_authority(origin) {
            Some(h) if origin_matches(&h, &hosts) => Ok(()),
            Some(_) => Err("origin host mismatch"),
            None => Err("malformed Origin header"),
        };
    }

    // Neither header is a reject: a real browser's POST sends one.
    if let Some(referer) = req
        .headers()
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
    {
        return match url_authority(referer) {
            Some(h) if origin_matches(&h, &hosts) => Ok(()),
            Some(_) => Err("referer host mismatch"),
            None => Err("malformed Referer header"),
        };
    }

    Err("missing Origin and Referer headers")
}

/// Whether a page may show the text in its flash query (`?msg=` /
/// `?err=` on Settings, `?message=` / `?error=` on System). Only for a
/// same-origin navigation: a link from elsewhere would put the sender's
/// words in Ryokan's banner. Without `Sec-Fetch-Site`, the Referer
/// decides (`Referrer-Policy: same-origin` sends it on Ryokan's own).
pub(crate) fn flash_allowed(headers: &HeaderMap) -> bool {
    flash_allowed_with_trust(headers, *TRUST_PROXY_HEADERS)
}

pub(crate) fn flash_allowed_with_trust(headers: &HeaderMap, trust: bool) -> bool {
    if let Some(site) = headers.get("sec-fetch-site") {
        return site
            .to_str()
            .is_ok_and(|s| s.eq_ignore_ascii_case("same-origin"));
    }
    let hosts = hosts_from_headers(headers, trust);
    headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(url_authority)
        .is_some_and(|referer| !hosts.is_empty() && origin_matches(&referer, &hosts))
}

fn csrf_forbidden(reason: &str) -> Response {
    tracing::warn!("CSRF rejection: {}", reason);
    (
        StatusCode::FORBIDDEN,
        "Forbidden: cross-origin request rejected",
    )
        .into_response()
}

// ---------- Auth middleware ----------

pub async fn require_auth(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    // A scoped API key on a route that takes one (`KEYED_ROUTES`) is the
    // key's to answer: a wrong key is a 401 even with a valid session.
    //
    // No same-origin check here. That check is for the cookie, which a
    // browser attaches unasked; a key is sent only by a caller holding
    // it, and a script sends neither Origin nor Referer.
    if let Some(scope) = crate::handlers::scoped_auth::keyed_request_scope(&req) {
        return crate::handlers::scoped_auth::check_scope(state, req, next, scope).await;
    }

    // No users yet: redirect to setup. `users_exist` only ever flips to
    // true, so after setup this is a lock-free load, not a COUNT(*).
    //
    // A DB error falls through to the session check rather than sending a
    // signed-in user to /setup over a transient SQLite error. The session
    // check still refuses an unauthenticated request.
    if !state.users_exist.load(std::sync::atomic::Ordering::Relaxed) {
        match user::has_users(&state.db).await {
            Ok(true) => {
                state
                    .users_exist
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            // htmx-aware, or a boosted click would swap the setup page
            // into the current page's body.
            Ok(false) => {
                return crate::handlers::responses::htmx_aware_redirect_from_req(&req, "/setup");
            }
            Err(_) => {}
        }
    }

    let token = match get_session_token(&req) {
        Some(t) => t,
        None => return login_required(&req),
    };

    match session::validate_session(&state.db, &token).await {
        Ok(Some(_user_id)) => {
            // `SameSite=Lax` still sends the cookie on a cross-site
            // top-level form POST; the origin check refuses it.
            if let Err(reason) = verify_same_origin(&req) {
                return csrf_forbidden(reason);
            }
            next.run(req).await
        }
        _ => login_required(&req),
    }
}

/// Response header on the 401 [`login_required`] gives a script
/// request; `base.js` reads it to send the page to `/login`.
pub const SESSION_ENDED_HEADER: &str = "x-ryokan-session";

/// What a request to a protected route gets when it carries no valid
/// session. A navigation goes to `/login`: a 303, or `HX-Redirect` for
/// htmx, which would otherwise swap the login page into the old one.
///
/// A script's own request (a `Sec-Fetch-Mode` other than `navigate`) gets
/// a 401 instead: `fetch` follows a 303 by itself and reports the login
/// page as an `ok` 200, so callers checking `r.ok` read an ended session
/// as success. A request without the header (curl, old browsers) keeps
/// the redirect.
fn login_required(req: &Request<Body>) -> Response {
    let header_is = |name: &str, pred: fn(&str) -> bool| {
        req.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(pred)
    };
    let htmx = header_is("hx-request", |v| v.eq_ignore_ascii_case("true"));
    let scripted = header_is("sec-fetch-mode", |v| !v.eq_ignore_ascii_case("navigate"));
    if scripted && !htmx {
        return (
            StatusCode::UNAUTHORIZED,
            [(SESSION_ENDED_HEADER, "ended")],
            "Your session has ended. Sign in again.",
        )
            .into_response();
    }
    crate::handlers::responses::htmx_aware_redirect_from_req(req, "/login")
}

/// Refuse a cross-site navigation to a GET that does something (builds a
/// backup, starts an OAuth attempt). `SameSite=Lax` sends the cookie on a
/// top-level GET, and the CSRF check covers unsafe methods only. Only
/// `Sec-Fetch-Site: same-origin`, `none` (typed, bookmarked) or no header
/// (curl) passes. `same-site` is refused: it ignores the port, so every
/// other service on the host (and every sibling subdomain) is same-site.
pub(crate) fn refuse_cross_site_get(headers: &HeaderMap) -> Option<Response> {
    match headers.get("sec-fetch-site").map(|v| v.to_str()) {
        None => None,
        Some(Ok(site))
            if site.eq_ignore_ascii_case("same-origin") || site.eq_ignore_ascii_case("none") =>
        {
            None
        }
        Some(_) => Some(
            (
                StatusCode::FORBIDDEN,
                "Open this from Ryokan, not from a link on another site.",
            )
                .into_response(),
        ),
    }
}

/// The same-origin check for the public routes' POSTs (`/login`,
/// `/setup`), which have no session, so a drive-by POST to `/setup` is
/// refused before `setup_submit` sees it.
pub async fn csrf_public(req: Request<Body>, next: Next) -> Response {
    if let Err(reason) = verify_same_origin(&req) {
        return csrf_forbidden(reason);
    }
    next.run(req).await
}

// ---------- Setup ----------

/// Shortest admin password `/setup` accepts.
pub(crate) const MIN_PASSWORD_CHARS: usize = 8;
/// Longest: bcrypt ignores everything past byte 72.
pub(crate) const MAX_PASSWORD_BYTES: usize = 72;
/// Longest admin username `/setup` accepts, in characters. The name is
/// stored, logged and shown on every System page.
pub(crate) const MAX_USERNAME_CHARS: usize = 100;

pub async fn setup_page(State(state): State<AppState>) -> impl IntoResponse {
    if let Ok(true) = user::has_users(&state.db).await {
        return Redirect::to("/login").into_response();
    }

    let template = SetupTemplate { error: None };
    Html(template.render().unwrap_or_default()).into_response()
}

pub async fn setup_submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> impl IntoResponse {
    // Fail closed on an error: proceeding could create a second admin.
    match user::has_users(&state.db).await {
        Ok(false) => {} // proceed
        Ok(true) => return Redirect::to("/login").into_response(),
        Err(e) => {
            tracing::error!("setup_submit: has_users failed: {e}");
            let template = SetupTemplate {
                error: Some("Database error. Try again in a moment.".into()),
            };
            return Html(template.render().unwrap_or_default()).into_response();
        }
    }

    if form.username.trim().is_empty() || form.password.is_empty() {
        let template = SetupTemplate {
            error: Some("Username and password are required.".into()),
        };
        return Html(template.render().unwrap_or_default()).into_response();
    }

    let username = form.username.trim();
    if username.chars().count() > MAX_USERNAME_CHARS || username.chars().any(char::is_control) {
        let template = SetupTemplate {
            error: Some(format!(
                "Use a username of at most {MAX_USERNAME_CHARS} characters, without control characters."
            )),
        };
        return Html(template.render().unwrap_or_default()).into_response();
    }

    if form.password != form.confirm {
        let template = SetupTemplate {
            error: Some("Passwords do not match.".into()),
        };
        return Html(template.render().unwrap_or_default()).into_response();
    }

    // bcrypt ignores everything past byte 72, so a longer password is
    // refused rather than silently cut.
    if form.password.chars().count() < MIN_PASSWORD_CHARS {
        let template = SetupTemplate {
            error: Some(format!(
                "Use a password of at least {MIN_PASSWORD_CHARS} characters."
            )),
        };
        return Html(template.render().unwrap_or_default()).into_response();
    }
    if form.password.len() > MAX_PASSWORD_BYTES {
        let template = SetupTemplate {
            error: Some(format!(
                "Use a password of at most {MAX_PASSWORD_BYTES} bytes; longer ones are cut there."
            )),
        };
        return Html(template.render().unwrap_or_default()).into_response();
    }

    // Two submissions can both pass the `has_users` gate during the ~50ms
    // bcrypt hash. `create_first_user` re-checks inside the insert, so
    // only one gets the row; the other lands on the login page.
    match user::create_first_user(&state.db, form.username.trim(), &form.password).await {
        Ok(None) => {
            logger::warn(
                &state.db,
                LogCategory::Auth,
                &format!(
                    "Setup refused for '{}': an account was created first",
                    sanitize_for_log(form.username.trim())
                ),
                "",
            )
            .await;
            Redirect::to("/login").into_response()
        }
        Ok(Some(user_id)) => {
            logger::info(
                &state.db,
                LogCategory::Auth,
                &format!(
                    "Account created: {}",
                    sanitize_for_log(form.username.trim())
                ),
                "",
            )
            .await;
            // Seed a default `config` row: the per-tab Settings saves
            // refuse to run without one. Only when no row exists (and not
            // on a failed read): setup runs again after
            // `RYOKAN_RESET_AUTH`, and `save_config` is an upsert that
            // would reset every setting. Failure only logs; it must not
            // block account creation.
            let seeded = match config::get_config(&state.db).await {
                Ok(Some(_)) => Ok(()),
                Ok(None) => config::save_config(&state.db, &config::Config::default())
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = seeded {
                tracing::warn!(
                    "setup_submit: failed to seed default config row: {e} \
                     (subform saves will fail until a row exists; \
                     re-save from Settings → General to recover)"
                );
            }
            let token = session::create_session(&state.db, user_id)
                .await
                .unwrap_or_default();

            let mut response = Response::builder()
                .status(StatusCode::SEE_OTHER)
                // The library step (`handlers::settings::setup_library`).
                .header(header::LOCATION, "/setup/library")
                .header(header::SET_COOKIE, set_session_cookie(&token, &headers));
            if let Some(device) = new_device_cookie(&state.db, user_id, &headers).await {
                response = response.header(header::SET_COOKIE, device);
            }
            response
                .body(Body::empty())
                .expect("setup-redirect response uses only static headers, should always build")
                .into_response()
        }
        Err(e) => {
            let template = SetupTemplate {
                error: Some(format!("Failed to create account: {}", e)),
            };
            Html(template.render().unwrap_or_default()).into_response()
        }
    }
}

// ---------- Login ----------

pub async fn login_page(State(state): State<AppState>) -> impl IntoResponse {
    if let Ok(false) = user::has_users(&state.db).await {
        return Redirect::to("/setup").into_response();
    }

    let template = LoginTemplate { error: None };
    Html(template.render().unwrap_or_default()).into_response()
}

/// Account-recovery instructions, linked from `/login`. A public route:
/// a locked-out user can't pass `require_auth`.
pub async fn forgot_password_page() -> Html<String> {
    let template = ForgotPasswordTemplate;
    Html(template.render().unwrap_or_default())
}

pub async fn login_submit(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    // Bucket keys first, so even an empty username is rate-limited.
    let ip = client_ip_from_request(&headers, Some(peer_addr));
    let ip_key = format!("ip:{}", ip_bucket(&ip));
    // Trimmed, as setup stores it: a phone keyboard adds a space after a
    // word. `user::verify_user` also ignores case, as the bucket does.
    let username = form.username.trim();
    let user_key = user_bucket_key(username);
    let safe_username = sanitize_for_log(username);

    // A browser that has logged in before is throttled on its own
    // bucket rather than the username's and the IP's, so someone else's
    // failed attempts can't lock it out (`models::login_device`).
    let device_token = cookie_value(&headers, login_device::COOKIE);
    let known_device = match device_token {
        Some(token) if login_device::is_known(&state.db, token).await => {
            Some(format!("d:{}", login_device::hash(token)))
        }
        _ => None,
    };
    let buckets: Vec<String> = match &known_device {
        Some(device_key) => vec![device_key.clone()],
        None => vec![user_key, ip_key],
    };

    // Allow verifies normally. SoftThrottled still verifies, so the answer
    // pays ~50ms of bcrypt: a fast return would tell a prober the
    // username's bucket tripped (worth attacking from another IP).
    // HardThrottled skips bcrypt and sleeps a jittered 30 to 80 ms
    // instead. A faint timing signal is cheaper than 50 ms of CPU per
    // attempt forever.
    //
    // Every attempt is counted as it starts; a success clears its buckets.
    let tiers = login_attempt(&buckets);
    let hard_throttled = tiers.contains(&LoginCheck::HardThrottled);
    let rate_limited = tiers.iter().any(|tier| *tier != LoginCheck::Allow);

    let verify_result = if hard_throttled {
        // Jitter from the clock's nanoseconds; no PRNG needed for this.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let jitter_ms = 30 + (nanos as u64 % 50);
        tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
        Ok(None)
    } else {
        user::verify_user(&state.db, username, &form.password).await
    };

    // One log row per tripped bucket per minute: each line is a database
    // row. Keyed on the buckets, not the client, so a username attacked
    // from many addresses is one line.
    let tripped: Vec<&str> = buckets
        .iter()
        .zip(&tiers)
        .filter(|(_, tier)| **tier != LoginCheck::Allow)
        .map(|(key, _)| key.as_str())
        .collect();
    if rate_limited
        && !logger::first_in_window(
            &format!("login-throttled:{}", tripped.join(",")),
            LOGIN_WINDOW,
        )
    {
        let template = LoginTemplate {
            error: Some("Too many failed attempts. Please wait a minute and try again.".into()),
        };
        return Html(template.render().unwrap_or_default()).into_response();
    }
    if rate_limited {
        logger::warn(
            &state.db,
            LogCategory::Auth,
            &format!(
                "Login rate-limited ({}): {} from {}",
                if hard_throttled { "hard" } else { "soft" },
                safe_username,
                sanitize_for_log(&ip)
            ),
            "",
        )
        .await;
        let template = LoginTemplate {
            error: Some("Too many failed attempts. Please wait a minute and try again.".into()),
        };
        return Html(template.render().unwrap_or_default()).into_response();
    }

    match verify_result {
        Ok(Some(u)) => {
            for key in &buckets {
                login_clear(key);
            }
            logger::info(
                &state.db,
                LogCategory::Auth,
                &format!("Login: {}", safe_username),
                "",
            )
            .await;
            let token = session::create_session(&state.db, u.id)
                .await
                .unwrap_or_default();

            let mut response = Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header(header::LOCATION, "/")
                .header(header::SET_COOKIE, set_session_cookie(&token, &headers));
            match (&known_device, device_token) {
                // A login that worked restarts the device's 400 days, in
                // the table and in the browser (sent the same token again),
                // or the browser drops the cookie 400 days after its first
                // login.
                (Some(_), Some(token)) => {
                    login_device::touch(&state.db, token).await;
                    response = response.header(header::SET_COOKIE, device_cookie(token, &headers));
                }
                _ => {
                    if let Some(device) = new_device_cookie(&state.db, u.id, &headers).await {
                        response = response.header(header::SET_COOKIE, device);
                    }
                }
            }
            response
                .body(Body::empty())
                .expect("login-redirect response uses only static headers, should always build")
                .into_response()
        }
        _ => {
            logger::warn(
                &state.db,
                LogCategory::Auth,
                &format!("Failed login attempt: {}", safe_username),
                "",
            )
            .await;
            let template = LoginTemplate {
                error: Some("Invalid username or password.".into()),
            };
            Html(template.render().unwrap_or_default()).into_response()
        }
    }
}

// ---------- Logout ----------

pub async fn logout(State(state): State<AppState>, req: Request<Body>) -> impl IntoResponse {
    if let Some(token) = get_session_token(&req) {
        let _ = session::delete_session(&state.db, &token).await;
    }

    Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, "/login")
        .header(header::SET_COOKIE, clear_session_cookie(req.headers()))
        .body(Body::empty())
        .expect("logout-redirect response uses only static headers, should always build")
        .into_response()
}

// ---------- Test helpers ----------

/// Seed a failure at `at` against `key`, to test window expiry without
/// sleeping.
#[cfg(test)]
pub(crate) fn seed_login_failure_for_test(key: &str, at: Instant) {
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    guard.bucket(key, Instant::now() - LOGIN_WINDOW).push(at);
}

/// Failures recorded for `key`, 0 with no bucket.
#[cfg(test)]
pub(crate) fn login_failure_count_for_test(key: &str) -> usize {
    let mut guard = LOGIN_FAILURES.lock().unwrap();
    guard.get_mut(key).map(|v| v.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests;
