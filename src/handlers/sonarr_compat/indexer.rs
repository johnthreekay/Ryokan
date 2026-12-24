//! `/api/v3/indexer`: Prowlarr's Sonarr app adds, updates and removes its
//! indexers here. Each becomes a torznab / newznab row like one added on
//! the Settings page.

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::handlers::secret_field;
use crate::handlers::settings::indexers::{build_transient_indexer, transient_indexer_id};
use crate::models::indexers::{self, Indexer, IndexerForm, KIND_NEWZNAB, KIND_TORZNAB};
use crate::models::log::LogCategory;
use crate::services::{indexers as indexer_service, logger};

/// What a stored key is answered with, as in Sonarr. Coming back, it
/// stands for the key that is stored.
const MASKED_KEY: &str = "********";

const CATEGORIES: &str = "categories";
const ANIME_CATEGORIES: &str = "animeCategories";
const MINIMUM_SEEDERS: &str = "minimumSeeders";
const SEED_RATIO: &str = "seedCriteria.seedRatio";
const SEED_TIME: &str = "seedCriteria.seedTime";
const PACK_SEED_TIME: &str = "seedCriteria.seasonPackSeedTime";

/// The settings kept as they were sent. A field that isn't here is not
/// stored, so nothing unknown (a key, a passkey) ends up in the database.
const KEPT_FIELDS: [&str; 6] = [
    CATEGORIES,
    ANIME_CATEGORIES,
    MINIMUM_SEEDERS,
    SEED_RATIO,
    SEED_TIME,
    PACK_SEED_TIME,
];

/// An indexer as Sonarr's API sends and takes it.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct IndexerBody {
    name: String,
    implementation: String,
    priority: Option<i32>,
    enable_rss: bool,
    enable_automatic_search: bool,
    enable_interactive_search: bool,
    fields: Vec<IndexerField>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct IndexerField {
    name: String,
    value: Value,
}

impl IndexerBody {
    fn field(&self, name: &str) -> &Value {
        self.fields
            .iter()
            .find(|f| f.name == name)
            .map_or(&Value::Null, |f| &f.value)
    }

    fn text(&self, name: &str) -> &str {
        self.field(name).as_str().unwrap_or("").trim()
    }

    fn kind(&self) -> Option<&'static str> {
        match self.implementation.as_str() {
            "Torznab" => Some(KIND_TORZNAB),
            "Newznab" => Some(KIND_NEWZNAB),
            _ => None,
        }
    }

    /// Sonarr keeps an address in two fields and Ryokan in one.
    fn url(&self) -> String {
        let base = self.text("baseUrl").trim_end_matches('/');
        match self.text("apiPath").trim_matches('/') {
            "" => base.to_string(),
            path => format!("{base}/{path}"),
        }
    }

    fn synced(&self) -> Synced {
        Synced {
            enable_rss: self.enable_rss,
            enable_automatic_search: self.enable_automatic_search,
            enable_interactive_search: self.enable_interactive_search,
            fields: KEPT_FIELDS
                .into_iter()
                .map(|name| (name.to_string(), self.field(name).clone()))
                .filter(|(_, value)| !value.is_null())
                .collect(),
        }
    }
}

/// What Prowlarr sent and Ryokan has no setting of its own for, as it was
/// sent (`indexers.synced_settings`). Prowlarr compares what it is
/// answered with what it would send, and sends an indexer again at every
/// sync while the two differ.
#[derive(Serialize, Deserialize, Default, Clone)]
struct Synced {
    enable_rss: bool,
    enable_automatic_search: bool,
    enable_interactive_search: bool,
    fields: BTreeMap<String, Value>,
}

/// The settings of a row that [`Synced`] decides.
#[derive(PartialEq, Debug)]
struct RowSettings {
    enabled: bool,
    rss_enabled: bool,
    seed_ratio: Option<f64>,
    seed_time_minutes: Option<i64>,
    min_seeders: i32,
}

