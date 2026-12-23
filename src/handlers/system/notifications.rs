//! System → Notifications: provider cards with Add / Edit modals, saved
//! by form POST. An htmx save answers with the re-rendered section, a
//! plain POST with a redirect back to the tab. "Send test" is JSON and
//! lives in `handlers::notifications`.
//!
//! Sensitive fields:
//! Discord webhook URLs, generic webhook URLs (their path or query often
//! carries a token), HMAC secrets and Kodi passwords are write-only: never echoed into the
//! page (the webhook card shows the URL's origin only). On save:
//! - Empty: keep the stored value, so renaming a provider doesn't clear it.
//! - `__CLEAR__` (the "Clear secret" button): wipe it.
//! - Anything else: replace it.

use askama::Template;
use axum::{
    Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use serde::Deserialize;

use crate::AppState;
use crate::handlers::responses::htmx_aware_redirect;
use crate::models::log::LogCategory;
use crate::services::logger;
use crate::services::notifications::{
    self, ALL_EVENT_KINDS, DEFAULT_ON_EVENT_KINDS, discord, kodi, script, store, webhook,
};

/// Submitted by the "Clear secret" button, to tell a deliberate clear from
/// a field left blank.
const CLEAR_SENTINEL: &str = crate::handlers::secret_field::CLEAR;

/// What the edit form shows in place of a saved header value. Posting
/// it back keeps the saved value, while the webhook URL keeps its host.
const HEADER_VALUE_MASK: &str = "********";

/// One event checkbox on the form. An event with no
/// `notification_settings` row is unchecked, as dispatch denies it.
#[derive(Debug, Clone)]
pub struct EventToggleView {
    pub kind: String,
    pub label: &'static str,
    pub description: &'static str,
    pub enabled: bool,
}

/// One provider card, with `config_json` already parsed into per-kind
/// fields.
#[derive(Debug, Clone)]
pub struct ProviderView {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    /// Webhook-only: the saved URL's origin (`https://hooks.lan`). The
    /// rest never reaches the page, since its path or query often carries
    /// the token (Home Assistant's `/api/webhook/<id>`, ntfy topics,
    /// Gotify's `?token=`).
    pub webhook_origin: Option<String>,
    /// Webhook-only: whether a URL is saved.
    pub webhook_has_url: bool,
    /// Webhook-only: whether an HMAC secret is saved.
    pub webhook_has_secret: bool,
    /// Webhook-only: custom headers in the textarea's
    /// `Header-Name: value` lines.
    pub webhook_headers_text: String,
    /// Whether a Discord webhook URL is saved. The URL itself (its
    /// path carries the token) never reaches the page.
    pub discord_has_url: bool,
    /// Script-only: the program's path. Not a secret, so it is shown
    /// on the card and in the form. Empty for other kinds.
    pub script_path: String,
    /// Script-only: the time limit in minutes; the default for other
    /// kinds, so switching an Add form's kind shows it filled in.
    pub script_timeout_minutes: u64,
    /// Kodi-only, without the password; the defaults for other kinds.
    pub kodi: kodi::KodiConfig,
    /// Kodi-only: whether a password is saved.
    pub kodi_has_password: bool,
}

impl ProviderView {
    /// A script row while `RYOKAN_CUSTOM_SCRIPTS` has scripts turned
    /// off: saved, listed, and not run.
    pub fn script_turned_off(&self) -> bool {
        self.kind == "script" && !script::enabled()
    }

    /// The Kodi box's address on the card.
    pub fn kodi_address(&self) -> String {
        self.kodi
            .url()
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_default()
    }
}

/// Form payload for `POST /system/notifications/upsert`. `id` is None for
/// a create. Per-kind fields default, so each kind posts only its own.
#[derive(Debug, Deserialize)]
pub struct UpsertForm {
    #[serde(default)]
    pub id: Option<i64>,
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub enabled: Option<String>,
    // Webhook fields
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub webhook_secret: String,
    #[serde(default)]
    pub webhook_headers: String,
    // Discord fields
    #[serde(default)]
    pub discord_webhook_url: String,
    // Script fields
    #[serde(default)]
    pub script_path: String,
    #[serde(default)]
    pub script_timeout_minutes: String,
    // Kodi fields. Before `events`, which takes whatever is left.
    #[serde(flatten)]
    pub kodi: KodiFields,
    // Event checkboxes: `event_<Kind>` = "on" when checked.
    #[serde(flatten)]
    pub events: std::collections::HashMap<String, String>,
}

/// The Kodi part of [`UpsertForm`]. A checkbox posts "on" or nothing.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct KodiFields {
    pub kodi_host: String,
    pub kodi_port: String,
    pub kodi_ssl: Option<String>,
    pub kodi_url_base: String,
    pub kodi_username: String,
    pub kodi_password: String,
    pub kodi_notify: Option<String>,
    pub kodi_display_secs: String,
    pub kodi_update_library: Option<String>,
    pub kodi_clean_library: Option<String>,
    pub kodi_always_update: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DeleteForm {
    pub id: i64,
}

#[derive(Debug, Deserialize)]
pub struct EditQuery {
    #[serde(default)]
    pub edit_id: Option<i64>,
}

/// Every provider row, projected for the cards.
pub async fn load_provider_views(db: &sqlx::SqlitePool) -> Vec<ProviderView> {
    let rows: Vec<store::ProviderRow> = sqlx::query_as::<_, store::ProviderRow>(
        "SELECT id, name, kind, enabled, config_json
         FROM notification_providers ORDER BY id ASC",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|r| {
            let mut webhook_origin = None;
            let mut webhook_has_url = false;
            let mut webhook_has_secret = false;
            let mut webhook_headers_text = String::new();
            let mut discord_has_url = false;
            let mut script_path = String::new();
            let mut script_timeout_minutes = script::DEFAULT_TIMEOUT_MINUTES;
            let mut kodi = kodi::KodiConfig::default();
            let mut kodi_has_password = false;
            match r.kind.as_str() {
                "webhook" => {
                    if let Ok(cfg) = serde_json::from_str::<webhook::WebhookConfig>(&r.config_json)
                    {
                        webhook_has_url = !cfg.url.is_empty();
                        webhook_origin = reqwest::Url::parse(&cfg.url)
                            .ok()
                            .filter(|u| u.has_host())
                            .map(|u| u.origin().ascii_serialization());
                        webhook_has_secret = cfg.secret.as_deref().is_some_and(|s| !s.is_empty());
                        // Names only: a value (an `Authorization` token) is
                        // masked, and the mask keeps it on save.
                        webhook_headers_text = cfg
                            .headers
                            .iter()
                            .map(|(k, _)| format!("{k}: {HEADER_VALUE_MASK}"))
                            .collect::<Vec<_>>()
                            .join("\n");
                    }
                }
                "discord" => {
                    discord_has_url =
                        serde_json::from_str::<discord::DiscordConfig>(&r.config_json)
                            .is_ok_and(|cfg| !cfg.webhook_url.is_empty());
                }
                "script" => {
                    if let Ok(cfg) = serde_json::from_str::<script::ScriptConfig>(&r.config_json) {
                        script_timeout_minutes = cfg.timeout_minutes();
                        script_path = cfg.path;
                    }
                }
                kodi::KIND => {
                    kodi = serde_json::from_str(&r.config_json).unwrap_or_default();
                    kodi_has_password = !std::mem::take(&mut kodi.password).is_empty();
                }
                _ => {}
            }
            ProviderView {
                id: r.id,
                name: r.name,
                kind: r.kind,
                enabled: r.enabled,
                webhook_origin,
                webhook_has_url,
                webhook_has_secret,
                webhook_headers_text,
                discord_has_url,
                script_path,
                script_timeout_minutes,
                kodi,
                kodi_has_password,
            }
        })
        .collect()
}

