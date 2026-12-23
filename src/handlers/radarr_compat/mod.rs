//! Radarr v3 API shim (anime films), for the tools that talk to Radarr.
//! Mounted under the URL base `/radarr`, which they are configured with.

use axum::{
    Router,
    extract::State,
    http::Request,
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};

use crate::AppState;
use crate::handlers::arr_shared::{self, RADARR_VERSION, aliased};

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

/// Every route of the shim, behind its API key.
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/radarr/api", get(arr_shared::api_info))
        .route("/radarr/api/v3/system/status", get(system_status))
        .merge(aliased(
            &[
                "/radarr/api/v3/qualityprofile",
                "/radarr/api/v3/qualityProfile",
            ],
            get(quality_profiles),
        ))
        .merge(aliased(
            &["/radarr/api/v3/rootfolder", "/radarr/api/v3/rootFolder"],
            get(root_folders),
        ))
        .route("/radarr/api/v3/tag", get(list_tags).post(create_tag))
        .merge(aliased(
            &[
                "/radarr/api/v3/downloadclient",
                "/radarr/api/v3/downloadClient",
            ],
            get(list_download_clients),
        ))
        .route(
            "/radarr/api/v3/movie",
            get(list_movies).post(add_movie).put(update_movie),
        )
        .route("/radarr/api/v3/movie/{id}", get(get_movie))
        .route("/radarr/api/v3/movie/lookup", get(movie_lookup))
        .route("/radarr/api/v3/command", post(execute_command))
        .route("/radarr/api/v3/queue", get(queue))
        .layer(middleware::from_fn_with_state(state, require_api_key))
}

// ── Authentication middleware ──────────────────────────────────────────────

/// [`crate::handlers::arr_auth::check_api_key`] for the Radarr key.
pub async fn require_api_key(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let response = crate::handlers::arr_auth::check_api_key(
        state,
        req,
        next,
        |cfg| (cfg.radarr_enabled, cfg.radarr_api_key.clone()),
        "Radarr",
    )
    .await;
    arr_shared::with_version(response, RADARR_VERSION)
}

#[cfg(test)]
mod tests;
