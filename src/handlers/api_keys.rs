//! API-key CRUD endpoints for Settings → API Keys, behind cookie auth.
//!
//! The plaintext comes back from `create` and `reveal` (the list's Show
//! and Copy), never from the list. Both rely on the site-wide
//! `Cache-Control: no-store` from `handlers::security_headers` to keep
//! the key out of a disk cache: don't give either its own cache policy.
//!
//! Wire shapes:
//! - `GET /api/api-keys` → list of `ApiKeyView` (no plaintext, no hash).
//! - `POST /api/api-keys` (form: name + scopes) → `CreatedKey { plaintext, view }`.
//! - `GET /api/api-keys/{id}/reveal` → `{ plaintext }`.
//! - `POST /api/api-keys/{id}/toggle` (form: enabled) → updated `ApiKeyView`.
//! - `POST /api/api-keys/{id}/delete` → 204.
//!
//! The Settings tab's own endpoints:
//! The tab posts through htmx to `/settings/api-keys/*` (the `ui_*`
//! handlers below), which run the same handler and answer with the
//! cards partial rendered from the table.
//!
//! - `POST /settings/api-keys/create` → the new key to copy, plus out
//!   of band the list and the form's error line. Every error is a 200
//!   with only the error line filled: `noSwap` in `base.html` skips the
//!   swap on a 4xx or 5xx and the message would never show.
//! - `POST /settings/api-keys/{id}/toggle` → the cards.
//! - `POST /settings/api-keys/{id}/delete` → the cards.

use askama::Template;
use axum::{
    Form, Json,
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::models::api_key::{self, ApiKey};
use crate::models::log::LogCategory;
use crate::services::logger;

/// Shape returned from list / create / toggle. Never carries the hash.
/// Display strings sit beside the raw Unix timestamps so API callers
/// get the same dates the cards show.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ApiKeyView {
    pub id: i64,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub enabled: bool,
    /// `ApiKey::created_at_display`, the string the template renders.
    pub created_display: String,
    /// Same shape, `"Never"` for an unused key.
    pub last_used_display: String,
}

impl From<ApiKey> for ApiKeyView {
    fn from(k: ApiKey) -> Self {
        ApiKeyView {
            id: k.id,
            name: k.name.clone(),
            scopes: k.scopes.clone(),
            created_at: k.created_at,
            last_used_at: k.last_used_at,
            enabled: k.enabled,
            created_display: k.created_at_display(),
            last_used_display: k.last_used_display(),
        }
    }
}

/// Response from `POST /api/api-keys`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CreatedKey {
    pub plaintext: String,
    pub view: ApiKeyView,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateApiKeyForm {
    pub name: String,
    /// Comma-separated scopes, as the dialog's checkbox group posts them.
    /// Empty is refused rather than creating a key that can do nothing.
    #[serde(default)]
    pub scopes: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ToggleApiKeyForm {
    pub enabled: bool,
}

/// `GET /api/api-keys`: every key, newest first.
#[utoipa::path(
    get,
    path = "/api/api-keys",
    tag = "API Keys",
    summary = "List API keys",
    responses((status = 200, description = "Newest-first list", body = Vec<ApiKeyView>)),
)]
pub async fn list(
    State(state): State<AppState>,
) -> Result<Json<Vec<ApiKeyView>>, (StatusCode, String)> {
    let rows = api_key::list(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(rows.into_iter().map(ApiKeyView::from).collect()))
}