/// The event checkboxes of a provider, in `ALL_EVENT_KINDS` order. With no
/// provider (a create form), `DEFAULT_ON_EVENT_KINDS` are checked.
pub async fn matrix_view(db: &sqlx::SqlitePool, provider_id: Option<i64>) -> Vec<EventToggleView> {
    let configured: std::collections::HashMap<String, bool> = match provider_id {
        Some(id) => store::matrix_for_provider(db, id).await.unwrap_or_default(),
        None => std::collections::HashMap::new(),
    };
    ALL_EVENT_KINDS
        .iter()
        .map(|k| {
            let enabled = match provider_id {
                Some(_) => configured.get(*k).copied().unwrap_or(false),
                None => DEFAULT_ON_EVENT_KINDS.contains(k),
            };
            EventToggleView {
                kind: (*k).to_string(),
                label: event_label(k),
                description: event_description(k),
                enabled,
            }
        })
        .collect()
}

fn event_label(kind: &str) -> &'static str {
    match kind {
        "Grabbed" => "Grabbed",
        "Imported" => "Imported",
        "ImportFailed" => "Import failed",
        "Misgrabbed" => "Misgrab detected",
        "Deleted" => "Deleted",
        "ClassifierNeedsReview" => "Needs review",
        "IndexerDown" => "Indexer down",
        "DownloadClientUnreachable" => "Download client unreachable",
        "ExternalSyncReLinkRequired" => "Account re-link required",
        "HealthIssue" => "Health issue",
        "HealthRestored" => "Health issue resolved",
        "Health" => "Test",
        _ => "Unknown",
    }
}

/// What the label does not say: what the event is, where the word is
/// Ryokan's own, and how often it can fire. Empty where the label is
/// enough ("Imported"). Not the mechanism behind it.
fn event_description(kind: &str) -> &'static str {
    match kind {
        "Misgrabbed" => "A download's files belonged to another series.",
        "Deleted" => "An episode's file, or all the files of a series.",
        "ClassifierNeedsReview" => {
            "Ryokan was unsure of a file's source or resolution. Noisy while a library is being classified."
        }
        "IndexerDown" => "At most once an hour for each indexer.",
        "DownloadClientUnreachable" => "At most once an hour for each client.",
        "ExternalSyncReLinkRequired" => {
            "The linked AniList or MyAnimeList account stopped working."
        }
        "HealthIssue" => "A new problem under System, Health.",
        _ => "",
    }
}

/// Parse the `webhook_headers` textarea, skipping blank and `#` lines.
/// The error names the first malformed line.
pub fn parse_webhook_headers(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            format!(
                "header line {} missing ':' separator: {:?}",
                lineno + 1,
                line
            )
        })?;
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() {
            return Err(format!("header line {} has empty name", lineno + 1));
        }
        out.push((name.to_string(), value.to_string()));
    }
    Ok(out)
}

/// `POST /system/notifications/upsert`: create or update a provider and
/// its event rows, then rebuild the provider cache.
pub async fn notifications_upsert(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Form(form): Form<UpsertForm>,
) -> Response {
    let is_htmx = headers.contains_key("HX-Request");
    let name = form.name.trim();
    if name.is_empty() {
        return redirect_with_err(is_htmx, "Name is required");
    }
    if name.len() > 100 {
        return redirect_with_err(is_htmx, "Name must be 100 characters or fewer");
    }
    let enabled = form.enabled.is_some();

    // The saved row supplies the write-only fields a blank keeps. A failed
    // lookup is an error, not "no saved row", or the save would wipe them.
    let existing_row = match form.id {
        Some(id) => match store::get_provider(&state.db, id).await {
            Ok(row) => row,
            Err(e) => {
                return redirect_with_err(
                    is_htmx,
                    &format!("Couldn't read the saved provider, so nothing was saved: {e}"),
                );
            }
        },
        None => None,
    };
    let config_json = match form.kind.as_str() {
        "webhook" => match build_webhook_config(&form, existing_row.as_ref()) {
            Ok(s) => s,
            Err(e) => return redirect_with_err(is_htmx, &e),
        },
        "discord" => match build_discord_config(&form, existing_row.as_ref()) {
            Ok(s) => s,
            Err(e) => return redirect_with_err(is_htmx, &e),
        },
        "script" => match build_script_config(&form, &state.db, script::enabled()).await {
            Ok(s) => s,
            Err(e) => return redirect_with_err(is_htmx, &e),
        },
        kodi::KIND => match build_kodi_config(&form.kodi, existing_row.as_ref()) {
            Ok(s) => s,
            Err(e) => return redirect_with_err(is_htmx, &e),
        },
        other => {
            return redirect_with_err(is_htmx, &format!("Unknown notification kind: {other}"));
        }
    };

    let row_id = match form.id {
        Some(id) => {
            let res = sqlx::query(
                "UPDATE notification_providers
                 SET name = ?, kind = ?, enabled = ?, config_json = ?,
                     updated_at = strftime('%s','now')
                 WHERE id = ?",
            )
            .bind(name)
            .bind(&form.kind)
            .bind(enabled as i64)
            .bind(&config_json)
            .bind(id)
            .execute(&state.db)
            .await;
            if let Err(e) = res {
                return redirect_with_err(is_htmx, &format!("DB write failed: {e}"));
            }
            id
        }
        None => {
            let res: Result<(i64,), sqlx::Error> = sqlx::query_as(
                "INSERT INTO notification_providers (name, kind, enabled, config_json)
                 VALUES (?, ?, ?, ?) RETURNING id",
            )
            .bind(name)
            .bind(&form.kind)
            .bind(enabled as i64)
            .bind(&config_json)
            .fetch_one(&state.db)
            .await;
            match res {
                Ok((id,)) => id,
                Err(e) => return redirect_with_err(is_htmx, &format!("DB insert failed: {e}")),
            }
        }
    };

    if let Err(e) = persist_matrix(&state.db, row_id, &form.events).await {
        return redirect_with_err(is_htmx, &format!("Matrix write failed: {e}"));
    }

    notifications::rebuild_notification_providers_cache(&state.notification_providers, &state.db)
        .await;

    logger::info(
        &state.db,
        LogCategory::Notifications,
        &format!("Notification provider saved: {name} ({})", form.kind),
        &format!("id={row_id}"),
    )
    .await;

    // htmx: the section's `outerHTML` swap replaces the modal inside it,
    // so the dialog closes with no script. Plain POST: redirect back.
    if is_htmx {
        let providers = load_provider_views(&state.db).await;
        return NotificationSectionPartial {
            notification_providers: providers,
            notification_event_toggles: matrix_view(&state.db, None).await,
        }
        .into_html_ok();
    }
    htmx_aware_redirect(is_htmx, "/system?tab=notifications&message=Provider+saved").into_response()
}

