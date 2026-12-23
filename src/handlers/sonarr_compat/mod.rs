//! Sonarr v3 API compatibility layer, for the tools that talk to Sonarr.

use axum::{
    Router,
    extract::State,
    http::Request,
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};

use crate::AppState;
use crate::handlers::arr_shared::{self, SONARR_VERSION, aliased};

mod helpers;
mod queue;
mod series;
mod system;
mod types;

pub use queue::queue;
pub use series::{
    add_series, execute_command, get_series, list_series, series_lookup, update_series,
};
pub use system::{
    create_tag, language_profiles, list_download_clients, list_tags, quality_profiles,
    root_folders, system_status,
};

/// Every route of the shim, behind its API key.
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/api", get(arr_shared::api_info))
        .route("/api/v3/system/status", get(system_status))
        .merge(aliased(
            &["/api/v3/qualityprofile", "/api/v3/qualityProfile"],
            get(quality_profiles),
        ))
        .merge(aliased(
            &["/api/v3/rootfolder", "/api/v3/rootFolder"],
            get(root_folders),
        ))
        .merge(aliased(
            &["/api/v3/languageprofile", "/api/v3/languageProfile"],
            get(language_profiles),
        ))
        .route("/api/v3/tag", get(list_tags).post(create_tag))
        .merge(aliased(
            &["/api/v3/downloadclient", "/api/v3/downloadClient"],
            get(list_download_clients),
        ))
        // Bazarr asks for the list with a slash at the end.
        .merge(aliased(
            &["/api/v3/series", "/api/v3/series/"],
            get(list_series).post(add_series).put(update_series),
        ))
        .route("/api/v3/series/{id}", get(get_series))
        .route("/api/v3/series/lookup", get(series_lookup))
        .route("/api/v3/command", post(execute_command))
        // Seerr's download-sync job reads this every minute.
        .route("/api/v3/queue", get(queue))
        .layer(middleware::from_fn_with_state(state, require_api_key))
}

// ── Authentication middleware ──────────────────────────────────────────────

/// [`crate::handlers::arr_auth::check_api_key`] against the Sonarr key.
pub async fn require_api_key(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let response = crate::handlers::arr_auth::check_api_key(
        state,
        req,
        next,
        |cfg| (cfg.sonarr_enabled, cfg.sonarr_api_key.clone()),
        "Sonarr",
    )
    .await;
    arr_shared::with_version(response, SONARR_VERSION)
}

#[cfg(test)]
mod tests;
