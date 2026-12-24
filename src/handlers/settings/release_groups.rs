//! Settings → Release Groups: the preferred and blocked groups. The source
//! map on the same page saves by row (`settings_groups_upsert`).

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::response::{Html, IntoResponse, Response};
use axum_htmx::HxRequest;
use serde::Deserialize;

use super::{Answer, CONFIG_WRITE_LOCK, save_section};
use crate::AppState;
use crate::models::config;

#[derive(Deserialize)]
pub struct GroupPreferencesForm {
    preferred_groups: String,
    blocked_groups: String,
    /// "Only grab from preferred groups".
    #[serde(default)]
    strict_preferred_groups: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/settings/group_preferences_form.html")]
struct GroupPreferencesFormPartial {
    config: config::Config,
    preferences_saved: String,
    preferences_refused: String,
}

/// `POST /settings/groups/preferences`.
pub async fn submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<GroupPreferencesForm>,
) -> Response {
    let mut answer = save(&state, form).await;
    if !is_htmx {
        return answer.page(&state, "groups").await;
    }
    Html(
        GroupPreferencesFormPartial {
            config: answer.take_cfg(&state).await,
            preferences_saved: answer.message.unwrap_or_default(),
            preferences_refused: answer.error.unwrap_or_default(),
        }
        .render()
        .unwrap_or_default(),
    )
    .into_response()
}

async fn save(state: &AppState, form: GroupPreferencesForm) -> Answer {
    // See `CONFIG_WRITE_LOCK`.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    let Ok(Some(existing)) = config::get_config(&state.db).await else {
        return Answer::no_config_row();
    };
    let cfg = config::Config {
        preferred_groups: form.preferred_groups.trim().to_string(),
        blocked_groups: form.blocked_groups.trim().to_string(),
        strict_preferred_groups: form.strict_preferred_groups.is_some(),
        ..existing
    };
    match save_section(state, "Release Groups", &cfg).await {
        Ok(()) => Answer::saved(cfg, "Settings saved.".to_string()),
        Err(e) => Answer::refused(Some(cfg), e),
    }
}