/// `POST /system/notifications/delete`. Its `notification_settings` rows
/// go by FK cascade.
pub async fn notifications_delete(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Form(form): Form<DeleteForm>,
) -> Response {
    let is_htmx = headers.contains_key("HX-Request");
    if let Err(e) = sqlx::query("DELETE FROM notification_providers WHERE id = ?")
        .bind(form.id)
        .execute(&state.db)
        .await
    {
        return redirect_with_err(is_htmx, &format!("DB delete failed: {e}"));
    }
    notifications::rebuild_notification_providers_cache(&state.notification_providers, &state.db)
        .await;
    logger::info(
        &state.db,
        LogCategory::Notifications,
        "Notification provider deleted",
        &format!("id={}", form.id),
    )
    .await;
    if is_htmx {
        let providers = load_provider_views(&state.db).await;
        return NotificationSectionPartial {
            notification_providers: providers,
            notification_event_toggles: matrix_view(&state.db, None).await,
        }
        .into_html_ok();
    }
    htmx_aware_redirect(
        is_htmx,
        "/system?tab=notifications&message=Provider+deleted",
    )
    .into_response()
}

/// The webhook `config_json`: applies the blank-keeps and `__CLEAR__`
/// rules, then validates the URL and the headers.
fn build_webhook_config(
    form: &UpsertForm,
    existing: Option<&store::ProviderRow>,
) -> Result<String, String> {
    let stored =
        existing.and_then(|r| serde_json::from_str::<webhook::WebhookConfig>(&r.config_json).ok());
    let url = match form.webhook_url.trim() {
        "" => stored.as_ref().map(|c| c.url.clone()).unwrap_or_default(),
        typed => typed.to_string(),
    };
    let url = url.as_str();
    webhook::validate_url(url)?;

    // Headers: parse, put the saved value back for a masked one, validate.
    let saved = stored
        .clone()
        .filter(|c| crate::handlers::secret_field::same_destination(&c.url, url));
    let mut headers = parse_webhook_headers(&form.webhook_headers)?;
    for (name, value) in headers.iter_mut() {
        if value != HEADER_VALUE_MASK {
            continue;
        }
        let kept = saved.as_ref().and_then(|c| {
            c.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        });
        match kept {
            Some(v) => *value = v,
            None => {
                return Err(format!(
                    "Header {name}: the saved value isn't sent to a new address. Type it again."
                ));
            }
        }
    }
    webhook::validate_headers(&headers)?;

    // Secret: three-way decode. Blank keeps the saved secret only while
    // the URL keeps its host, like the header values above: deliveries
    // signed with it would otherwise go to whatever host the form names.
    let secret: Option<String> = match form.webhook_secret.as_str() {
        "" => match stored.and_then(|c| c.secret).filter(|s| !s.is_empty()) {
            None => None,
            Some(_) if saved.is_none() => {
                return Err(
                    "HMAC secret: the saved secret isn't used for a new address. Type it again, or press Clear secret."
                        .to_string(),
                );
            }
            Some(secret) => Some(secret),
        },
        CLEAR_SENTINEL => None,
        v => Some(v.to_string()),
    };

    // `serde_json::Map` keeps insertion order (the `preserve_order`
    // feature, enabled in Cargo.toml), so the headers come back in the
    // order typed. A `BTreeMap` would alphabetize them.
    let mut headers_obj = serde_json::Map::with_capacity(headers.len());
    for (k, v) in &headers {
        headers_obj.insert(k.clone(), serde_json::Value::String(v.clone()));
    }
    let cfg = serde_json::json!({
        "url": url,
        "secret": secret,
        "headers": serde_json::Value::Object(headers_obj),
    });
    Ok(cfg.to_string())
}

/// The Discord `config_json`. The webhook URL is the secret (token in the
/// path), so a blank keeps the saved one.
fn build_discord_config(
    form: &UpsertForm,
    existing: Option<&store::ProviderRow>,
) -> Result<String, String> {
    let webhook_url: String = match form.discord_webhook_url.as_str() {
        "" => existing
            .and_then(|r| serde_json::from_str::<discord::DiscordConfig>(&r.config_json).ok())
            .map(|c| c.webhook_url)
            .unwrap_or_default(),
        CLEAR_SENTINEL => String::new(),
        v => v.trim().to_string(),
    };
    if webhook_url.is_empty() {
        return Err("Discord webhook URL is required".into());
    }
    discord::validate_url(&webhook_url)?;
    let cfg = serde_json::json!({"webhook_url": webhook_url});
    Ok(cfg.to_string())
}

