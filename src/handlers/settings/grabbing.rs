//! Settings → Grabbing: RSS sync, what automatic searches do, the Search
//! page and what happens around a grab.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::response::{Html, IntoResponse, Response};
use axum_htmx::HxRequest;
use serde::Deserialize;

use super::{Answer, CONFIG_WRITE_LOCK, save_section};
use crate::AppState;
use crate::handlers::search::{SearchSort, SortChoice};
use crate::models::config;

/// The Grabbing tab's form. A box left unticked posts nothing.
#[derive(Deserialize)]
pub struct GrabbingForm {
    /// The RSS master switch (Nyaa, indexers and direct feeds). The Nyaa
    /// feed's own toggle is on the Nyaa card (`/settings/indexers/nyaa`).
    #[serde(default)]
    rss_master_enabled: Option<String>,
    rss_interval_minutes: i32,
    #[serde(default)]
    auto_grab_on_add: Option<String>,
    #[serde(default)]
    search_on_monitoring_change: Option<String>,
    #[serde(default)]
    auto_redownload_failed: Option<String>,
    #[serde(default)]
    default_custom_query_tokens: String,
    /// The Search page's order when its address names none, as a
    /// `SearchSort` slug. Absent or unknown keeps the saved one.
    #[serde(default)]
    search_default_sort: Option<String>,
    /// Off, a grab on the Search page of a release not in the library adds
    /// nothing.
    #[serde(default)]
    manual_search_auto_add: Option<String>,
    #[serde(default)]
    grab_preview_mode: Option<String>,
    #[serde(default)]
    misgrab_auto_remove: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/settings/grabbing_form.html")]
struct GrabbingFormPartial {
    config: config::Config,
    search_sorts: Vec<SortChoice>,
    message: Option<String>,
    error: Option<String>,
}

/// The `grab_preview_mode` to save. Unknown values become `batches_only`.
pub(super) fn grab_preview_mode_or_default(posted: Option<&str>) -> String {
    match posted {
        Some("never") => "never".to_string(),
        _ => "batches_only".to_string(),
    }
}

/// The Search page order's rows, the saved one marked. The column
/// (`config.search_default_sort`) is outside `Config`, so it is read here.
pub(super) async fn search_sort_choices(db: &sqlx::SqlitePool) -> Vec<SortChoice> {
    let saved = SearchSort::from_slug(&config::get_search_default_sort(db).await)
        .unwrap_or(SearchSort::Score);
    SearchSort::choices(saved)
}

/// `POST /settings/grabbing`.
pub async fn submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<GrabbingForm>,
) -> Response {
    // Only an order the page knows is stored.
    let sort = form
        .search_default_sort
        .as_deref()
        .and_then(SearchSort::from_slug);
    let mut answer = save(&state, form, sort).await;
    if !is_htmx {
        return answer.page(&state, "grabbing").await;
    }
    Html(
        GrabbingFormPartial {
            config: answer.take_cfg(&state).await,
            // The posted order, so a refused save keeps the pick.
            search_sorts: match sort {
                Some(sort) => SearchSort::choices(sort),
                None => search_sort_choices(&state.db).await,
            },
            message: answer.message,
            error: answer.error,
        }
        .render()
        .unwrap_or_default(),
    )
    .into_response()
}

async fn save(state: &AppState, form: GrabbingForm, sort: Option<SearchSort>) -> Answer {
    // See `CONFIG_WRITE_LOCK`.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    let Ok(Some(existing)) = config::get_config(&state.db).await else {
        return Answer::no_config_row();
    };
    let cfg = config::Config {
        rss_master_enabled: form.rss_master_enabled.is_some(),
        rss_interval_minutes: form.rss_interval_minutes.clamp(1, 60),
        auto_grab_on_add: form.auto_grab_on_add.is_some(),
        search_on_monitoring_change: form.search_on_monitoring_change.is_some(),
        auto_redownload_failed: form.auto_redownload_failed.is_some(),
        default_custom_query_tokens: form.default_custom_query_tokens.trim().to_string(),
        manual_search_auto_add: form.manual_search_auto_add.is_some(),
        grab_preview_mode: grab_preview_mode_or_default(form.grab_preview_mode.as_deref()),
        misgrab_auto_remove: form.misgrab_auto_remove.is_some(),
        ..existing
    };
    if let Err(e) = save_section(state, "Grabbing", &cfg).await {
        return Answer::refused(Some(cfg), e);
    }
    if let Some(sort) = sort
        && let Err(e) = config::set_search_default_sort(&state.db, sort.slug()).await
    {
        return Answer::refused(Some(cfg), format!("Failed to save: {e}"));
    }
    Answer::saved(cfg, "Settings saved.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::settings::tests::{page_text, posted};
    use crate::test_support::{build_test_app_state, in_memory_pool};

    #[test]
    fn an_unknown_grab_preview_mode_becomes_the_default() {
        assert_eq!(grab_preview_mode_or_default(Some("never")), "never");
        for posted in [Some("batches_only"), Some(""), Some("always"), None] {
            assert_eq!(grab_preview_mode_or_default(posted), "batches_only");
        }
    }

    /// Only an order the Search page knows is saved, and the answer shows
    /// the saved one.
    #[tokio::test]
    async fn the_search_page_order_is_saved_when_the_page_knows_it() {
        let db = in_memory_pool().await;
        config::save_config(&db, &config::Config::default())
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        for (posted_sort, stored) in [
            ("", "score"),
            ("&search_default_sort=date", "date"),
            ("&search_default_sort=comments", "date"),
            ("", "date"),
            ("&search_default_sort=score", "score"),
        ] {
            let form = posted(&format!("rss_interval_minutes=15{posted_sort}")).await;
            let page = page_text(submit(State(state.clone()), HxRequest(true), form).await).await;
            assert_eq!(config::get_search_default_sort(&db).await, stored);
            assert!(
                page.contains(&format!(r#"<option value="{stored}" selected>"#)),
                "{posted_sort:?}: {page}"
            );
        }
    }

    #[tokio::test]
    async fn an_interval_out_of_range_is_brought_back_into_it() {
        let db = in_memory_pool().await;
        config::save_config(&db, &config::Config::default())
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        for (typed, stored) in [(0, 1), (60, 60), (61, 60)] {
            let form = posted(&format!("rss_interval_minutes={typed}")).await;
            submit(State(state.clone()), HxRequest(true), form).await;
            let saved = config::get_config(&db).await.unwrap().unwrap();
            assert_eq!(saved.rss_interval_minutes, stored, "{typed}");
        }
    }
}
