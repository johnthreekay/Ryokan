//! autobrr API key rotation (`POST /settings/autobrr/regenerate-key`).
//! Separate from the settings saves so an accidental tab POST can't rotate
//! or wipe the key, which breaks every autobrr instance using the old one.

use axum::{extract::State, response::Response};
use axum_htmx::HxRequest;
use base64::Engine;
use rand::Rng;

use crate::AppState;
use crate::handlers::responses::htmx_aware_redirect;
use crate::models::config;
use crate::models::log::LogCategory;
use crate::services::logger;

/// A fresh 32-byte random key, base64url without padding (43 chars), so
/// it pastes cleanly into a header or a URL.
fn generate_key() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[utoipa::path(
    post,
    path = "/settings/autobrr/regenerate-key",
    tag = "Settings",
    summary = "Regenerate the autobrr webhook API key",
    description = "Mints a fresh 32-byte URL-safe random key and persists it on the config row. Existing autobrr deployments using the old key will start receiving 401 from `/api/webhook/autobrr` until reconfigured. Redirects back to the indexers tab.",
    responses(
        (status = 303, description = "Redirect back to the indexers tab"),
    ),
)]
pub async fn settings_autobrr_regenerate_key(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
) -> Response {
    // Read-modify-write of the whole row: under the settings lock, or a
    // concurrent save of another tab writes its stale copy over this.
    let _guard = super::CONFIG_WRITE_LOCK.lock().await;
    let mut cfg = match config::get_config(&state.db).await {
        Ok(Some(c)) => c,
        _ => {
            // No config row yet (fresh install).
            config::Config::default()
        }
    };
    cfg.autobrr_api_key = generate_key();
    if let Err(e) = config::save_config(&state.db, &cfg).await {
        logger::error(
            &state.db,
            LogCategory::System,
            "autobrr key rotation failed",
            &e.to_string(),
        )
        .await;
        return htmx_aware_redirect(
            is_htmx,
            "/settings?tab=indexers&err=autobrr+key+rotation+failed",
        );
    }
    logger::info(
        &state.db,
        LogCategory::System,
        "autobrr API key rotated",
        "",
    )
    .await;
    htmx_aware_redirect(
        is_htmx,
        "/settings?tab=indexers&msg=autobrr+key+regenerated",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_key_is_url_safe_and_43_chars() {
        let k = generate_key();
        // 32 bytes → 43 chars in URL_SAFE_NO_PAD encoding.
        assert_eq!(k.len(), 43);
        assert!(
            k.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "key must be URL-safe: {k}"
        );
    }

    #[test]
    fn successive_keys_are_distinct() {
        let a = generate_key();
        let b = generate_key();
        assert_ne!(a, b);
    }
}