/// The script `config_json`. Nothing here is secret, so the form posts
/// the saved path back and a blank is not "keep". The path must pass
/// `script::check_path`, so a script that could never run is refused at
/// save. With `scripts_enabled` false ([`script::enabled`]) no row is
/// saved as a script, an existing one included.
async fn build_script_config(
    form: &UpsertForm,
    db: &sqlx::SqlitePool,
    scripts_enabled: bool,
) -> Result<String, String> {
    if !scripts_enabled {
        return Err(script::disabled_message());
    }
    let path = form.script_path.trim();
    script::check_path(db, path).await?;
    let minutes = match form.script_timeout_minutes.trim() {
        "" => script::DEFAULT_TIMEOUT_MINUTES,
        typed => typed
            .parse::<u64>()
            .ok()
            .filter(|m| (1..=script::MAX_TIMEOUT_MINUTES).contains(m))
            .ok_or_else(|| {
                format!(
                    "Time limit must be a whole number of minutes from 1 to {}",
                    script::MAX_TIMEOUT_MINUTES
                )
            })?,
    };
    serde_json::to_string(&script::ScriptConfig {
        path: path.to_string(),
        timeout_secs: minutes * 60,
    })
    .map_err(|e| format!("Couldn't save the script settings: {e}"))
}

/// The Kodi `config_json`. A blank password keeps the saved one while the
/// address stays the same.
fn build_kodi_config(
    form: &KodiFields,
    existing: Option<&store::ProviderRow>,
) -> Result<String, String> {
    let defaults = kodi::KodiConfig::default();
    let port = match form.kodi_port.trim() {
        "" => defaults.port,
        typed => typed
            .parse()
            .ok()
            .filter(|port| *port > 0)
            .ok_or("Port must be a number from 1 to 65535")?,
    };
    let display_secs = match form.kodi_display_secs.trim() {
        "" => defaults.display_secs,
        typed => typed
            .parse()
            .ok()
            .filter(|secs| (kodi::MIN_DISPLAY_SECS..=kodi::MAX_DISPLAY_SECS).contains(secs))
            .ok_or_else(|| {
                format!(
                    "Display time must be a whole number of seconds from {} to {}",
                    kodi::MIN_DISPLAY_SECS,
                    kodi::MAX_DISPLAY_SECS
                )
            })?,
    };
    let url_base = match form.kodi_url_base.trim() {
        "" => defaults.url_base,
        typed => typed.to_string(),
    };
    let mut config = kodi::KodiConfig {
        host: form.kodi_host.trim().to_string(),
        port,
        ssl: form.kodi_ssl.is_some(),
        url_base,
        username: form.kodi_username.trim().to_string(),
        password: String::new(),
        notify: form.kodi_notify.is_some(),
        display_secs,
        update_library: form.kodi_update_library.is_some(),
        clean_library: form.kodi_clean_library.is_some(),
        always_update: form.kodi_always_update.is_some(),
    };
    let url = config.url()?;
    let saved = existing
        .and_then(|row| serde_json::from_str::<kodi::KodiConfig>(&row.config_json).ok())
        .and_then(|saved| Some((saved.url().ok()?, saved.password)));
    config.password = crate::handlers::secret_field::resolve(
        &form.kodi_password,
        saved
            .as_ref()
            .map(|(url, password)| (password.as_str(), url.as_str())),
        url.as_str(),
    )?;
    serde_json::to_string(&config).map_err(|e| format!("Couldn't save the Kodi settings: {e}"))
}

