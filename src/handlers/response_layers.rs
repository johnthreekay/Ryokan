//! Response compression and the cache policy of `/static`, built here
//! rather than inline in `main.rs` so tests can reach them.

use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use tower_http::CompressionLevel;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};

/// Brotli/gzip compression for every response. The series page and the
/// stylesheets are highly compressible and ship on every navigation;
/// a client that doesn't advertise support gets the body unchanged.
///
/// Archives are already gzip: re-encoding them wastes CPU on the slowest
/// responses the app serves and, until the download stream was fused,
/// tripped the layer's end-of-body re-poll into a panic. `font/woff2` is
/// compressed already too, and compressing it again also drops its
/// Content-Length. The predicate keeps the defaults (size floor, images,
/// SSE) and adds those two.
pub fn compression() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new()
        .br(true)
        .gzip(true)
        // One quality for every algorithm: brotli 5 is about 18% smaller
        // than the default 4 on the One Piece page for ~10 ms more, and
        // gzip moves from 6 to 5, which matters little as browsers ask for br.
        .quality(CompressionLevel::Precise(5))
        .compress_when(
            DefaultPredicate::new()
                .and(NotForContentType::new("application/gzip"))
                .and(NotForContentType::new("font/woff2")),
        )
}

const STAMPED: &str = "public, max-age=31536000, immutable";
const UNSTAMPED: &str = "public, max-age=3600";

/// The `Cache-Control` a `/static` response gets. The templates stamp
/// every script and stylesheet URL with `?v=<asset_version>`, drawn once
/// per process, so a URL with the current stamp never changes content
/// and is cached for a year. Anything else (fonts and license files
/// referenced from CSS, a stamp from before a restart) keeps an hour.
pub fn static_cache_control(query: Option<&str>, status: StatusCode) -> HeaderValue {
    let stamped = query.is_some_and(|q| {
        q.split('&')
            .any(|pair| pair.strip_prefix("v=") == Some(crate::asset_version()))
    });
    if stamped && (status.is_success() || status == StatusCode::NOT_MODIFIED) {
        HeaderValue::from_static(STAMPED)
    } else {
        HeaderValue::from_static(UNSTAMPED)
    }
}

/// `axum::middleware::from_fn` handler for `/static`: sets
/// [`static_cache_control`] unless the response carries its own.
pub async fn apply_static_cache_control(req: Request, next: Next) -> Response {
    let query = req.uri().query().map(str::to_owned);
    let mut response = next.run(req).await;
    let value = static_cache_control(query.as_deref(), response.status());
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(value);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use tower::ServiceExt;
    use tower_http::services::ServeDir;

    fn static_app(dir: &std::path::Path) -> Router {
        Router::new().nest_service(
            "/static",
            tower::ServiceBuilder::new()
                .layer(axum::middleware::from_fn(apply_static_cache_control))
                .service(ServeDir::new(dir)),
        )
    }

    async fn cache_control_for(app: &Router, uri: &str) -> (StatusCode, String) {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let value = response.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .to_string();
        (response.status(), value)
    }

    #[tokio::test]
    async fn only_the_current_stamp_is_cached_for_a_year() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), "console.log(1);").unwrap();
        let app = static_app(dir.path());
        let stamp = crate::asset_version();

        let stamped = cache_control_for(&app, &format!("/static/app.js?v={stamp}")).await;
        assert_eq!(stamped, (StatusCode::OK, STAMPED.to_string()));
        let among_others = cache_control_for(&app, &format!("/static/app.js?x=1&v={stamp}")).await;
        assert_eq!(among_others.1, STAMPED);

        for uri in [
            "/static/app.js".to_string(),
            "/static/app.js?v=000000000000".to_string(),
            format!("/static/app.js?v={stamp}0"),
            format!("/static/app.js?w={stamp}"),
        ] {
            assert_eq!(
                cache_control_for(&app, &uri).await,
                (StatusCode::OK, UNSTAMPED.to_string()),
                "{uri}"
            );
        }

        let missing = cache_control_for(&app, &format!("/static/gone.js?v={stamp}")).await;
        assert_eq!(missing, (StatusCode::NOT_FOUND, UNSTAMPED.to_string()));
    }

    async fn encoding_for(content_type: &'static str) -> Option<String> {
        let body = "x".repeat(4096);
        let app = Router::new()
            .route(
                "/",
                get(move || async move { ([(header::CONTENT_TYPE, content_type)], body) }),
            )
            .layer(compression());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ACCEPT_ENCODING, "br, gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        response
            .headers()
            .get(header::CONTENT_ENCODING)
            .map(|v| v.to_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn pages_are_compressed_and_fonts_and_archives_are_not() {
        assert_eq!(
            encoding_for("text/html; charset=utf-8").await.as_deref(),
            Some("br")
        );
        assert_eq!(encoding_for("font/woff2").await, None);
        assert_eq!(encoding_for("application/gzip").await, None);
    }
}
