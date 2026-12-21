//! Shared response helpers.
//!
//! With hx-boost on `<body>`, every link and form goes through htmx, which
//! follows a 3xx with `fetch` and swaps the destination into the form's
//! target: a page nested inside a page. So an htmx request gets `200` with
//! `HX-Redirect` (a real navigation), and a plain request the usual 303.

use std::borrow::Cow;

use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};

/// The page for an address no route has (`templates/not_found.html`).
#[derive(askama::Template)]
#[template(path = "not_found.html")]
struct NotFoundTemplate;

/// The router's fallback. A browser asking for a page gets a 404 page.
/// Everything else gets a bare 404: an API client reads the status, and
/// htmx does not swap a 4xx body in (`noSwap` in `base.html`).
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

/// [`htmx_aware_redirect`] for middleware, which has the request rather
/// than the `HxRequest` extractor. `HX-Request: true` (any case) is htmx.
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

/// The redirect every handler uses: `200` with `HX-Redirect` for an htmx
/// request, `303 See Other` otherwise. `url` is an absolute path with its
/// query values already percent-encoded.
pub fn htmx_aware_redirect(is_htmx: bool, url: &str) -> Response {
    // A URL the header type refuses (an unescaped control character) is
    // a logged 500 on both branches: a header-less 200 would leave a
    // boosted click stuck on its page.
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

/// `url` with every non-ASCII byte percent-encoded and everything else as
/// it is, so an already encoded URL passes through unchanged. Since `http`
/// 1.6 non-ASCII text is not a header value, and browsers read headers as
/// Latin-1 anyway.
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

/// `payload` as an `HX-Trigger` header value: its JSON with every
/// character outside printable ASCII written as a `\uXXXX` escape. Use it
/// for any payload carrying text Ryokan did not write (a release title, a
/// download client's error).
///
/// Browsers read headers as Latin-1 and `http` 1.6 refuses non-ASCII
/// values. JSON holds non-ASCII only inside strings, where the escape is
/// the same character, so `event.detail` reads back the original text.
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
        assert!(
            resp.headers().get("Location").is_none(),
            "HX-Redirect path must not also set Location — that would \
             prompt some htmx versions to follow the 3xx fetch-and-swap"
        );
    }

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

    /// A control character the caller forgot to escape is a visible 500,
    /// not a silent no-op.
    #[test]
    fn htmx_aware_redirect_returns_500_when_url_rejected_by_header_value() {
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

    /// Raw UTF-8 in a flash message goes out percent-encoded on both
    /// branches.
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

    /// `JSON.parse` on the header gives back the payload as built.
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