impl Synced {
    fn number(&self, name: &str) -> Option<f64> {
        let value = self.fields.get(name)?;
        value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse().ok())
    }

    /// Ryokan has one switch for searching, and only a release of its own
    /// choosing goes by itself, so it follows Automatic Search. Its one
    /// seed time is the longer of Sonarr's two.
    fn row_settings(&self) -> RowSettings {
        let minutes = |name| self.number(name).map(|n| n as i64).filter(|n| *n > 0);
        RowSettings {
            enabled: self.enable_automatic_search,
            rss_enabled: self.enable_rss,
            seed_ratio: self.number(SEED_RATIO).filter(|ratio| *ratio > 0.0),
            seed_time_minutes: minutes(SEED_TIME).max(minutes(PACK_SEED_TIME)),
            min_seeders: self
                .number(MINIMUM_SEEDERS)
                .map_or(1, |n| (n as i32).max(0)),
        }
    }

    /// What `row` is reported with: what was sent while the row still says
    /// the same, else the row's own settings, so a change made in Ryokan is
    /// seen (and undone by a full sync, as Prowlarr does with Sonarr).
    fn of_row(row: &Indexer, stored: Option<&str>) -> Self {
        let kept: Option<Self> = stored.and_then(|json| serde_json::from_str(json).ok());
        let now = RowSettings {
            enabled: row.enabled,
            rss_enabled: row.rss_enabled,
            seed_ratio: row.seed_ratio,
            seed_time_minutes: row.seed_time_minutes,
            min_seeders: row.min_seeders,
        };
        match kept {
            Some(kept) if kept.row_settings() == now => kept,
            kept => {
                let mut fields = kept.map(|k| k.fields).unwrap_or_default();
                for name in [CATEGORIES, ANIME_CATEGORIES] {
                    fields
                        .entry(name.to_string())
                        .or_insert_with(|| json!(row.category_list()));
                }
                fields.insert(MINIMUM_SEEDERS.into(), json!(now.min_seeders));
                fields.insert(SEED_RATIO.into(), json!(now.seed_ratio));
                fields.insert(SEED_TIME.into(), json!(now.seed_time_minutes));
                fields.insert(PACK_SEED_TIME.into(), json!(now.seed_time_minutes));
                Self {
                    enable_rss: now.rss_enabled,
                    enable_automatic_search: now.enabled,
                    enable_interactive_search: now.enabled,
                    fields,
                }
            }
        }
    }
}

/// The address in Sonarr's two fields, without a key or a password a
/// person pasted into it.
fn split_url(url: &str) -> (String, String) {
    let url = match reqwest::Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        Err(_) => String::new(),
    };
    match url.trim_end_matches('/').strip_suffix("/api") {
        Some(base) => (format!("{base}/"), "/api".to_string()),
        None => (url, String::new()),
    }
}

/// One indexer in Sonarr's shape. `id` 0 with a blank address is a schema
/// entry.
fn resource(
    id: i64,
    name: &str,
    kind: &str,
    priority: i32,
    address: (&str, &str, &str),
    download_client_id: i64,
    synced: &Synced,
) -> Value {
    let (implementation, protocol) = if kind == KIND_NEWZNAB {
        ("Newznab", "usenet")
    } else {
        ("Torznab", "torrent")
    };
    let field = |name: &str, label: &str, kind: &str, value: Value| json!({ "name": name, "label": label, "type": kind, "advanced": false, "value": value });
    let kept = |name: &str| synced.fields.get(name).cloned().unwrap_or(Value::Null);
    let (base_url, api_path, api_key) = address;
    let mut fields = vec![
        field("baseUrl", "URL", "textbox", json!(base_url)),
        field("apiPath", "API Path", "textbox", json!(api_path)),
        field("apiKey", "API Key", "textbox", json!(api_key)),
        field(CATEGORIES, "Categories", "select", kept(CATEGORIES)),
        field(
            ANIME_CATEGORIES,
            "Anime Categories",
            "select",
            kept(ANIME_CATEGORIES),
        ),
    ];
    if protocol == "torrent" {
        fields.extend([
            field(
                MINIMUM_SEEDERS,
                "Minimum Seeders",
                "number",
                kept(MINIMUM_SEEDERS),
            ),
            field(SEED_RATIO, "Seed Ratio", "number", kept(SEED_RATIO)),
            field(SEED_TIME, "Seed Time", "number", kept(SEED_TIME)),
            field(
                PACK_SEED_TIME,
                "Season-Pack Seed Time",
                "number",
                kept(PACK_SEED_TIME),
            ),
        ]);
    }
    json!({
        "id": id,
        "name": name,
        "enableRss": synced.enable_rss,
        "enableAutomaticSearch": synced.enable_automatic_search,
        "enableInteractiveSearch": synced.enable_interactive_search,
        "supportsRss": true,
        "supportsSearch": true,
        "protocol": protocol,
        "priority": priority,
        "downloadClientId": download_client_id,
        "seasonSearchMaximumSingleEpisodeAge": 0,
        "implementation": implementation,
        "implementationName": implementation,
        "configContract": format!("{implementation}Settings"),
        "tags": [],
        "fields": fields,
    })
}