/// `POST /api/api-keys`: mint a new key.
#[utoipa::path(
    post,
    path = "/api/api-keys",
    tag = "API Keys",
    summary = "Create an API key",
    request_body = CreateApiKeyForm,
    responses(
        (status = 200, description = "Newly minted key (plaintext shown once)", body = CreatedKey),
        (status = 400, description = "Validation error (empty name, unknown scope)"),
    ),
)]
pub async fn create(
    State(state): State<AppState>,
    Form(form): Form<CreateApiKeyForm>,
) -> Result<Json<CreatedKey>, (StatusCode, String)> {
    let scopes: Vec<String> = form
        .scopes
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if scopes.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Pick at least one scope".to_string(),
        ));
    }
    let (id, plaintext) = api_key::create(&state.db, &form.name, &scopes)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    // Re-read for the `created_at` and `enabled` the SQL defaults set.
    let rows = api_key::list(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let row = rows.into_iter().find(|r| r.id == id).ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Created row not found".to_string(),
        )
    })?;

    logger::info(
        &state.db,
        LogCategory::Auth,
        "API key created",
        &format!(
            "id={} name={} scopes={:?}",
            row.id,
            crate::handlers::auth::sanitize_for_log(&row.name),
            row.scopes,
        ),
    )
    .await;

    Ok(Json(CreatedKey {
        plaintext,
        view: ApiKeyView::from(row),
    }))
}

