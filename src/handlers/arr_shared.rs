//! DTOs shared between the Sonarr and Radarr compat shims, so a wire
//! change lands in both. Root folders, the series / movie payloads and
//! the add bodies differ per shim and live with each.

use axum::{
    Json, Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
    routing::MethodRouter,
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::models::series::Series;
use crate::services::anilist::AnimeDetail;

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

/// A yes/no query value. The other apps are lenient: `true` or `True`,
/// anything else (or nothing) is no.
pub(crate) fn is_true(value: &Option<String>) -> bool {
    value
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

/// A comma-separated list of ids in a query.
pub(crate) fn id_list(value: &Option<String>) -> Vec<i64> {
    let list = value.as_deref().unwrap_or("").split(',');
    list.filter_map(|id| id.trim().parse().ok()).collect()
}

/// Sonarr's default page size.
pub(crate) const DEFAULT_PAGE_SIZE: usize = 10;
const MAX_PAGE_SIZE: usize = 1000;

/// `page` and `pageSize`, read as text and parsed leniently: a value the
/// shims do not understand falls back to the default rather than a 400,
/// which Seerr would log as a failed sync.
#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    pub(crate) page: Option<String>,
    #[serde(rename = "pageSize")]
    pub(crate) page_size: Option<String>,
}

fn positive(text: &Option<String>) -> Option<usize> {
    text.as_deref()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
}

impl PageQuery {
    /// The caller named a page size.
    pub(crate) fn is_paged(&self) -> bool {
        positive(&self.page_size).is_some()
    }

    /// The page asked for, with `size` for a caller that named none.
    pub(crate) fn cut<T: Serialize>(
        &self,
        records: Vec<T>,
        size: usize,
        sort: (&'static str, &'static str),
    ) -> Page<T> {
        let page_size = positive(&self.page_size)
            .map(|size| size.min(MAX_PAGE_SIZE))
            .unwrap_or(size)
            .max(1);
        let page = positive(&self.page).unwrap_or(1);
        Page {
            page,
            page_size,
            sort_key: sort.0,
            sort_direction: sort.1,
            total_records: records.len(),
            records: records
                .into_iter()
                .skip((page - 1).saturating_mul(page_size))
                .take(page_size)
                .collect(),
        }
    }
}

/// The paging envelope of both apps.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T: Serialize> {
    pub page: usize,
    pub page_size: usize,
    pub sort_key: &'static str,
    pub sort_direction: &'static str,
    pub total_records: usize,
    pub records: Vec<T>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AlternateTitle {
    pub title: String,
    /// Sonarr's "any season".
    pub season_number: i32,
}

/// Every other name of a library row, for the tools that look for it by
/// title.
pub(crate) fn alternate_titles(
    title: &str,
    row: &Series,
    detail: Option<&AnimeDetail>,
) -> Vec<AlternateTitle> {
    let synonyms = detail.map(|d| d.synonyms.as_slice()).unwrap_or_default();
    let mut names: Vec<&str> = Vec::new();
    for name in [&row.title_english, &row.title_romaji, &row.title_native]
        .into_iter()
        .chain(synonyms)
    {
        if !name.is_empty() && name != title && !names.contains(&name.as_str()) {
            names.push(name);
        }
    }
    let of = |name: &str| AlternateTitle {
        title: name.to_string(),
        season_number: -1,
    };
    names.into_iter().map(of).collect()
}

/// The poster of a library row: the provider's own address, and the shims'
/// for a tool that asks through them (`arr_system::media_cover`).
pub(crate) fn poster(row_id: i64, cover_url: &str) -> Option<(String, String)> {
    cover_url.starts_with("http").then(|| {
        (
            format!("/MediaCover/{row_id}/poster.jpg"),
            cover_url.to_string(),
        )
    })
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

/// `?title=` for `/parse`.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ParseQuery {
    title: String,
}

impl ParseQuery {
    /// The title to read. cross-seed puts ` S00E00` after a show's name,
    /// which Sonarr needs an episode with, and means none by it.
    pub(crate) fn title(&self) -> Result<&str, (StatusCode, String)> {
        let title = self.title.trim();
        readable(title.strip_suffix(" S00E00").unwrap_or(title))
    }
}

fn readable(title: &str) -> Result<&str, (StatusCode, String)> {
    if title.is_empty() || title.len() > crate::services::media::MAX_RELEASE_TITLE_BYTES {
        return Err((
            StatusCode::BAD_REQUEST,
            "title is missing or too long".to_string(),
        ));
    }
    Ok(title)
}

/// `?term=` for `/series/lookup` (Sonarr) and `/movie/lookup` (Radarr).
#[derive(Deserialize)]
pub struct LookupQuery {
    pub term: String,
}

impl LookupQuery {
    /// The title to look for in the library alone, when qui asks. It asks
    /// about every torrent in its client that `/parse` had no show for, in
    /// the background and two a second. As AniList searches those would use
    /// up AniList's limit, and Ryokan's own requests would wait behind them.
    pub(crate) fn library_title(
        &self,
        headers: &HeaderMap,
    ) -> Result<Option<&str>, (StatusCode, String)> {
        let is_qui = headers
            .get(header::USER_AGENT)
            .is_some_and(|agent| agent.as_bytes().starts_with(b"qui/"));
        is_qui.then(|| readable(self.term.trim())).transpose()
    }
}
