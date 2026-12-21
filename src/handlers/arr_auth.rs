//! Shared API-key middleware for the Sonarr/Radarr compatibility shims.
use axum::{
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::AppState;
use crate::models::config::{self, Config};

/// Check a shim request's key (`X-Api-Key` header or percent-encoded
/// `?apikey=`) against the configured one. `extract` returns
/// `(enabled, api_key)` from `Config`; `label` names the shim in error
/// bodies and the wrong-key throttle.
pub async fn check_api_key<F>(
    state: AppState,
    req: Request<axum::body::Body>,
    next: Next,
    extract: F,
    label: &str,
) -> Response
where
    F: FnOnce(&Config) -> (bool, String),
{
    // A failed or missing config load is a 503 with Retry-After: a 500
    // makes Seerr mark the indexer broken and back off for a long time.
    let cfg = match config::get_config(&state.db).await {
        Ok(Some(c)) => c,
        Ok(None) | Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(axum::http::header::RETRY_AFTER, "5")],
                "Ryokan config not yet available",
            )
                .into_response();
        }
    };

    let (enabled, expected) = extract(&cfg);
    // A placeholder from a restored sanitized backup is "no key".
    if !enabled || expected.is_empty() || crate::services::sanitize::is_placeholder(&expected) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{} API compatibility layer is disabled", label),
        )
            .into_response();
    }

    // The query value is percent-decoded: Seerr encodes `+`, `=`, `&` and
    // `%`, all legal in a key, and a raw compare would reject those keys.
    let api_key = req
        .headers()
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| {
            let query_str = req.uri().query().unwrap_or("");
            query_str.split('&').find_map(|pair| {
                let (key, val) = pair.split_once('=')?;
                if key == "apikey" {
                    Some(urlencoding::decode(val).ok()?.into_owned())
                } else {
                    None
                }
            })
        });

    if crate::handlers::auth::api_key_throttled(&req, label) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::RETRY_AFTER, "60")],
            "Too many wrong API keys; wait a minute",
        )
            .into_response();
    }
    // Constant time, so the compare is never a timing oracle.
    let valid = match &api_key {
        Some(key) => bool::from(subtle::ConstantTimeEq::ct_eq(
            key.as_bytes(),
            expected.as_bytes(),
        )),
        None => false,
    };
    if valid {
        next.run(req).await
    } else {
        crate::handlers::auth::api_key_failed(&req, label);
        (StatusCode::UNAUTHORIZED, "Invalid or missing API key").into_response()
    }
}
