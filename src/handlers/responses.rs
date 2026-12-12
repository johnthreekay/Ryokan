//! Shared response helpers — Phase C of the hx-boost rollout plan.
//!
//! ## Why this module exists
//!
//! Once `hx-boost="true"` lands on `<body>` (Phase D), every plain
//! `<a>` click and every plain `<form>` submission goes through htmx.
//! htmx 2.x's default behavior on a 3xx response is to follow it via
//! `fetch`, then swap the destination's HTML into the form's
//! `hx-target` (or the boost-default body target). That produces a
//! nested-page render: the destination renders correctly but ends up
//! inside the form-target's parent, creating duplicate `<h2>` /
//! `<nav>` markers and a broken layout.
//!
//! The fix is to detect HTMX requests via the `HxRequest` extractor
//! and return `200 OK` with an `HX-Redirect: <url>` header. htmx
//! intercepts that header and does a real client-side `window.location`
//! navigation, which boost then handles correctly. Non-HTMX requests
//! get the standard 303 so the no-JS progressive-enhancement path
//! still works.
//!
//! Single canonical implementation here keeps the per-handler
//! boilerplate consistent. Existing per-tab helpers like
//! `handlers::settings::indexers::error_redirect` were the prototype;
//! this module collapses them into one shape.

use std::borrow::Cow;

use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};

/// The page for an address no route has (`templates/not_found.html`).
#[derive(askama::Template)]
#[template(path = "not_found.html")]
struct NotFoundTemplate;

/// The router's fallback: an address no route has. A browser asking
/// for a page gets one that says so, where it used to get a 404 with
/// an empty body, a blank tab. Everything else keeps the bare 404: an
/// API client reads the status, and an htmx request does not swap a
/// 4xx body in (`noSwap` in `base.html`).
pub async fn not_found(req: axum::extract::Request) -> Response {
    use askama::Template;

    let path = req.uri().path();
    let is_htmx = req
        .headers()
        .get("HX-Request")
        .is_some_and(|v| v.as_bytes() == b"true");
    let wants_a_page = req.method() == axum::http::Method::GET
        && !is_htmx
        && !path.starts_with("/api/")
        && !path.starts_with("/radarr/api/");
    if !wants_a_page {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        StatusCode::NOT_FOUND,
        axum::response::Html(NotFoundTemplate.render().unwrap_or_default()),
    )
        .into_response()
}

/// HTMX-aware redirect for middleware that holds a [`Request`]
/// rather than the [`HxRequest`] extractor. Reads the `HX-Request`
/// header directly. Used by the `require_auth` middleware so a
/// session-expired boosted nav lands on `/login` cleanly instead
/// of nesting the login page inside the prior page's layout.
///
/// htmx sets `HX-Request: true` on every hx-* / hx-boost request;
/// any other value (or absent) falls through to the plain 303.
pub fn htmx_aware_redirect_from_req(
    req: &axum::http::Request<axum::body::Body>,
    url: &str,
) -> Response {
    let is_htmx = req
        .headers()
        .get("HX-Request")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    htmx_aware_redirect(is_htmx, url)
}

