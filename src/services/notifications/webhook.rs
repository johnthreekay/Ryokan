//! Generic webhook provider: POSTs the `NotificationEvent` JSON to a
//! user-configured URL (ntfy, Apprise, n8n, Home Assistant, ...).
//!
//! Wire shape:
//! - `POST <url>`, `Content-Type: application/json; charset=utf-8`
//! - `X-Ryokan-Delivery: <16-byte hex>` for receiver-side dedup.
//! - `X-Ryokan-Timestamp: <unix-seconds>`.
//! - `X-Ryokan-Event: <event-kind>`, to route without parsing the body.
//! - With a `secret`: `X-Ryokan-Signature: sha256=<hex>` over the body
//!   bytes as sent, and `X-Ryokan-Signature-V2: t=<ts>,sha256=<hex>`
//!   over `<timestamp>.<body>`.
//! - User headers last, overriding anything except `Content-Type` and
//!   the signatures.

use async_trait::async_trait;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use sha2::Sha256;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{
    NotificationEvent, NotificationProvider, SendError, TestSendResult, retry_after, truncate,
};

/// Notifications are small POSTs, usually to a local receiver.
const WEBHOOK_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Chars of a receiver's response body kept for the log. An error page
/// can be tens of KB of HTML.
const RESPONSE_BODY_LOG_CAP: usize = 256;

/// How many redirects one event is taken along.
const MAX_REDIRECTS: usize = 4;

/// Shared by the webhook and Discord senders. No cookie store.
///
/// It follows no redirect itself and sends no `Referer`: the address is
/// as secret as the headers (ntfy, Gotify and Home Assistant carry a
/// token in it, Discord in its path). reqwest's default follows any
/// host, drops only `Authorization` and cookies, and names the first
/// address in `Referer`, which would hand a custom `X-Api-Key` and the
/// token to wherever a redirect pointed. It also turns a 301 or 302 into
/// a GET with no body. [`post_event`] follows the ones that stay on the
/// receiver.
pub static WEBHOOK_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("Ryokan/0.1")
        .timeout(WEBHOOK_REQUEST_TIMEOUT)
        .pool_max_idle_per_host(8)
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("building the webhook reqwest client should not fail")
});

/// Whether `next` is the receiver `first` was sent to: the same host
/// and port, or the same host moving from plain HTTP to HTTPS on the
/// default ports (a proxy's upgrade). Another port is another service.
fn same_receiver(first: &reqwest::Url, next: &reqwest::Url) -> bool {
    if first.host_str() != next.host_str() {
        return false;
    }
    let same_origin = first.scheme() == next.scheme()
        && first.port_or_known_default() == next.port_or_known_default();
    let upgrade = first.scheme() == "http"
        && next.scheme() == "https"
        && first.port_or_known_default() == Some(80)
        && next.port_or_known_default() == Some(443);
    same_origin || upgrade
}

/// Whether the event is sent on to `next`, where a redirect points.
///
/// 307 and 308 ask for the same request again. A 301 or 302 does not say
/// so, but one to the same address is a proxy's move to HTTPS or a
/// trailing slash. One to another page is for a person, such as a
/// sign-in form, and a form can answer the event with a 200.
fn takes_the_event(status: u16, first: &reqwest::Url, next: &reqwest::Url) -> bool {
    let same_address = first.path().trim_end_matches('/') == next.path().trim_end_matches('/')
        && first.query() == next.query();
    same_receiver(first, next)
        && match status {
            307 | 308 => true,
            301 | 302 => same_address,
            _ => false,
        }
}

/// `notification_providers.config_json` for `kind = 'webhook'`.
///
/// `headers` is written as a JSON object (`{"X-Foo": "bar"}`) and kept
/// as a list in the object's order.
#[derive(Debug, Clone, Deserialize)]
pub struct WebhookConfig {
    pub url: String,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default, deserialize_with = "deserialize_headers")]
    pub headers: Vec<(String, String)>,
}

/// A JSON object (or null) into a list in document order.
fn deserialize_headers<'de, D>(deserializer: D) -> Result<Vec<(String, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{MapAccess, Visitor};
    use std::fmt;

    struct HeadersVisitor;
    impl<'de> Visitor<'de> for HeadersVisitor {
        type Value = Vec<(String, String)>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a JSON object of header name/value strings")
        }
        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = Vec::new();
            while let Some((k, v)) = map.next_entry::<String, String>()? {
                out.push((k, v));
            }
            Ok(out)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(Vec::new())
        }
        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(Vec::new())
        }
    }
    deserializer.deserialize_any(HeadersVisitor)
}