fn row_resource(row: &Indexer, stored: Option<&str>) -> Value {
    let (base_url, api_path) = split_url(&row.url);
    let key = if row.api_key.is_empty() {
        ""
    } else {
        MASKED_KEY
    };
    resource(
        row.id,
        &row.name,
        &row.kind,
        row.priority,
        (&base_url, &api_path, key),
        row.download_client_id.unwrap_or(0),
        &Synced::of_row(row, stored),
    )
}

/// Sonarr's answer to a body it can't take.
fn invalid(property: &str, message: &str) -> Response {
    let failure = json!([{
        "propertyName": property,
        "errorMessage": message,
        "severity": "error",
    }]);
    (StatusCode::BAD_REQUEST, Json(failure)).into_response()
}

fn failed(e: sqlx::Error) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
}

/// GET /api/v3/indexer
pub async fn list_indexers(State(state): State<AppState>) -> Response {
    let rows = match indexers::list_all(&state.db).await {
        Ok(rows) => rows,
        Err(e) => return failed(e),
    };
    let synced = indexers::synced_settings(&state.db)
        .await
        .unwrap_or_default();
    let list: Vec<Value> = rows
        .iter()
        .map(|row| row_resource(row, synced.get(&row.id).map(String::as_str)))
        .collect();
    Json(list).into_response()
}

async fn answer_row(state: &AppState, id: i64, status: StatusCode) -> Response {
    match indexers::get_by_id(&state.db, id).await {
        Ok(Some(row)) => {
            let synced = indexers::synced_settings(&state.db)
                .await
                .unwrap_or_default();
            let body = row_resource(&row, synced.get(&id).map(String::as_str));
            (status, Json(body)).into_response()
        }
        // Prowlarr adds an indexer again when its row is gone.
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "NotFound" })),
        )
            .into_response(),
        Err(e) => failed(e),
    }
}

/// GET /api/v3/indexer/{id}
pub async fn get_indexer(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    answer_row(&state, id, StatusCode::OK).await
}

/// GET /api/v3/indexer/schema: the kinds that can be added and their
/// fields. Prowlarr fills in only fields listed here.
pub async fn indexer_schema() -> Json<Vec<Value>> {
    let blank = Synced {
        enable_rss: true,
        enable_automatic_search: true,
        enable_interactive_search: true,
        fields: BTreeMap::from([
            (CATEGORIES.to_string(), json!([5030, 5040])),
            (ANIME_CATEGORIES.to_string(), json!([5070])),
            (MINIMUM_SEEDERS.to_string(), json!(1)),
        ]),
    };
    let entry = |kind| resource(0, "", kind, 25, ("", "/api", ""), 0, &blank);
    Json(vec![entry(KIND_NEWZNAB), entry(KIND_TORZNAB)])
}

/// Write what was sent to `stored`'s row, or to a new one. What only
/// Ryokan has (its categories, the private tracker mark, whether torrents
/// come whole, the timeout, the download client) stays as it is.
async fn write(
    state: &AppState,
    body: &IndexerBody,
    stored: Option<&Indexer>,
) -> Result<i64, Response> {
    let name = body.name.trim();
    if name.is_empty() {
        return Err(invalid("Name", "'Name' must not be empty."));
    }
    let Some(kind) = body.kind() else {
        return Err(invalid(
            "Implementation",
            "Ryokan takes Torznab and Newznab indexers only.",
        ));
    };
    let url = body.url();
    if !reqwest::Url::parse(&url).is_ok_and(|u| u.has_host()) {
        return Err(invalid("BaseUrl", "The URL is not valid."));
    }
    let sent_key = match body.text("apiKey") {
        MASKED_KEY => "",
        key => key,
    };
    let api_key = secret_field::resolve(
        sent_key,
        stored.map(|row| (row.api_key.as_str(), row.url.as_str())),
        &url,
    )
    .map_err(|e| invalid("ApiKey", &e))?;
    let synced = body.synced();
    let settings = synced.row_settings();
    let form = IndexerForm {
        name,
        kind,
        url: &url,
        api_key: &api_key,
        priority: body.priority.unwrap_or(25).clamp(1, 50),
        enabled: settings.enabled,
        is_private_tracker: stored.is_some_and(|row| row.is_private_tracker),
        whole_torrents: stored.is_some_and(|row| row.whole_torrents),
        seed_ratio: settings.seed_ratio,
        seed_time_minutes: settings.seed_time_minutes,
        min_seeders: settings.min_seeders,
        request_timeout_secs: stored.and_then(|row| row.request_timeout_secs),
        // The pinned client is one for the row's own protocol.
        download_client_id: stored
            .filter(|row| row.kind == kind)
            .and_then(|row| row.download_client_id),
        rss_enabled: settings.rss_enabled,
        categories: stored.map_or("", |row| row.categories.as_str()),
    };
    let id = match stored {
        Some(row) => indexers::update(&state.db, row.id, form)
            .await
            .map(|()| row.id),
        None => indexers::insert(&state.db, form).await,
    }
    .map_err(failed)?;
    let json = serde_json::to_string(&synced).unwrap_or_default();
    indexers::set_synced_settings(&state.db, id, &json)
        .await
        .map_err(failed)?;
    let verb = if stored.is_some() { "updated" } else { "added" };
    logger::info(
        &state.db,
        LogCategory::System,
        &format!("Indexer {verb} through the Sonarr API: {name} ({kind})"),
        &format!("id={id}"),
    )
    .await;
    indexer_service::refresh_cache_in_place(&state.indexers, &state.db).await;
    Ok(id)
}

