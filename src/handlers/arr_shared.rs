//! DTOs shared between the Sonarr and Radarr compat shims, so a wire
//! change lands in both. Root folders, the series / movie payloads and
//! the add bodies differ per shim and live with each.

use serde::{Deserialize, Serialize};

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
    /// Sonarr-shaped status payload. The fields Seerr reads: `app_name`
    /// (its status pill), `os_name` (path separator for root-folder
    /// checks) and `start_time` (uptime; pass `state.start_time`).
    pub fn default_with_name(app_name: &str, start_time: time::UtcDateTime) -> Self {
        Self {
            // A current Sonarr v4 release (the Radarr shim overrides it
            // with a v6 one). Seerr doesn't gate on it; bump it with
            // upstream releases so Seerr shows a current version.
            version: "4.0.17.2952".to_string(),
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