/// Run on save and in `from_row`, so a bad header name or value, or a
/// reserved name (`Content-Type`, `X-Ryokan-Signature*`), fails once
/// with a message instead of being dropped on every send.
pub fn validate_headers(headers: &[(String, String)]) -> Result<(), String> {
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if lower == "content-type" || lower.starts_with("x-ryokan-signature") {
            return Err(format!(
                "header {k:?} is reserved by Ryokan and can't be overridden \
                 (Content-Type and X-Ryokan-Signature are load-bearing)"
            ));
        }
        if HeaderName::try_from(k.as_str()).is_err() {
            return Err(format!("invalid header name {k:?}"));
        }
        // From the bytes, as when sent: `http` 1.6's string conversions
        // refuse non-ASCII text, which a saved value may hold.
        if HeaderValue::from_bytes(v.as_bytes()).is_err() {
            return Err(format!("invalid header value for {k:?}"));
        }
    }
    Ok(())
}

/// Requires an `http://` or `https://` URL with a host. Does not test
/// connectivity; that is the Test button's job.
pub fn validate_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("URL is empty".into());
    }
    // Require a literal `://`: the url crate accepts ambiguous shapes
    // such as `http:hook`, and their handling varies across versions.
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err("URL must start with http:// or https://".into());
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|e| format!("URL parse failed: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("unsupported scheme '{other}'; use http or https")),
    }
    if parsed.host_str().unwrap_or("").is_empty() {
        return Err("URL is missing a host".into());
    }
    Ok(())
}

/// One configured webhook destination.
pub struct WebhookProvider {
    id: i64,
    name: String,
    config: WebhookConfig,
}

impl WebhookProvider {
    pub fn new(id: i64, name: String, config: WebhookConfig) -> Self {
        Self { id, name, config }
    }

    /// From a `kind = 'webhook'` row. Validates the URL and headers
    /// again, for a hand-edited row that skipped the save checks.
    pub fn from_row(id: i64, name: String, config_json: &str) -> Result<Self, String> {
        let config: WebhookConfig = serde_json::from_str(config_json)
            .map_err(|e| format!("invalid webhook config_json: {e}"))?;
        validate_url(&config.url)?;
        validate_headers(&config.headers)?;
        Ok(Self::new(id, name, config))
    }
}

#[async_trait]
impl NotificationProvider for WebhookProvider {
    fn id(&self) -> i64 {
        self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn kind(&self) -> &'static str {
        "webhook"
    }

    fn receiver(&self) -> Option<&str> {
        Some(&self.config.url)
    }

    async fn send(&self, event: &NotificationEvent) -> Result<(), SendError> {
        let answer = post_event(&self.config, event).await?;
        if answer.status.is_success() {
            return Ok(());
        }
        let reason = format!(
            "receiver returned {} ({}): {}",
            answer.status.as_u16(),
            answer.status.canonical_reason().unwrap_or(""),
            answer.body
        );
        Err(if answer.status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            SendError::RateLimited {
                retry_after: answer.retry_after,
                reason,
            }
        } else {
            SendError::Failed(reason)
        })
    }
}

/// What the receiver answered.
struct Answer {
    status: reqwest::StatusCode,
    retry_after: Option<Duration>,
    /// Its body, cut for the log, or for a redirect that was not followed
    /// a sentence saying so.
    body: String,
}

/// Send one event, along with any redirect [`takes_the_event`] allows.
async fn post_event(config: &WebhookConfig, event: &NotificationEvent) -> Result<Answer, String> {
    let (body, headers) = build_request(event, config)?;
    let first = reqwest::Url::parse(&config.url).map_err(|e| format!("URL parse failed: {e}"))?;
    let mut url = first.clone();
    let mut followed = 0;
    loop {
        let response = match WEBHOOK_HTTP_CLIENT
            .post(url)
            .headers(headers.clone())
            .body(body.clone())
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) if e.is_timeout() => {
                return Err(format!(
                    "request timed out after {}s",
                    WEBHOOK_REQUEST_TIMEOUT.as_secs()
                ));
            }
            Err(e) => return Err(format!("transport error: {}", e.without_url())),
        };
        let status = response.status();
        let retry_after = retry_after(&response);
        let Some(next) = redirect_target(&response) else {
            let body = response.text().await.unwrap_or_default();
            return Ok(Answer {
                status,
                retry_after,
                body: truncate(&body, RESPONSE_BODY_LOG_CAP),
            });
        };
        if followed < MAX_REDIRECTS && takes_the_event(status.as_u16(), &first, &next) {
            followed += 1;
            url = next;
            continue;
        }
        // Only the host: the rest of the address can hold a token.
        return Ok(Answer {
            status,
            retry_after,
            body: format!(
                "it redirects to another address on {}, so the event was not delivered. Enter the address that accepts it",
                next.origin().ascii_serialization()
            ),
        });
    }
}