fn url_path(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    Some(url.path().trim_end_matches('/').to_string())
}

/// POST /api/v3/indexer. An indexer that is already here is taken over
/// rather than added twice: the same address, or the same key and path
/// under another name of the same Prowlarr.
pub async fn add_indexer(State(state): State<AppState>, Json(body): Json<IndexerBody>) -> Response {
    let rows = match indexers::list_all(&state.db).await {
        Ok(rows) => rows,
        Err(e) => return failed(e),
    };
    let (url, key) = (body.url(), body.text("apiKey"));
    let same_kind = || {
        rows.iter()
            .filter(|row| Some(row.kind.as_str()) == body.kind())
    };
    let here = same_kind()
        .find(|row| row.url.trim_end_matches('/') == url)
        .or_else(|| {
            same_kind().find(|row| {
                !key.is_empty() && row.api_key == key && url_path(&row.url) == url_path(&url)
            })
        });
    match write(&state, &body, here).await {
        Ok(id) => answer_row(&state, id, StatusCode::CREATED).await,
        Err(refused) => refused,
    }
}

/// PUT /api/v3/indexer/{id}
pub async fn update_indexer(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<IndexerBody>,
) -> Response {
    let stored = match indexers::get_by_id(&state.db, id).await {
        Ok(Some(row)) => row,
        Ok(None) => return answer_row(&state, id, StatusCode::OK).await,
        Err(e) => return failed(e),
    };
    match write(&state, &body, Some(&stored)).await {
        Ok(id) => answer_row(&state, id, StatusCode::ACCEPTED).await,
        Err(refused) => refused,
    }
}

/// DELETE /api/v3/indexer/{id}. One that is gone already is a success.
pub async fn delete_indexer(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let row = match indexers::get_by_id(&state.db, id).await {
        Ok(row) => row,
        Err(e) => return failed(e),
    };
    if let Some(row) = row {
        if let Err(e) = indexers::delete(&state.db, id).await {
            return failed(e);
        }
        logger::info(
            &state.db,
            LogCategory::System,
            &format!(
                "Indexer deleted through the Sonarr API: {} (id={id})",
                row.name
            ),
            "",
        )
        .await;
        indexer_service::refresh_cache_in_place(&state.indexers, &state.db).await;
    }
    Json(json!({})).into_response()
}

/// POST /api/v3/indexer/test: whether Ryokan reaches the indexer at the
/// address it was sent. Prowlarr's connection test sends one that stands
/// for itself.
pub async fn test_indexer(Json(body): Json<IndexerBody>) -> Response {
    let Some(kind) = body.kind() else {
        return invalid(
            "Implementation",
            "Ryokan takes Torznab and Newznab indexers only.",
        );
    };
    let url = body.url();
    let answer = match build_transient_indexer(
        transient_indexer_id(kind, &url),
        kind,
        &url,
        body.text("apiKey"),
    ) {
        Ok(indexer) => indexer.caps().await.map(|_| ()),
        Err(e) => Err(e),
    };
    match answer {
        Ok(()) => Json(json!({})).into_response(),
        Err(e) => invalid("BaseUrl", &format!("Unable to connect to indexer. {e}")),
    }
}
