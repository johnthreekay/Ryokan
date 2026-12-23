//! DTOs shared between the Sonarr and Radarr compat shims, so a wire
//! change lands in both. Root folders, the series / movie payloads and
//! the add bodies differ per shim and live with each.

use axum::{Json, Router, http::HeaderValue, response::Response, routing::MethodRouter};
use serde::{Deserialize, Serialize};

use crate::AppState;

/// The Sonarr and Radarr versions the shims go by. Seerr doesn't gate on
/// them, Prowlarr wants a Sonarr of 3.0.5 or later, and Bazarr reads an
/// episode's file from its list only from 4.0.9. Bump them with upstream
/// releases.
pub const SONARR_VERSION: &str = "4.0.17.2952";
pub const RADARR_VERSION: &str = "6.1.1.10360";

/// `X-Application-Version`, which both apps put on every answer and
/// Prowlarr's connection test reads.
pub fn with_version(mut response: Response, version: &'static str) -> Response {
    response
        .headers_mut()
        .insert("x-application-version", HeaderValue::from_static(version));
    response
}

/// One handler at several paths, for the case variants the other apps ask
/// for (`qualityprofile` / `qualityProfile`): Sonarr's own routes ignore
/// case.
pub fn aliased(paths: &[&str], handler: MethodRouter<AppState>) -> Router<AppState> {
    let mut router = Router::new();
    for path in paths {
        router = router.route(path, handler.clone());
    }
    router
}

/// `GET /api`: which API versions there are. Homarr's connection test.
pub async fn api_info() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "current": "v3", "deprecated": [] }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityProfile {
    pub id: i32,
    pub name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tag {
    pub id: i32,
    pub label: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatus {
    pub version: String,
    pub build_time: String,
    pub is_debug: bool,
    pub is_production: bool,
    pub is_admin: bool,
    pub is_user_interactive: bool,
    pub startup_path: String,
    pub app_data: String,
    pub os_name: String,
    pub os_version: String,
    pub is_net_core: bool,
    pub is_mono: bool,
    pub is_linux: bool,
    pub is_osx: bool,
    pub is_windows: bool,
    pub is_docker: bool,
    pub mode: String,
    pub branch: String,
    pub authentication: String,
    pub sqlite_version: String,
    pub migration_version: i32,
    pub url_base: String,
    pub runtime_version: String,
    pub runtime_name: String,
    pub start_time: String,
    pub package_update_mechanism: String,
    pub app_name: String,
}

impl SystemStatus {
    /// The status payload of the app at `version`. The fields Seerr reads:
    /// `app_name` (its status pill), `os_name` (path separator for
    /// root-folder checks) and `start_time` (uptime; pass
    /// `state.start_time`).
    pub fn new(app_name: &str, version: &str, start_time: time::UtcDateTime) -> Self {
        Self {
            version: version.to_string(),
            build_time: "2024-01-01T00:00:00Z".to_string(),
            is_debug: false,
            is_production: true,
            is_admin: false,
            is_user_interactive: false,
            startup_path: String::new(),
            app_data: String::new(),
            os_name: "linux".to_string(),
            os_version: String::new(),
            is_net_core: true,
            is_mono: false,
            is_linux: true,
            is_osx: false,
            is_windows: false,
            is_docker: false,
            mode: "default".to_string(),
            branch: "main".to_string(),
            authentication: "none".to_string(),
            sqlite_version: String::new(),
            migration_version: 0,
            url_base: String::new(),
            runtime_version: String::new(),
            runtime_name: String::new(),
            start_time: crate::services::datetime::rfc3339(start_time),
            package_update_mechanism: "builtIn".to_string(),
            app_name: app_name.to_string(),
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DownloadClientEntry {
    pub id: i32,
    pub name: String,
    pub enable: bool,
    pub protocol: String,
    pub implementation: String,
    pub config_contract: String,
    pub priority: i32,
}

#[derive(Deserialize)]
pub struct TagBody {
    pub label: Option<String>,
}

/// `?term=` for `/series/lookup` (Sonarr) and `/movie/lookup` (Radarr).
#[derive(Deserialize)]
pub struct LookupQuery {
    pub term: String,
}
