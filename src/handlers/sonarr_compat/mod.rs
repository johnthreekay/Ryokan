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
use crate::handlers::arr_system;

mod episode;
mod helpers;
mod history;
mod indexer;
mod queue;
mod release;
mod schedule;
mod series;
mod system;
mod types;

use episode::{get_episode, list_episode_files, list_episodes};
use history::history;
use indexer::{
    add_indexer, delete_indexer, get_indexer, indexer_schema, list_indexers, test_indexer,
    update_indexer,
};
pub use queue::queue;
use queue::queue_details;
use release::{parse, push_release};
use schedule::{calendar, wanted_missing};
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
        // Prowlarr's sync.
        .route("/api/v3/indexer", get(list_indexers).post(add_indexer))
        .route(
            "/api/v3/indexer/{id}",
            get(get_indexer).put(update_indexer).delete(delete_indexer),
        )
        .route("/api/v3/indexer/schema", get(indexer_schema))
        .route("/api/v3/indexer/test", post(test_indexer))
        // Bazarr asks for the list with a slash at the end.
        .merge(aliased(
            &["/api/v3/series", "/api/v3/series/"],
            get(list_series).post(add_series).put(update_series),
        ))
        .route("/api/v3/series/{id}", get(get_series))
        .route("/api/v3/series/lookup", get(series_lookup))
        .route("/api/v3/episode", get(list_episodes))
        .route("/api/v3/episode/{id}", get(get_episode))
        .merge(aliased(
            &["/api/v3/episodefile", "/api/v3/episodeFile"],
            get(list_episode_files),
        ))
        .route("/api/v3/history", get(history))
        .route("/api/v3/filesystem", get(arr_system::filesystem))
        .merge(aliased(
            &[
                "/api/v3/MediaCover/{id}/{file}",
                "/api/v3/mediacover/{id}/{file}",
            ],
            get(arr_system::media_cover),
        ))
        .route(
            "/api/v3/command",
            get(arr_system::list_commands).post(execute_command),
        )
        .route("/api/v3/parse", get(parse))
        .route("/api/v3/release/push", post(push_release))
        // Seerr's download-sync job reads this every minute.
        .route("/api/v3/queue", get(queue))
        // The dashboards.
        .route("/api/v3/queue/details", get(queue_details))
        .route("/api/v3/wanted/missing", get(wanted_missing))
        .route("/api/v3/calendar", get(calendar))
        .merge(aliased(
            &["/api/v3/diskspace", "/api/v3/diskSpace"],
            get(arr_system::disk_space),
        ))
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