/// Write one `notification_settings` row per kind in `ALL_EVENT_KINDS`:
/// enabled when its `event_<Kind>` field is "on", disabled otherwise.
async fn persist_matrix(
    db: &sqlx::SqlitePool,
    provider_id: i64,
    events: &std::collections::HashMap<String, String>,
) -> Result<(), sqlx::Error> {
    for kind in ALL_EVENT_KINDS {
        let key = format!("event_{kind}");
        let enabled = events.get(&key).map(|v| v == "on").unwrap_or(false);
        sqlx::query(
            "INSERT INTO notification_settings (provider_id, event_kind, enabled)
             VALUES (?, ?, ?)
             ON CONFLICT(provider_id, event_kind)
             DO UPDATE SET enabled = excluded.enabled",
        )
        .bind(provider_id)
        .bind(*kind)
        .bind(enabled as i64)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// The notifications section (cards and modals), returned by htmx
/// upsert / delete and `GET /system/notifications/section`.
#[derive(Template)]
#[template(path = "partials/system/notifications/list.html")]
struct NotificationSectionPartial {
    notification_providers: Vec<ProviderView>,
    notification_event_toggles: Vec<EventToggleView>,
}

impl NotificationSectionPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// The Add modal's body: an empty form with `DEFAULT_ON_EVENT_KINDS`
/// checked.
#[derive(Template)]
#[template(path = "partials/system/notifications/add_form_body.html")]
struct NotificationAddFormPartial {
    notification_event_toggles: Vec<EventToggleView>,
}

impl NotificationAddFormPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// The Edit modal's body, filled from the row. Write-only fields render
/// blank (see the module docs).
#[derive(Template)]
#[template(path = "partials/system/notifications/edit_form_body.html")]
struct NotificationEditFormPartial {
    row: ProviderView,
    notification_event_toggles: Vec<EventToggleView>,
}

impl NotificationEditFormPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// `GET /system/notifications/section`: the section alone.
pub async fn notifications_section(State(state): State<AppState>) -> Response {
    let providers = load_provider_views(&state.db).await;
    NotificationSectionPartial {
        notification_providers: providers,
        notification_event_toggles: matrix_view(&state.db, None).await,
    }
    .into_html_ok()
}

/// `GET /system/notifications/add-form`: a fresh Add modal body, fetched
/// when the modal opens.
pub async fn notifications_add_form(State(state): State<AppState>) -> Response {
    NotificationAddFormPartial {
        notification_event_toggles: matrix_view(&state.db, None).await,
    }
    .into_html_ok()
}

/// `GET /system/notifications/{id}/edit-form`: the Edit modal body, 404
/// when the provider is gone (a stale tab).
pub async fn notifications_edit_form(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let providers = load_provider_views(&state.db).await;
    let Some(row) = providers.iter().find(|p| p.id == id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Html(format!(
                "<div class=\"modal-body\"><p class=\"form-hint\">\
                 Provider #{id} no longer exists. Close this modal and refresh the page.\
                 </p></div>"
            )),
        )
            .into_response();
    };
    let toggles = matrix_view(&state.db, Some(id)).await;
    NotificationEditFormPartial {
        row,
        notification_event_toggles: toggles,
    }
    .into_html_ok()
}

fn redirect_with_err(is_htmx: bool, err: &str) -> Response {
    let encoded = urlencoding_encode(err);
    htmx_aware_redirect(
        is_htmx,
        &format!("/system?tab=notifications&error={encoded}"),
    )
    .into_response()
}

/// Percent-encoder for the error redirect, to avoid a dependency.
fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The `edit_id` of a page query.
pub fn parse_edit_id(query: &Query<EditQuery>) -> Option<i64> {
    query.edit_id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    #[test]
    fn parse_webhook_headers_skips_empty_and_comment_lines() {
        let input = "# comment\n\nX-A: 1\n  \n# another\nX-B:  spaces around\n";
        let parsed = parse_webhook_headers(input).unwrap();
        assert_eq!(
            parsed,
            vec![
                ("X-A".into(), "1".into()),
                ("X-B".into(), "spaces around".into()),
            ]
        );
    }

    #[test]
    fn parse_webhook_headers_rejects_lines_without_colon() {
        let r = parse_webhook_headers("Authorization Bearer token");
        let err = r.expect_err("must reject");
        assert!(err.contains("missing ':'"), "got: {err}");
    }

    #[test]
    fn parse_webhook_headers_rejects_empty_name() {
        let r = parse_webhook_headers(": bare-value");
        let err = r.expect_err("must reject");
        assert!(err.contains("empty name"), "got: {err}");
    }

    #[tokio::test]
    async fn persist_matrix_round_trips_form_to_db_and_back() {
        let db = in_memory_pool().await;
        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json)
             VALUES (1, 'p', 'webhook', 1, '{}')",
        )
        .execute(&db)
        .await
        .unwrap();
        let mut form_events = std::collections::HashMap::new();
        form_events.insert("event_Grabbed".into(), "on".into());
        form_events.insert("event_Imported".into(), "on".into());
        // ImportFailed omitted: must produce enabled=0.
        persist_matrix(&db, 1, &form_events).await.unwrap();
        let m = store::matrix_for_provider(&db, 1).await.unwrap();
        assert_eq!(m.get("Grabbed"), Some(&true));
        assert_eq!(m.get("Imported"), Some(&true));
        assert_eq!(m.get("ImportFailed"), Some(&false));
        // Every event kind has a row regardless of form input.
        assert_eq!(m.len(), ALL_EVENT_KINDS.len());
    }

    fn webhook_row(url: &str) -> store::ProviderRow {
        store::ProviderRow {
            id: 1,
            name: "p".into(),
            kind: "webhook".into(),
            enabled: true,
            config_json: format!(
                r#"{{"url":"{url}","headers":{{"Authorization":"Bearer hdr-secret-789","X-Title":"Ryokan"}}}}"#
            ),
        }
    }

    fn webhook_form(url: &str, headers: &str) -> UpsertForm {
        UpsertForm {
            id: Some(1),
            name: "p".into(),
            kind: "webhook".into(),
            enabled: Some("on".into()),
            webhook_url: url.into(),
            webhook_secret: "".into(),
            webhook_headers: headers.into(),
            discord_webhook_url: "".into(),
            script_path: "".into(),
            script_timeout_minutes: "".into(),
            kodi: Default::default(),
            events: Default::default(),
        }
    }

    #[test]
    fn a_masked_header_keeps_its_saved_value_only_for_the_same_host() {
        let existing = webhook_row("https://hooks.lan/x");
        let masked = format!("Authorization: {HEADER_VALUE_MASK}\nX-Title: Changed");
        let json = build_webhook_config(
            &webhook_form("https://hooks.lan/y", &masked),
            Some(&existing),
        )
        .unwrap();
        let cfg: webhook::WebhookConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            cfg.headers,
            vec![
                (
                    "Authorization".to_string(),
                    "Bearer hdr-secret-789".to_string()
                ),
                ("X-Title".to_string(), "Changed".to_string()),
            ]
        );
        // A new host never gets the saved value.
        let err = build_webhook_config(
            &webhook_form("https://evil.example/y", &masked),
            Some(&existing),
        )
        .unwrap_err();
        assert!(err.contains("Authorization"), "{err}");
    }

    #[tokio::test]
    async fn the_edit_form_never_carries_a_header_value_or_the_discord_url() {
        let db = in_memory_pool().await;
        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json) VALUES \
             (1, 'hook', 'webhook', 1, ?), (2, 'disc', 'discord', 1, ?)",
        )
        .bind(webhook_row("https://hooks.lan/api/webhook/hook-token-456").config_json)
        .bind(r#"{"webhook_url":"https://discord.com/api/webhooks/1/disc-secret-000"}"#)
        .execute(&db)
        .await
        .unwrap();
        let secrets = ["hdr-secret-789", "disc-secret-000", "hook-token-456"];
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        for id in [1, 2] {
            let resp = notifications_edit_form(
                axum::extract::State(state.clone()),
                axum::extract::Path(id),
            )
            .await;
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let page = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(!secrets.iter().any(|s| page.contains(s)), "{page}");
        }
        // The cards name the webhook's host and nothing after it.
        let cards = NotificationSectionPartial {
            notification_providers: load_provider_views(&db).await,
            notification_event_toggles: Vec::new(),
        }
        .render()
        .unwrap();
        assert!(cards.contains("https://hooks.lan"), "{cards}");
        assert!(!secrets.iter().any(|s| cards.contains(s)), "{cards}");
    }

    #[tokio::test]
    async fn a_failed_lookup_never_wipes_the_saved_secret() {
        // A failed lookup must not read as "no saved row", or a blank
        // secret field would wipe the saved one.
        let db = in_memory_pool().await;
        // Stored as a BLOB, the row reads back as an error while the
        // UPDATE the save runs would still go through.
        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json) \
             VALUES (1, 'hook', 'webhook', 1, CAST(? AS BLOB))",
        )
        .bind(r#"{"url":"https://hooks.lan/x","secret":"shh"}"#)
        .execute(&db)
        .await
        .unwrap();
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let resp = notifications_upsert(
            State(state),
            axum::http::HeaderMap::new(),
            Form(webhook_form("https://hooks.lan/x", "")),
        )
        .await;
        let location = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(location.contains("error="), "{location}");
        let stored: String =
            sqlx::query_scalar("SELECT CAST(config_json AS TEXT) FROM notification_providers")
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(stored.contains("shh"), "{stored}");
    }

    #[test]
    fn a_blank_webhook_url_keeps_the_saved_one() {
        // The URL is write-only, so the edit form posts it blank.
        let existing = webhook_row("https://hooks.lan/api/webhook/hook-token-456");
        let masked = format!("Authorization: {HEADER_VALUE_MASK}");
        let json = build_webhook_config(&webhook_form("", &masked), Some(&existing)).unwrap();
        let cfg: webhook::WebhookConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.url, "https://hooks.lan/api/webhook/hook-token-456");
        assert_eq!(
            cfg.headers,
            vec![(
                "Authorization".to_string(),
                "Bearer hdr-secret-789".to_string()
            )],
            "the kept URL is the same destination"
        );
        assert!(
            build_webhook_config(&webhook_form("", ""), None).is_err(),
            "a new provider needs a URL"
        );
    }

    #[test]
    fn build_webhook_config_preserves_secret_on_empty_submit() {
        // A blank secret field while renaming keeps the stored secret.
        let existing = store::ProviderRow {
            id: 1,
            name: "p".into(),
            kind: "webhook".into(),
            enabled: true,
            config_json: r#"{"url":"https://example.com/x","secret":"shh"}"#.into(),
        };
        let form = UpsertForm {
            id: Some(1),
            name: "p".into(),
            kind: "webhook".into(),
            enabled: Some("on".into()),
            webhook_url: "https://example.com/x".into(),
            webhook_secret: "".into(),
            webhook_headers: "".into(),
            discord_webhook_url: "".into(),
            script_path: "".into(),
            script_timeout_minutes: "".into(),
            kodi: Default::default(),
            events: Default::default(),
        };
        let json = build_webhook_config(&form, Some(&existing)).unwrap();
        let cfg: webhook::WebhookConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.secret.as_deref(), Some("shh"));
    }

    #[test]
    fn build_webhook_config_clears_secret_on_sentinel() {
        let existing = store::ProviderRow {
            id: 1,
            name: "p".into(),
            kind: "webhook".into(),
            enabled: true,
            config_json: r#"{"url":"https://example.com/x","secret":"shh"}"#.into(),
        };
        let form = UpsertForm {
            id: Some(1),
            name: "p".into(),
            kind: "webhook".into(),
            enabled: Some("on".into()),
            webhook_url: "https://example.com/x".into(),
            webhook_secret: CLEAR_SENTINEL.into(),
            webhook_headers: "".into(),
            discord_webhook_url: "".into(),
            script_path: "".into(),
            script_timeout_minutes: "".into(),
            kodi: Default::default(),
            events: Default::default(),
        };
        let json = build_webhook_config(&form, Some(&existing)).unwrap();
        let cfg: webhook::WebhookConfig = serde_json::from_str(&json).unwrap();
        assert!(cfg.secret.is_none());
    }

    #[test]
    fn a_blank_secret_keeps_the_saved_one_only_for_the_same_host() {
        let existing = store::ProviderRow {
            config_json: r#"{"url":"https://hooks.lan/x","secret":"shh"}"#.into(),
            ..webhook_row("https://hooks.lan/x")
        };
        let json = build_webhook_config(&webhook_form("https://hooks.lan/y", ""), Some(&existing))
            .unwrap();
        let cfg: webhook::WebhookConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.secret.as_deref(), Some("shh"));
        let err =
            build_webhook_config(&webhook_form("https://evil.example/x", ""), Some(&existing))
                .unwrap_err();
        assert!(err.contains("HMAC secret"), "{err}");
        // A new secret, or Clear, still works for a new host.
        let typed = UpsertForm {
            webhook_secret: "new-secret".into(),
            ..webhook_form("https://evil.example/x", "")
        };
        let json = build_webhook_config(&typed, Some(&existing)).unwrap();
        let cfg: webhook::WebhookConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.secret.as_deref(), Some("new-secret"));
        let cleared = UpsertForm {
            webhook_secret: CLEAR_SENTINEL.into(),
            ..webhook_form("https://evil.example/x", "")
        };
        assert!(build_webhook_config(&cleared, Some(&existing)).is_ok());
    }

    #[test]
    fn build_webhook_config_preserves_user_authored_header_order() {
        // Headers keep the order typed. Z-First before A-Second, so an
        // alphabetizing map would fail.
        let form = UpsertForm {
            id: None,
            name: "p".into(),
            kind: "webhook".into(),
            enabled: Some("on".into()),
            webhook_url: "https://example.com/x".into(),
            webhook_secret: "".into(),
            webhook_headers: "Z-First: 1\nA-Second: 2".into(),
            discord_webhook_url: "".into(),
            script_path: "".into(),
            script_timeout_minutes: "".into(),
            kodi: Default::default(),
            events: Default::default(),
        };
        let json = build_webhook_config(&form, None).unwrap();
        let cfg: webhook::WebhookConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            cfg.headers
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>(),
            vec!["Z-First", "A-Second"],
            "header order must match user-authored input, not alphabetical"
        );
    }

    #[test]
    fn build_webhook_config_rejects_reserved_header() {
        let form = UpsertForm {
            id: None,
            name: "p".into(),
            kind: "webhook".into(),
            enabled: Some("on".into()),
            webhook_url: "https://example.com/x".into(),
            webhook_secret: "".into(),
            webhook_headers: "Content-Type: text/plain".into(),
            discord_webhook_url: "".into(),
            script_path: "".into(),
            script_timeout_minutes: "".into(),
            kodi: Default::default(),
            events: Default::default(),
        };
        let r = build_webhook_config(&form, None);
        assert!(r.is_err());
    }

    #[test]
    fn build_discord_config_preserves_url_on_empty_submit() {
        let existing = store::ProviderRow {
            id: 1,
            name: "p".into(),
            kind: "discord".into(),
            enabled: true,
            config_json: r#"{"webhook_url":"https://discord.com/api/webhooks/1/abc"}"#.into(),
        };
        let form = UpsertForm {
            id: Some(1),
            name: "p".into(),
            kind: "discord".into(),
            enabled: Some("on".into()),
            webhook_url: "".into(),
            webhook_secret: "".into(),
            webhook_headers: "".into(),
            discord_webhook_url: "".into(),
            script_path: "".into(),
            script_timeout_minutes: "".into(),
            kodi: Default::default(),
            events: Default::default(),
        };
        let json = build_discord_config(&form, Some(&existing)).unwrap();
        let cfg: discord::DiscordConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.webhook_url, "https://discord.com/api/webhooks/1/abc");
    }

    #[tokio::test]
    async fn matrix_view_seeds_default_on_for_fresh_create_form() {
        let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy");
        let view = matrix_view(&db, None).await;
        let pre_checked: Vec<_> = view.iter().filter(|e| e.enabled).map(|e| &e.kind).collect();
        assert!(pre_checked.iter().any(|k| *k == "Grabbed"));
        assert!(pre_checked.iter().any(|k| *k == "Imported"));
        assert!(pre_checked.iter().any(|k| *k == "ImportFailed"));
        assert!(
            pre_checked
                .iter()
                .any(|k| *k == "ExternalSyncReLinkRequired")
        );
        assert!(!pre_checked.iter().any(|k| *k == "Health"));
    }

    // ── Kodi ──

    const KODI: &str = r#"{"host":"kodi.lan","port":8081,"ssl":false,"url_base":"/jsonrpc","username":"tv","password":"kodi-pass-123","notify":true,"display_secs":9,"update_library":true,"clean_library":true,"always_update":false}"#;

    async fn kodi_state() -> AppState {
        let db = in_memory_pool().await;
        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json) \
             VALUES (1, 'tv', 'kodi', 1, ?)",
        )
        .bind(KODI)
        .execute(&db)
        .await
        .unwrap();
        crate::test_support::build_test_app_state(db, None)
    }

    /// Posts `body` as the page does, and answers the error shown, if any.
    async fn post(state: &AppState, body: &str) -> Option<String> {
        use axum::extract::FromRequest;
        let request = axum::http::Request::post("/system/notifications/upsert")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let form = Form::from_request(request, &()).await.unwrap();
        let resp =
            notifications_upsert(State(state.clone()), axum::http::HeaderMap::new(), form).await;
        let location = resp.headers()[axum::http::header::LOCATION]
            .to_str()
            .unwrap();
        location
            .split_once("error=")
            .map(|(_, error)| error.to_string())
    }

    async fn saved(state: &AppState, id: i64) -> kodi::KodiConfig {
        let row = store::get_provider(&state.db, id).await.unwrap().unwrap();
        assert_eq!(row.kind, "kodi");
        serde_json::from_str(&row.config_json).unwrap()
    }

    #[tokio::test]
    async fn a_kodi_is_saved_as_the_form_was_filled() {
        let db = in_memory_pool().await;
        let state = crate::test_support::build_test_app_state(db, None);
        let body = "name=tv&kind=kodi&enabled=on&event_Imported=on&event_Deleted=on\
                    &kodi_host=192.168.1.20&kodi_port=443&kodi_ssl=on&kodi_url_base=%2Fkodi%2Fjsonrpc\
                    &kodi_username=tv&kodi_password=p%26ss&kodi_display_secs=7&kodi_notify=on\
                    &kodi_clean_library=on";
        assert_eq!(post(&state, body).await, None);
        let config = saved(&state, 1).await;
        assert_eq!(
            config.url().unwrap().as_str(),
            "https://192.168.1.20/kodi/jsonrpc"
        );
        assert_eq!((&*config.username, &*config.password), ("tv", "p&ss"));
        assert_eq!((config.notify, config.display_secs), (true, 7));
        assert_eq!((config.update_library, config.clean_library), (false, true));
        assert!(!config.always_update);
        let ticked = store::matrix_for_provider(&state.db, 1).await.unwrap();
        assert!(ticked["Deleted"] && !ticked["Grabbed"]);
        let providers = state.notification_providers.read().await.clone();
        assert_eq!(providers[0].kind(), "kodi");

        // Blank fields are the defaults.
        assert_eq!(
            post(&state, "name=tv&kind=kodi&kodi_host=kodi.lan").await,
            None
        );
        let config = saved(&state, 2).await;
        assert_eq!(
            config.url().unwrap().as_str(),
            "http://kodi.lan:8080/jsonrpc"
        );
        assert_eq!(config.display_secs, 5);
    }

    #[tokio::test]
    async fn a_kodi_that_can_t_work_is_refused_on_save() {
        let db = in_memory_pool().await;
        let state = crate::test_support::build_test_app_state(db, None);
        for (fields, expected) in [
            ("kodi_host=", "Host+is+required"),
            ("kodi_host=http%3A%2F%2Fkodi.lan", "Enter+the+host+alone"),
            ("kodi_host=kodi.lan&kodi_port=0", "Port+must+be"),
            ("kodi_host=kodi.lan&kodi_port=70000", "Port+must+be"),
            (
                "kodi_host=kodi.lan&kodi_display_secs=1",
                "Display+time+must+be",
            ),
        ] {
            let error = post(&state, &format!("name=tv&kind=kodi&{fields}")).await;
            let error = error.unwrap_or_else(|| panic!("{fields} was saved"));
            assert!(error.starts_with(expected), "{fields}: {error}");
        }
        assert!(load_provider_views(&state.db).await.is_empty());
    }

    #[tokio::test]
    async fn a_blank_kodi_password_is_kept_for_the_same_box_only() {
        let state = kodi_state().await;
        let form = "id=1&name=tv&kind=kodi&enabled=on&kodi_username=tv";
        let same = format!("{form}&kodi_host=kodi.lan&kodi_port=8081&kodi_url_base=%2Fother");
        assert_eq!(post(&state, &same).await, None);
        let config = saved(&state, 1).await;
        assert_eq!(config.password, "kodi-pass-123");
        assert_eq!(config.url_base, "/other");

        for address in [
            "kodi_host=other.lan&kodi_port=8081",
            "kodi_host=kodi.lan&kodi_port=8082",
            "kodi_host=kodi.lan&kodi_port=8081&kodi_ssl=on",
        ] {
            let error = post(&state, &format!("{form}&{address}")).await;
            assert!(
                error.is_some_and(|e| e.contains("saved+secret")),
                "{address}"
            );
            assert_eq!(saved(&state, 1).await.host, "kodi.lan");
        }

        let typed = format!("{form}&kodi_host=other.lan&kodi_password=new");
        assert_eq!(post(&state, &typed).await, None);
        assert_eq!(saved(&state, 1).await.password, "new");
        let cleared = format!("{form}&kodi_host=other.lan&kodi_password={CLEAR_SENTINEL}");
        assert_eq!(post(&state, &cleared).await, None);
        assert_eq!(saved(&state, 1).await.password, "");
    }

    #[tokio::test]
    async fn a_kodi_shows_its_settings_and_never_its_password() {
        let state = kodi_state().await;
        let read = async |resp: Response| {
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await;
            String::from_utf8(bytes.unwrap().to_vec()).unwrap()
        };
        let section = read(notifications_section(State(state.clone())).await).await;
        assert!(
            section.contains("notif-kind-pill-kodi\">Kodi<"),
            "{section}"
        );
        assert!(section.contains("<code>http://kodi.lan:8081</code>"));
        // The Add form in the section starts from the defaults.
        for field in [
            r#"<option value="kodi" data-events="Grabbed Imported Deleted">Kodi</option>"#,
            r#"name="kodi_port" min="1" max="65535" step="1" value="8080""#,
            r#"name="kodi_update_library" checked"#,
        ] {
            assert!(section.contains(field), "{field}: {section}");
        }

        let form = read(notifications_edit_form(State(state), Path(1)).await).await;
        for field in [
            r#"data-events="Grabbed Imported Deleted" selected>Kodi</option>"#,
            r#"name="kodi_host" autocomplete="off" spellcheck="false" value="kodi.lan""#,
            r#"value="8081""#,
            r#"step="1" value="9""#,
            r#"name="kodi_notify" checked"#,
            r#"name="kodi_clean_library" checked"#,
            r#"data-notif-clear-secret="notif-edit-kodi-1-password""#,
            crate::handlers::secret_field::KEEP_PLACEHOLDER,
        ] {
            assert!(form.contains(field), "{field}: {form}");
        }
        assert!(!form.contains(r#"name="kodi_always_update" checked"#));
        for page in [section, form] {
            assert!(!page.contains("kodi-pass-123"), "{page}");
        }
    }

    // ── custom script ──

    /// An executable shell script in a fresh folder.
    fn temp_script(mode: u32) -> (tempfile::TempDir, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("after-import.sh");
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let text = path.to_str().unwrap().to_string();
        (dir, text)
    }

    fn script_form(path: &str, minutes: &str) -> UpsertForm {
        UpsertForm {
            kind: "script".into(),
            script_path: path.into(),
            script_timeout_minutes: minutes.into(),
            ..webhook_form("", "")
        }
    }

    #[tokio::test]
    async fn a_script_saves_its_path_and_time_limit() {
        let (_dir, path) = temp_script(0o755);
        let db = in_memory_pool().await;

        let json = build_script_config(&script_form(&format!("  {path} "), "45"), &db, true)
            .await
            .unwrap();
        let cfg: script::ScriptConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.path, path, "trimmed, otherwise as typed");
        assert_eq!(cfg.timeout_secs, 45 * 60);

        // A blank limit is the default, not zero.
        let json = build_script_config(&script_form(&path, ""), &db, true)
            .await
            .unwrap();
        let cfg: script::ScriptConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg.timeout_minutes(), script::DEFAULT_TIMEOUT_MINUTES);
    }

    #[tokio::test]
    async fn a_script_that_would_never_run_is_refused_on_save() {
        let db = in_memory_pool().await;
        let err = |form: UpsertForm| {
            let db = db.clone();
            async move { build_script_config(&form, &db, true).await.unwrap_err() }
        };

        assert_eq!(err(script_form("", "30")).await, "Script path is required");
        assert!(
            err(script_form("/bin/sh", "30"))
                .await
                .contains("system folder")
        );
        let (_dir, plain) = temp_script(0o644);
        assert!(
            err(script_form(&plain, "30"))
                .await
                .contains("isn't executable")
        );

        let (_dir, path) = temp_script(0o755);
        for limit in ["0", "1441", "soon", "-5"] {
            let e = err(script_form(&path, limit)).await;
            assert!(e.contains("Time limit must be"), "{limit}: {e}");
        }
    }

    #[tokio::test]
    async fn nothing_is_saved_as_a_script_while_scripts_are_turned_off() {
        // RYOKAN_CUSTOM_SCRIPTS=0. The path is fine; the kind is not.
        let (_dir, path) = temp_script(0o755);
        let db = in_memory_pool().await;
        let err = build_script_config(&script_form(&path, "30"), &db, false)
            .await
            .unwrap_err();
        assert!(err.contains("RYOKAN_CUSTOM_SCRIPTS"), "{err}");
    }

    #[tokio::test]
    async fn a_script_shows_its_path_on_the_card_and_in_the_form() {
        let db = in_memory_pool().await;
        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json) VALUES \
             (1, 'encode', 'script', 1, ?)",
        )
        .bind(r#"{"path":"/config/scripts/after-import.sh","timeout_secs":2700}"#)
        .execute(&db)
        .await
        .unwrap();

        let views = load_provider_views(&db).await;
        assert_eq!(views[0].script_path, "/config/scripts/after-import.sh");
        assert_eq!(views[0].script_timeout_minutes, 45);

        let cards = NotificationSectionPartial {
            notification_providers: views,
            notification_event_toggles: matrix_view(&db, None).await,
        }
        .render()
        .unwrap();
        assert!(
            cards.contains("notif-kind-pill-script\">Script<"),
            "{cards}"
        );
        assert!(
            cards.contains("<code>/config/scripts/after-import.sh</code>"),
            "{cards}"
        );
        // The Add form inside the section offers the kind and its fields.
        assert!(cards.contains(r#"<option value="script">Custom script</option>"#));
        assert!(cards.contains(r#"name="script_path""#));
        assert!(
            cards.contains(
                r#"name="script_timeout_minutes" min="1" max="1440" step="1" value="30""#
            )
        );

        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let resp =
            notifications_edit_form(axum::extract::State(state), axum::extract::Path(1)).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let form = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            form.contains(r#"<option value="script" selected>Custom script</option>"#),
            "{form}"
        );
        assert!(
            form.contains(r#"value="/config/scripts/after-import.sh""#),
            "{form}"
        );
        assert!(form.contains(r#"step="1" value="45""#), "{form}");
        assert!(
            !form.contains("turned off by the"),
            "scripts are allowed here"
        );
    }

    #[test]
    fn urlencoding_encode_preserves_unreserved_and_escapes_others() {
        assert_eq!(urlencoding_encode("hello-world"), "hello-world");
        assert_eq!(urlencoding_encode("a b"), "a+b");
        assert_eq!(urlencoding_encode("a&b"), "a%26b");
        assert_eq!(urlencoding_encode("a/b?c"), "a%2Fb%3Fc");
    }
}
