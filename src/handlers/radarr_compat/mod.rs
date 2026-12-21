//! Radarr v3 API shim for Seerr (anime films), mounted under
//! `/radarr/api/v3/`.

use axum::{extract::State, http::Request, middleware::Next, response::Response};

use crate::AppState;

mod helpers;
mod movie;
mod queue;
mod system;
mod types;

pub use movie::{add_movie, execute_command, get_movie, list_movies, movie_lookup, update_movie};
pub use queue::queue;
pub use system::{
    create_tag, list_download_clients, list_tags, quality_profiles, root_folders, system_status,
};

// ── Authentication middleware ──────────────────────────────────────────────

/// [`crate::handlers::arr_auth::check_api_key`] for the Radarr key.
pub async fn require_api_key(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    crate::handlers::arr_auth::check_api_key(
        state,
        req,
        next,
        |cfg| (cfg.radarr_enabled, cfg.radarr_api_key.clone()),
        "Radarr",
    )
    .await
}

#[cfg(test)]
mod tests;