/// Where a redirect answer points. `None` for any other answer.
fn redirect_target(response: &reqwest::Response) -> Option<reqwest::Url> {
    if !response.status().is_redirection() {
        return None;
    }
    let location = response.headers().get(reqwest::header::LOCATION)?;
    response.url().join(location.to_str().ok()?).ok()
}

/// The body bytes and headers for one delivery, shared by `send` and
/// `send_test`. Headers go in with `HeaderMap::insert`, not the
/// builder's appending `.header`, so a user header replaces a built-in
/// one (`X-Ryokan-Event`) instead of sending both.
fn build_request(
    event: &NotificationEvent,
    config: &WebhookConfig,
) -> Result<(Vec<u8>, HeaderMap), String> {
    // Bytes, signed exactly as sent.
    let body = serde_json::to_vec(event).map_err(|e| format!("event serialization failed: {e}"))?;

    let delivery_id = mint_delivery_id();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(
        HeaderName::from_static("x-ryokan-delivery"),
        HeaderValue::from_str(&delivery_id).expect("hex delivery id is valid header value"),
    );
    headers.insert(
        HeaderName::from_static("x-ryokan-timestamp"),
        HeaderValue::from_str(&timestamp.to_string())
            .expect("decimal timestamp is valid header value"),
    );
    headers.insert(
        HeaderName::from_static("x-ryokan-event"),
        HeaderValue::from_static(event.kind()),
    );

    // GitHub's header shape, so receivers can use stock verifiers.
    if let Some(secret) = config.secret.as_deref().filter(|s| !s.is_empty()) {
        let sig = hmac_sha256_hex(secret.as_bytes(), &body);
        let value = format!("sha256={sig}");
        headers.insert(
            HeaderName::from_static("x-ryokan-signature"),
            HeaderValue::from_str(&value).expect("sha256= hex is valid header value"),
        );
        // The body-only signature doesn't cover the timestamp, so a
        // captured delivery can be replayed. V2 signs `<timestamp>.<body>`
        // (Stripe's shape); a receiver that checks it and rejects stale
        // timestamps is replay-proof. V1 stays for existing receivers.
        let mut signed = timestamp.to_string().into_bytes();
        signed.push(b'.');
        signed.extend_from_slice(&body);
        let v2 = format!(
            "t={timestamp},sha256={}",
            hmac_sha256_hex(secret.as_bytes(), &signed)
        );
        headers.insert(
            HeaderName::from_static("x-ryokan-signature-v2"),
            HeaderValue::from_str(&v2).expect("t=,sha256= is a valid header value"),
        );
    }

    // User headers last, never replacing `Content-Type` (receivers
    // expect JSON) or a signature (verification would fail with no
    // obvious cause). Names were validated on load; the `try_from` arms
    // only guard a hand-edited row.
    for (k, v) in &config.headers {
        let lower = k.to_ascii_lowercase();
        if lower == "content-type" || lower.starts_with("x-ryokan-signature") {
            tracing::warn!(
                "webhook: ignoring user override of reserved header {k:?} \
                 (Content-Type and X-Ryokan-Signature are load-bearing for the wire contract)"
            );
            continue;
        }
        let Ok(name) = HeaderName::try_from(k.as_str()) else {
            tracing::warn!("webhook: skipping invalid header name {k:?}");
            continue;
        };
        let Ok(value) = HeaderValue::from_bytes(v.as_bytes()) else {
            tracing::warn!("webhook: skipping invalid header value for {k:?}");
            continue;
        };
        headers.insert(name, value);
    }

    Ok((body, headers))
}

/// The Settings "Send test" button: one awaited send, outside the
/// per-event matrix, answering the receiver's status and truncated body.
pub async fn send_test(
    provider: &WebhookProvider,
    event: &NotificationEvent,
) -> Result<TestSendResult, String> {
    let answer = post_event(&provider.config, event).await?;
    Ok(TestSendResult {
        status: answer.status.as_u16(),
        body: answer.body,
    })
}

fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    type HmacSha256 = Hmac<Sha256>;
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(msg);
    hex::encode(mac.finalize().into_bytes())
}

