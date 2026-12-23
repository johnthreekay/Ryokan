//! Radarr v3 API shim (anime films), for the tools that talk to Radarr.
//! Mounted under the URL base `/radarr`, which they are configured with.

use axum::{
    Router,
    extract::State,
    http::Request,
    middleware::{self, Next},
    response::Response,
    routing::get,
};

use crate::AppState;
use crate::handlers::arr_shared::{self, RADARR_VERSION, aliased};
use crate::handlers::arr_system;

mod helpers;
mod history;
mod movie;
mod queue;
mod system;
mod types;

use history::history;
pub use movie::{
    add_movie, execute_command, get_movie, list_movies, movie_lookup, parse, update_movie,
};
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
        .route("/radarr/api/v3/history", get(history))
        .route("/radarr/api/v3/parse", get(parse))
        .route("/radarr/api/v3/filesystem", get(arr_system::filesystem))
        .merge(aliased(
            &[
                "/radarr/api/v3/MediaCover/{id}/{file}",
                "/radarr/api/v3/mediacover/{id}/{file}",
            ],
            get(arr_system::media_cover),
        ))
        .merge(aliased(
            &["/radarr/api/v3/diskspace", "/radarr/api/v3/diskSpace"],
            get(arr_system::disk_space),
        ))
        .route(
            "/radarr/api/v3/command",
            get(arr_system::list_commands).post(execute_command),
        )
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