/// `POST /api/api-keys/{id}/toggle`: set the `enabled` flag.
#[utoipa::path(
    post,
    path = "/api/api-keys/{id}/toggle",
    tag = "API Keys",
    summary = "Enable / disable an API key",
    request_body = ToggleApiKeyForm,
    params(("id" = i64, Path, description = "API key id")),
    responses(
        (status = 200, description = "Updated row", body = ApiKeyView),
        (status = 404, description = "Key not found"),
    ),
)]
pub async fn toggle(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<ToggleApiKeyForm>,
) -> Result<Json<ApiKeyView>, (StatusCode, String)> {
    api_key::set_enabled(&state.db, id, form.enabled)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let rows = api_key::list(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let row = rows
        .into_iter()
        .find(|r| r.id == id)
        .ok_or((StatusCode::NOT_FOUND, "Key not found".to_string()))?;
    logger::info(
        &state.db,
        LogCategory::Auth,
        if form.enabled {
            "API key enabled"
        } else {
            "API key disabled"
        },
        &format!(
            "id={} name={}",
            row.id,
            crate::handlers::auth::sanitize_for_log(&row.name)
        ),
    )
    .await;
    Ok(Json(ApiKeyView::from(row)))
}

/// `GET /api/api-keys/{id}/reveal`: the key's plaintext. Cookie auth
/// only; a scoped key never reaches it.
///
/// 404 covers both an unknown id and a row from the older hashed
/// schema, which has no plaintext (the user recreates the key).
///
/// Deliberately not audit-logged: every Show and Copy calls it, which
/// would bury the Auth log's real events, and the caller is already
/// signed in. Sonarr and Jellyfin don't log key reads either.
#[utoipa::path(
    get,
    path = "/api/api-keys/{id}/reveal",
    tag = "API Keys",
    summary = "Reveal the plaintext for an API key",
    params(("id" = i64, Path, description = "API key id")),
    responses(
        (status = 200, description = "Plaintext key", body = serde_json::Value),
        (status = 404, description = "Key not found or has no recoverable plaintext"),
    ),
)]
pub async fn reveal(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let plaintext = api_key::get_plaintext(&state.db, id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let Some(plaintext) = plaintext else {
        return Err((
            StatusCode::NOT_FOUND,
            "Key not found, or its row predates the plaintext-storage rewrite. Delete and recreate the key to recover the plaintext.".to_string(),
        ));
    };
    Ok(Json(serde_json::json!({ "plaintext": plaintext })))
}

/// `POST /api/api-keys/{id}/delete`: drop a key. Idempotent. A POST,
/// not DELETE, like every other state-changing route here.
#[utoipa::path(
    post,
    path = "/api/api-keys/{id}/delete",
    tag = "API Keys",
    summary = "Delete an API key",
    params(("id" = i64, Path, description = "API key id")),
    responses((status = 204, description = "Deleted")),
)]
pub async fn delete(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, (StatusCode, String)> {
    // The name, for the audit line. `None` is "no such key": still a
    // 204, but the Auth log must not record a deletion that never
    // happened. A failed lookup logs by id, since a key may have gone.
    let name_for_log = match api_key::list(&state.db).await {
        Ok(rows) => rows.into_iter().find(|r| r.id == id).map(|r| r.name),
        Err(_) => Some(format!("id={id}")),
    };

    api_key::delete(&state.db, id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if let Some(name_for_log) = name_for_log {
        logger::info(
            &state.db,
            LogCategory::Auth,
            "API key deleted",
            &format!(
                "id={} name={}",
                id,
                crate::handlers::auth::sanitize_for_log(&name_for_log)
            ),
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The cards on the Settings tab: every key, then the create tile.
#[derive(Template)]
#[template(path = "partials/settings/api_keys_cards.html")]
struct ApiKeyCardsPartial {
    api_keys: Vec<ApiKey>,
}

/// The answer to a create from the Settings tab: `plaintext` or
/// `error`, never both. `api_keys: None` leaves the list on screen
/// alone, since an empty list swapped in would look like every key
/// was gone.
#[derive(Template)]
#[template(path = "partials/settings/api_keys_created.html")]
struct ApiKeyCreatedPartial {
    plaintext: Option<String>,
    error: Option<String>,
    api_keys: Option<Vec<ApiKey>>,
}

/// The cards, read fresh, after a change that went through. A failed
/// read answers `HX-Refresh`, not an error: the change is in the table,
/// and an error status would flip the switch back or keep a deleted
/// key's card.
async fn cards(state: &AppState) -> Response {
    match api_key::list(&state.db).await {
        Ok(api_keys) => {
            Html(ApiKeyCardsPartial { api_keys }.render().unwrap_or_default()).into_response()
        }
        Err(_) => (StatusCode::OK, [("HX-Refresh", "true")]).into_response(),
    }
}

/// `POST /settings/api-keys/create`: [`create`], answered as HTML for
/// the create dialog.
pub async fn ui_create(
    State(state): State<AppState>,
    Form(form): Form<CreateApiKeyForm>,
) -> Response {
    let partial = match create(State(state.clone()), Form(form)).await {
        Ok(Json(created)) => ApiKeyCreatedPartial {
            plaintext: Some(created.plaintext),
            error: None,
            api_keys: api_key::list(&state.db).await.ok(),
        },
        Err((StatusCode::BAD_REQUEST, message)) => ApiKeyCreatedPartial {
            plaintext: None,
            error: Some(message),
            api_keys: None,
        },
        // A 5xx would not be swapped in (`noSwap`). The key may exist by
        // now, so the message says to look before trying again.
        Err((_, message)) => ApiKeyCreatedPartial {
            plaintext: None,
            error: Some(format!(
                "Could not create the key: {message}. Reload the page to see whether it was created before trying again."
            )),
            api_keys: None,
        },
    };
    Html(partial.render().unwrap_or_default()).into_response()
}

/// `POST /settings/api-keys/{id}/toggle`: [`toggle`], answered with
/// the cards.
pub async fn ui_toggle(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(form): Form<ToggleApiKeyForm>,
) -> Response {
    match toggle(State(state.clone()), Path(id), Form(form)).await {
        Ok(_) => cards(&state).await,
        Err(e) => e.into_response(),
    }
}

/// `POST /settings/api-keys/{id}/delete`: [`delete`], answered with
/// the cards.
pub async fn ui_delete(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match delete(State(state.clone()), Path(id)).await {
        Ok(_) => cards(&state).await,
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};

    #[tokio::test]
    async fn create_returns_plaintext_and_view() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let form = CreateApiKeyForm {
            name: "Cal".into(),
            scopes: "calendar".into(),
        };
        let Json(created) = create(State(state), Form(form)).await.unwrap();
        assert_eq!(created.plaintext.len(), 64);
        assert_eq!(created.view.name, "Cal");
        assert_eq!(created.view.scopes, vec!["calendar".to_string()]);
        assert!(created.view.enabled);
    }

    #[tokio::test]
    async fn create_rejects_empty_scopes() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool, None);
        let form = CreateApiKeyForm {
            name: "X".into(),
            scopes: "".into(),
        };
        let err = create(State(state), Form(form)).await.unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.contains("at least one scope"));
    }

    #[tokio::test]
    async fn create_parses_comma_separated_scopes() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool, None);
        let form = CreateApiKeyForm {
            name: "Multi".into(),
            scopes: "calendar,library:read".into(),
        };
        let Json(created) = create(State(state), Form(form)).await.unwrap();
        assert_eq!(created.view.scopes, vec!["calendar", "library:read"]);
    }

    #[tokio::test]
    async fn create_rejects_unknown_scope() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool, None);
        let form = CreateApiKeyForm {
            name: "Bad".into(),
            scopes: "does-not-exist".into(),
        };
        let err = create(State(state), Form(form)).await.unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn list_returns_created_keys() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let _ = create(
            State(state.clone()),
            Form(CreateApiKeyForm {
                name: "A".into(),
                scopes: "calendar".into(),
            }),
        )
        .await
        .unwrap();
        let Json(views) = list(State(state)).await.unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].name, "A");
    }

    #[tokio::test]
    async fn toggle_flips_enabled_and_returns_view() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let Json(created) = create(
            State(state.clone()),
            Form(CreateApiKeyForm {
                name: "Cal".into(),
                scopes: "calendar".into(),
            }),
        )
        .await
        .unwrap();
        let Json(view) = toggle(
            State(state.clone()),
            Path(created.view.id),
            Form(ToggleApiKeyForm { enabled: false }),
        )
        .await
        .unwrap();
        assert!(!view.enabled);
        let Json(view) = toggle(
            State(state),
            Path(created.view.id),
            Form(ToggleApiKeyForm { enabled: true }),
        )
        .await
        .unwrap();
        assert!(view.enabled);
    }

    #[tokio::test]
    async fn toggle_returns_404_for_unknown_id() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool, None);
        let err = toggle(
            State(state),
            Path(99_999),
            Form(ToggleApiKeyForm { enabled: false }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_removes_row_and_returns_204() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let Json(created) = create(
            State(state.clone()),
            Form(CreateApiKeyForm {
                name: "Cal".into(),
                scopes: "calendar".into(),
            }),
        )
        .await
        .unwrap();
        let status = delete(State(state.clone()), Path(created.view.id))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        let Json(views) = list(State(state)).await.unwrap();
        assert!(views.is_empty());
    }

    #[tokio::test]
    async fn delete_logs_a_deletion_only_when_a_key_was_deleted() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let Json(created) = create(
            State(state.clone()),
            Form(CreateApiKeyForm {
                name: "Cal".into(),
                scopes: "calendar".into(),
            }),
        )
        .await
        .unwrap();
        let audit_rows = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM logs WHERE message = 'API key deleted'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };

        for id in [99, created.view.id, created.view.id] {
            let status = delete(State(state.clone()), Path(id)).await.unwrap();
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        assert_eq!(audit_rows().await, 1, "one key existed, once");
    }

    #[tokio::test]
    async fn delete_is_idempotent_for_unknown_id() {
        // No 404: a double click or a stale card must not show an error.
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool, None);
        let status = delete(State(state), Path(99_999)).await.unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    // ── The Settings tab's HTML endpoints ──

    async fn html(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn seed_key(state: &AppState, name: &str) -> i64 {
        let form = CreateApiKeyForm {
            name: name.into(),
            scopes: "calendar".into(),
        };
        let Json(created) = create(State(state.clone()), Form(form)).await.unwrap();
        created.view.id
    }

    #[tokio::test]
    async fn ui_create_answers_with_the_key_and_the_list_out_of_band() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let form = CreateApiKeyForm {
            name: "Phone calendar".into(),
            scopes: "calendar".into(),
        };
        let (status, body) = html(ui_create(State(state.clone()), Form(form)).await).await;
        assert_eq!(status, StatusCode::OK);

        // The key, in the field the dialog shows it in.
        let plaintext = api_key::get_plaintext(&pool, 1).await.unwrap().unwrap();
        assert_eq!(plaintext.len(), 64);
        assert!(
            body.contains(&format!("value=\"{plaintext}\"")),
            "the new key is in the answer for the dialog to show"
        );
        // The list comes along out of band, with the new card in it.
        let list_at = body
            .find("id=\"api-keys-list\"")
            .expect("the list is in the answer");
        assert!(body[list_at..].contains("hx-swap-oob=\"true\""));
        assert!(body[list_at..].contains("Phone calendar"));
        // So does the form's error line, emptied.
        let error_at = body
            .find("id=\"api-keys-create-error\"")
            .expect("the error line is in the answer");
        let error_tag = &body[error_at..body[error_at..].find('>').unwrap() + error_at];
        assert!(
            error_tag.contains("hidden"),
            "no error to show: {error_tag}"
        );
    }

    #[tokio::test]
    async fn ui_create_shows_what_is_wrong_and_leaves_the_list_alone() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let form = CreateApiKeyForm {
            name: "No scopes".into(),
            scopes: String::new(),
        };
        let (status, body) = html(ui_create(State(state.clone()), Form(form)).await).await;
        // A 200, or htmx would not swap the message in (`noSwap`).
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Pick at least one scope"));
        let error_at = body.find("id=\"api-keys-create-error\"").unwrap();
        let error_tag = &body[error_at..body[error_at..].find('>').unwrap() + error_at];
        assert!(
            !error_tag.contains("hidden"),
            "the error shows: {error_tag}"
        );
        // Nothing for the result step, and no list: an empty list
        // swapped in here would look like every key had been deleted.
        assert!(!body.contains("api-keys-plaintext"));
        assert!(!body.contains("id=\"api-keys-list\""));
        assert!(api_key::list(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn ui_toggle_answers_with_the_cards_as_they_are_now() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let id = seed_key(&state, "Seerr").await;

        let (status, body) = html(
            ui_toggle(
                State(state.clone()),
                Path(id),
                Form(ToggleApiKeyForm { enabled: false }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // A fragment for `#api-keys-list`, not a page.
        assert!(!body.contains("<html"));
        assert!(
            body.contains("api-key-card-disabled"),
            "the card is the disabled one"
        );
        assert!(body.contains("api-key-status-pill-off"));
        assert!(
            body.contains("id=\"api-keys-create-btn\""),
            "the create tile is still last"
        );
        assert!(!api_key::list(&pool).await.unwrap()[0].enabled);
    }

    #[tokio::test]
    async fn ui_toggle_for_a_key_that_is_gone_is_an_error_not_a_list() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let (status, body) = html(
            ui_toggle(
                State(state),
                Path(999),
                Form(ToggleApiKeyForm { enabled: true }),
            )
            .await,
        )
        .await;
        // htmx does not swap a 4xx, and the switch flips itself back.
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains("api-key-card-grid"));
    }

    #[tokio::test]
    async fn ui_delete_answers_with_the_cards_without_the_key() {
        let pool = in_memory_pool().await;
        let state = build_test_app_state(pool.clone(), None);
        let gone = seed_key(&state, "Old tablet").await;
        seed_key(&state, "Seerr").await;

        let (status, body) = html(ui_delete(State(state.clone()), Path(gone)).await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("Old tablet"));
        assert!(body.contains("Seerr"));
        assert!(body.contains("id=\"api-keys-create-btn\""));
        assert_eq!(api_key::list(&pool).await.unwrap().len(), 1);
    }
}