fn mint_delivery_id() -> String {
    // 16 random bytes: unique enough for receiver-side dedup.
    let bytes: [u8; 16] = rand::random();
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_url_accepts_http_and_https() {
        validate_url("http://example.com/hook").unwrap();
        validate_url("https://example.com/hook?token=abc").unwrap();
    }

    #[test]
    fn validate_url_rejects_non_http_schemes() {
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("ftp://ftp.example.com/").is_err());
        assert!(validate_url("gopher://example.com").is_err());
    }

    #[test]
    fn validate_url_rejects_missing_scheme_and_empty_host() {
        assert!(validate_url("").is_err());
        assert!(validate_url("not-a-url").is_err());
        // `http:///hook` is not tested: some url versions give it a host.
        assert!(validate_url("http:hook").is_err());
    }

    #[test]
    fn config_deserializes_minimal_shape() {
        let cfg: WebhookConfig =
            serde_json::from_str(r#"{"url":"https://example.com/hook"}"#).unwrap();
        assert_eq!(cfg.url, "https://example.com/hook");
        assert!(cfg.secret.is_none());
        assert!(cfg.headers.is_empty());
    }

    #[test]
    fn config_deserializes_with_secret_and_headers() {
        let cfg: WebhookConfig = serde_json::from_str(
            r#"{
                "url": "https://example.com/hook",
                "secret": "shh",
                "headers": {"X-A": "1", "X-B": "2"}
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.secret.as_deref(), Some("shh"));
        // Tuple-list preserves the JSON document's natural order.
        assert_eq!(cfg.headers.len(), 2);
        assert_eq!(cfg.headers[0], ("X-A".into(), "1".into()));
        assert_eq!(cfg.headers[1], ("X-B".into(), "2".into()));
    }

    #[test]
    fn config_deserializes_with_null_or_missing_headers() {
        // A cleared field may send `null`, another save path omits the
        // key: both are an empty list.
        let omitted: WebhookConfig =
            serde_json::from_str(r#"{"url":"https://example.com/x"}"#).unwrap();
        assert!(omitted.headers.is_empty());
        let null_form: WebhookConfig =
            serde_json::from_str(r#"{"url":"https://example.com/x","headers":null}"#).unwrap();
        assert!(null_form.headers.is_empty());
    }

    #[test]
    fn the_v2_signature_covers_the_timestamp() {
        // The body-only signature let a captured delivery be replayed
        // with any timestamp. V2 is over `<timestamp>.<body>`.
        let event = NotificationEvent::IndexerDown {
            indexer_name: "idx".into(),
            reason: "down".into(),
        };
        let config = WebhookConfig {
            url: "https://hooks.example/in".into(),
            secret: Some("s3cret".into()),
            headers: Vec::new(),
        };
        let (body, headers) = build_request(&event, &config).unwrap();
        let ts = headers["x-ryokan-timestamp"].to_str().unwrap();
        let v2 = headers["x-ryokan-signature-v2"].to_str().unwrap();
        let mut signed = format!("{ts}.").into_bytes();
        signed.extend_from_slice(&body);
        assert_eq!(
            v2,
            format!("t={ts},sha256={}", hmac_sha256_hex(b"s3cret", &signed))
        );
        // The original header is unchanged for existing receivers.
        assert_eq!(
            headers["x-ryokan-signature"].to_str().unwrap(),
            format!("sha256={}", hmac_sha256_hex(b"s3cret", &body))
        );
        assert!(validate_headers(&[("X-Ryokan-Signature-V2".into(), "x".into())]).is_err());
    }

    #[test]
    fn hmac_sha256_hex_matches_known_test_vector() {
        // RFC 4231 test case 1: key = 0x0b * 20, msg = "Hi There".
        let key = [0x0b_u8; 20];
        let msg = b"Hi There";
        let got = hmac_sha256_hex(&key, msg);
        assert_eq!(
            got, "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            "HMAC-SHA256 RFC 4231 test case 1 must hold"
        );
    }

    #[test]
    fn a_redirect_stays_on_the_receiver_it_was_sent_to() {
        let url = |s: &str| reqwest::Url::parse(s).unwrap();
        let first = url("http://ntfy.lan/topic?token=t");
        assert!(same_receiver(&first, &url("http://ntfy.lan/topic/")));
        assert!(same_receiver(&first, &url("https://ntfy.lan/topic")));
        assert!(!same_receiver(&first, &url("http://other.lan/topic")));
        assert!(!same_receiver(&first, &url("http://ntfy.lan:8080/topic")));
        assert!(!same_receiver(&first, &url("https://ntfy.lan:8443/topic")));
        // Never back down from HTTPS to plain HTTP.
        let secure = url("https://ntfy.lan/topic");
        assert!(!same_receiver(&secure, &url("http://ntfy.lan/topic")));
        assert!(!same_receiver(&secure, &url("http://ntfy.lan:443/topic")));
    }

    #[test]
    fn a_redirect_takes_the_event_only_where_it_still_goes_to_the_receiver() {
        let url = |s: &str| reqwest::Url::parse(s).unwrap();
        let first = url("http://ntfy.lan/topic?auth=t");
        let moved = url("https://ntfy.lan/topic?auth=t");
        let slash = url("http://ntfy.lan/topic/?auth=t");
        let sign_in = url("http://ntfy.lan/login?rd=/topic");
        for status in [301, 302] {
            assert!(takes_the_event(status, &first, &moved), "{status}");
            assert!(takes_the_event(status, &first, &slash), "{status}");
            assert!(!takes_the_event(status, &first, &sign_in), "{status}");
        }
        // These two ask for the same request at the other address.
        for status in [307, 308] {
            assert!(takes_the_event(status, &first, &moved), "{status}");
            assert!(takes_the_event(status, &first, &sign_in), "{status}");
        }
        // "See the result over there": nothing is to be sent again.
        assert!(!takes_the_event(303, &first, &slash));
        assert!(!takes_the_event(
            301,
            &first,
            &url("https://sso.lan/topic?auth=t")
        ));
        assert!(!takes_the_event(
            308,
            &first,
            &url("https://sso.lan/topic?auth=t")
        ));
    }

    #[test]
    fn from_row_rejects_invalid_config_json() {
        let r = WebhookProvider::from_row(1, "n".into(), "{not valid json");
        assert!(r.is_err());
    }

    #[test]
    fn from_row_rejects_invalid_url_in_config() {
        // A hand-edited row that skipped the save checks.
        let r = WebhookProvider::from_row(1, "n".into(), r#"{"url":"file:///etc/passwd"}"#);
        assert!(r.is_err());
    }

    #[test]
    fn validate_headers_accepts_normal_user_headers() {
        validate_headers(&[
            ("Authorization".into(), "Bearer abc".into()),
            ("X-Custom-Tag".into(), "ryokan-prod".into()),
        ])
        .unwrap();
    }

    #[test]
    fn validate_headers_rejects_invalid_name_bytes() {
        assert!(validate_headers(&[(":invalid:".into(), "ok".into())]).is_err());
        assert!(validate_headers(&[("with space".into(), "ok".into())]).is_err());
    }

    #[test]
    fn validate_headers_rejects_invalid_value_bytes() {
        // CR/LF in a value would allow request smuggling.
        assert!(validate_headers(&[("X-A".into(), "line1\r\nline2".into())]).is_err());
    }

    #[test]
    fn a_header_value_outside_ascii_is_accepted_and_sent_as_its_bytes() {
        // `http` 1.6's string conversions refuse it; a value saved
        // under 1.5 must keep validating and going out.
        let headers = vec![("X-Source".to_string(), "旅館".to_string())];
        validate_headers(&headers).unwrap();
        let event = NotificationEvent::IndexerDown {
            indexer_name: "idx".into(),
            reason: "down".into(),
        };
        let config = WebhookConfig {
            url: "https://hooks.example/in".into(),
            secret: None,
            headers,
        };
        let (_, sent) = build_request(&event, &config).unwrap();
        assert_eq!(sent["x-source"].as_bytes(), "旅館".as_bytes());
    }

    #[test]
    fn validate_headers_rejects_reserved_names() {
        assert!(validate_headers(&[("Content-Type".into(), "text/plain".into())]).is_err());
        assert!(validate_headers(&[("content-type".into(), "text/plain".into())]).is_err());
        assert!(validate_headers(&[("X-Ryokan-Signature".into(), "sha256=00".into())]).is_err());
        assert!(validate_headers(&[("x-ryokan-signature".into(), "sha256=00".into())]).is_err());
    }

    #[test]
    fn from_row_rejects_invalid_header_in_config() {
        let r = WebhookProvider::from_row(
            1,
            "n".into(),
            r#"{"url":"https://example.com/x","headers":{"X-Ryokan-Signature":"forged"}}"#,
        );
        assert!(r.is_err());
    }

    #[test]
    fn mint_delivery_id_returns_32_hex_chars() {
        let id = mint_delivery_id();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn mint_delivery_id_is_collision_avoidant() {
        let ids: std::collections::HashSet<_> = (0..1000).map(|_| mint_delivery_id()).collect();
        assert_eq!(ids.len(), 1000);
    }
}