/// HTMX-aware redirect. Returns:
///   - HTMX request → `200 OK` with `HX-Redirect: <url>` header,
///     empty body. htmx triggers a real `window.location` navigation
///     so boosted callers don't try to inline-swap the destination
///     page's HTML into the requesting form's target.
///   - Plain request → `303 See Other` with `Location: <url>`. The
///     no-JS form-POST path still gets a normal redirect.
///
/// Use this in every form-POST handler that returns a redirect on
/// either success or error. Pass `is_htmx` from the `HxRequest`
/// extractor; pass the absolute path (e.g. `/settings?tab=indexers&err=...`)
/// as `url`. The url should already be percent-encoded if it contains
/// query-string values that came from user input.
pub fn htmx_aware_redirect(is_htmx: bool, url: &str) -> Response {
    // One value for both answers. A URL the header type refuses is
    // almost always an ASCII control character (newline, CR, null) the
    // caller forgot to escape. It surfaces as a 500, which the user
    // notices and the log names: a header-less 200 would leave a
    // boosted click stuck on its page. (`Redirect::to` answers such a
    // URL with a 500 of its own, with no log line.)
    let url = ascii_url(url);
    let value = match HeaderValue::from_str(&url) {
        Ok(value) => value,
        Err(e) => {
            tracing::warn!(
                url = %url,
                error = %e,
                "htmx_aware_redirect: the URL is not a header value. \
                 The caller built a malformed URL, most likely with an \
                 unescaped control character in a flash-message value. \
                 Returning 500 so the bug surfaces to the user."
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if is_htmx {
        let mut resp = Response::new(axum::body::Body::empty());
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut().insert("HX-Redirect", value);
        resp
    } else {
        // The value it builds is the one checked above.
        Redirect::to(&url).into_response()
    }
}

/// `url` with every non-ASCII byte percent-encoded (`%XX`, the bytes
/// of its UTF-8) and everything else as it is, so a URL that is
/// already encoded passes through unchanged.
///
/// A caller that put a title or a path into a flash message without
/// encoding it sent raw UTF-8 in the header. The browser hands a
/// response header to htmx as Latin-1, so `HX-Redirect` arrived as
/// mojibake, and since `http` 1.6 text holding a non-ASCII character
/// is not a header value at all (`HeaderValue::from_str`, `parse` and
/// `TryFrom<&str>` refuse it): both answers became a 500. The encoded
/// form is the same address.
fn ascii_url(url: &str) -> Cow<'_, str> {
    if url.is_ascii() {
        return Cow::Borrowed(url);
    }
    let mut out = String::with_capacity(url.len() + 16);
    for byte in url.bytes() {
        if byte.is_ascii() {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    Cow::Owned(out)
}

/// `payload` as the value of an `HX-Trigger` header: its JSON with
/// every character outside printable ASCII written as a `\uXXXX`
/// escape. Use it for any payload that carries text Ryokan did not
/// write (a release title, a download client's error).
///
/// A header is bytes, which the browser hands to htmx as Latin-1, so
/// a Japanese title sent as raw UTF-8 reached the toast as mojibake,
/// and since `http` 1.6 such text is refused as a header value (the
/// two Test buttons then fell back to a bare event name and showed an
/// empty toast). JSON holds non-ASCII only inside strings, where the
/// escape is the same character, so `event.detail` gets the text as it
/// was written.
pub fn hx_trigger_value(payload: &serde_json::Value) -> HeaderValue {
    let json = payload.to_string();
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        // serde_json escapes the control characters below 0x20 itself;
        // DEL is the one ASCII character left that a header refuses.
        if c.is_ascii() && c != '\u{7f}' {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    HeaderValue::from_str(&out).expect("printable ASCII is a header value")
}

/// The longest message an `HX-Trigger` payload carries, in characters.
/// A proxy refuses a response whose headers outgrow its buffer (nginx:
/// 4 or 8 KB, "upstream sent too big header"), and a download client's
/// error can be a whole HTML page. Escaped, a character is up to twelve
/// bytes, so this stays under 4 KB whatever the text.
pub const TRIGGER_MESSAGE_MAX_CHARS: usize = 300;

/// `message` as it goes into an `HX-Trigger` payload: whole when it
/// fits `TRIGGER_MESSAGE_MAX_CHARS`, else its start and an ellipsis.
pub fn trigger_message(message: &str) -> Cow<'_, str> {
    match message.char_indices().nth(TRIGGER_MESSAGE_MAX_CHARS) {
        None => Cow::Borrowed(message),
        Some((cut, _)) => Cow::Owned(format!("{}…", &message[..cut])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HTMX path: empty body, 200 OK, `HX-Redirect` header carries
    /// the destination URL. The header value is what htmx reads to
    /// trigger the client-side navigation.
    #[test]
    fn htmx_aware_redirect_emits_hx_redirect_header_on_htmx_request() {
        let url = "/settings?tab=indexers&err=Save+failed";
        let resp = htmx_aware_redirect(true, url);
        assert_eq!(resp.status(), StatusCode::OK);
        let header = resp
            .headers()
            .get("HX-Redirect")
            .expect("HX-Redirect header present")
            .to_str()
            .expect("header is ASCII");
        assert_eq!(header, url);
        // Should NOT carry a Location header; htmx ignores 3xx
        // responses for hx-* requests.
        assert!(
            resp.headers().get("Location").is_none(),
            "HX-Redirect path must not also set Location — that would \
             prompt some htmx versions to follow the 3xx fetch-and-swap"
        );
    }

    /// Non-HTMX path: standard 303 redirect, `Location` header set.
    /// Keeps the form-POST progressive-enhancement path working.
    #[test]
    fn htmx_aware_redirect_emits_303_on_plain_request() {
        let url = "/settings?tab=indexers&msg=Saved";
        let resp = htmx_aware_redirect(false, url);
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let header = resp
            .headers()
            .get("Location")
            .expect("Location header present")
            .to_str()
            .expect("ascii");
        assert_eq!(header, url);
        assert!(
            resp.headers().get("HX-Redirect").is_none(),
            "303 path must not set HX-Redirect — that's only for the \
             HXRequest=true branch"
        );
    }

    /// Edge case: a URL containing an ASCII control character
    /// (newline, CR, null) — `HeaderValue` rejects those. It should
    /// never happen via legitimate callers since `urlencoding::encode`
    /// escapes them, but we don't want the boosted click to silently
    /// no-op if one slips through, so the helper returns 500 on both
    /// branches to surface the caller bug visibly.
    #[test]
    fn htmx_aware_redirect_returns_500_when_url_rejected_by_header_value() {
        // ASCII LF (0x0A) is rejected by HeaderValue — it's the
        // CRLF-injection guard in hyper/http. Real-world trigger is
        // a caller that built a redirect URL by string-concatenating
        // an unescaped log message.
        let url = "/settings?tab=indexers&err=line1\nline2";
        let resp = htmx_aware_redirect(true, url);
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "rejected URL must surface as 500 (visible to user, logged on server) \
             — both `HX-Redirect` AND `Redirect::to` reject the same input, so a \
             header-less 200 silent no-op was the only quieter alternative"
        );
        assert!(
            resp.headers().get("HX-Redirect").is_none(),
            "fallback path can't set HX-Redirect (the parse just failed)"
        );
    }

    /// A URL with raw UTF-8 in it (a title or a path a caller put into
    /// a flash message unencoded) goes out percent-encoded on both
    /// branches. Under `http` 1.5 the raw bytes went into the header,
    /// which htmx read as Latin-1; under 1.6 both branches answered
    /// 500.
    #[test]
    fn a_url_with_non_ascii_text_is_percent_encoded_on_both_branches() {
        let url = "/settings?tab=indexers&err=漢字 failed";
        let encoded = "/settings?tab=indexers&err=%E6%BC%A2%E5%AD%97 failed";

        let resp = htmx_aware_redirect(true, url);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("HX-Redirect").unwrap(), encoded);

        let resp = htmx_aware_redirect(false, url);
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers().get("Location").unwrap(), encoded);

        // The encoded form is the same address: decoded, the query
        // holds the text as it was written.
        assert_eq!(urlencoding::decode("%E6%BC%A2%E5%AD%97").unwrap(), "漢字");
    }

    /// Only non-ASCII bytes are touched, so a URL a caller already
    /// encoded is not encoded a second time.
    #[test]
    fn an_already_encoded_url_passes_through_unchanged() {
        let url = "/search?q=%E9%80%B2%E6%92%83&msg=50%25+done";
        assert_eq!(ascii_url(url), url);
        let resp = htmx_aware_redirect(false, url);
        assert_eq!(resp.headers().get("Location").unwrap(), url);
    }

    /// A pin, not a regression test: the plain branch answered 500 for
    /// such a URL before too, through `Redirect::to`.
    #[test]
    fn a_control_character_is_a_500_on_the_plain_branch_too() {
        let resp = htmx_aware_redirect(false, "/settings?err=line1\nline2");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(resp.headers().get("Location").is_none());
    }

    /// A long message is cut, and its header stays under what a proxy
    /// buffers, whatever characters it holds.
    #[test]
    fn a_trigger_message_is_cut_to_its_limit() {
        assert_eq!(trigger_message("Connected: v5"), "Connected: v5");
        let exactly = "é".repeat(TRIGGER_MESSAGE_MAX_CHARS);
        assert_eq!(trigger_message(&exactly), exactly.as_str());

        // An astral character costs the most once escaped: two
        // `\uXXXX` units.
        let page = "🎉".repeat(5_000);
        let cut = trigger_message(&page);
        assert_eq!(cut.chars().count(), TRIGGER_MESSAGE_MAX_CHARS + 1);
        assert!(cut.ends_with('…'));
        let header = hx_trigger_value(&serde_json::json!({ "e": { "message": cut } }));
        assert!(header.len() < 4096, "{}", header.len());
    }

    /// What the listener gets back from `JSON.parse` is the payload as
    /// it was built, whatever characters its text holds.
    #[test]
    fn an_hx_trigger_value_is_ascii_and_reads_back_as_the_payload() {
        let payload = serde_json::json!({
            "ryokan-indexer-test-result": {
                "ok": true,
                // Kana, kanji, an astral character (two UTF-16 units),
                // a quote, a newline and DEL.
                "message": "First: [SubsPlease] 葬送のフリーレン - 01 🎉 \"x\"\n\u{7f}",
            }
        });
        let value = hx_trigger_value(&payload);
        let text = value.to_str().expect("visible ASCII only");
        assert!(text.bytes().all(|b| (0x20..0x7f).contains(&b)), "{text}");
        assert!(
            text.contains("\\u846c"),
            "葬 is written as its escape: {text}"
        );
        assert!(text.contains("\\ud83c\\udf89"), "a surrogate pair: {text}");
        let back: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(back, payload);
    }

    /// A payload of numbers and plain words is its own JSON.
    #[test]
    fn an_ascii_payload_is_left_as_it_is() {
        let payload = serde_json::json!({ "ryokan-x": { "ok": false, "n": 3 } });
        assert_eq!(
            hx_trigger_value(&payload).to_str().unwrap(),
            payload.to_string()
        );
    }

    /// `htmx_aware_redirect_from_req` reads the `HX-Request` header.
    /// `true` (case-insensitive) → HX-Redirect path. Anything else
    /// → 303. Pin both branches.
    #[test]
    fn htmx_aware_redirect_from_req_reads_hx_request_header() {
        let req = axum::http::Request::builder()
            .header("HX-Request", "true")
            .body(axum::body::Body::empty())
            .expect("build request");
        let resp = htmx_aware_redirect_from_req(&req, "/login");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get("HX-Redirect").is_some());
    }

    #[test]
    fn htmx_aware_redirect_from_req_falls_through_when_header_absent() {
        let req = axum::http::Request::builder()
            .body(axum::body::Body::empty())
            .expect("build request");
        let resp = htmx_aware_redirect_from_req(&req, "/login");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(resp.headers().get("HX-Redirect").is_none());
    }

    #[test]
    fn htmx_aware_redirect_from_req_handles_case_insensitive_true() {
        let req = axum::http::Request::builder()
            .header("HX-Request", "TRUE")
            .body(axum::body::Body::empty())
            .expect("build request");
        let resp = htmx_aware_redirect_from_req(&req, "/login");
        assert_eq!(resp.status(), StatusCode::OK);
    }
}

#[cfg(test)]
mod not_found_tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;

    async fn answer(method: &str, uri: &str, htmx: bool) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri);
        if htmx {
            req = req.header("HX-Request", "true");
        }
        let resp = not_found(req.body(Body::empty()).unwrap()).await;
        let status = resp.status();
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// A browser asking for a page that does not exist gets a page
    /// that says so (it was a 404 with nothing in it, a blank tab).
    /// An API client and an htmx request keep the bare status.
    #[tokio::test]
    async fn an_unknown_address_is_a_page_for_a_browser_and_a_bare_404_otherwise() {
        let (status, body) = answer("GET", "/nope", false).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("There is no page at this address."), "{body}");
        assert!(body.contains(r#"href="/""#), "{body}");

        for (method, uri, htmx) in [
            ("GET", "/api/nope", false),
            ("GET", "/radarr/api/v3/nope", false),
            ("POST", "/nope", false),
            ("GET", "/nope", true),
        ] {
            let (status, body) = answer(method, uri, htmx).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
            assert!(body.is_empty(), "{method} {uri}: {body}");
        }
    }
}
