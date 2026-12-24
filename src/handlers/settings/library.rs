//! Settings → Media Library: the media root, post-processing, file naming
//! and the recycle bin.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::response::{Html, IntoResponse, Response};
use axum_htmx::HxRequest;
use serde::Deserialize;

use super::{
    Answer, CONFIG_WRITE_LOCK, NamingPanel, naming_or_default, naming_panel, save_section,
};
use crate::AppState;
use crate::models::config;
use crate::services::naming::{self as naming_service, TemplateKind};
use crate::services::{library_root, recycle};

/// The Media Library tab's form.
#[derive(Deserialize)]
pub struct LibraryForm {
    media_root: String,
    #[serde(default)]
    post_processing_enabled: Option<String>,
    post_processing_mode: String,
    #[serde(default)]
    import_extra_files: Option<String>,
    #[serde(default)]
    extra_file_extensions: String,
    /// Hours a finished download may sit with nothing importable before
    /// it is marked failed; 0 = never.
    #[serde(default = "default_import_stall_hours")]
    import_stall_hours: i64,
    /// Naming templates. Empty falls back to the default, so a blank is
    /// never stored.
    #[serde(default)]
    series_folder_format: String,
    #[serde(default)]
    season_folder_format: String,
    #[serde(default)]
    episode_file_format: String,
    /// Recycle bin. Empty disables it.
    #[serde(default)]
    recycle_bin_path: String,
    /// Purge horizon in days; 0 = never auto-purge.
    #[serde(default = "default_recycle_bin_age_days")]
    recycle_bin_age_days: i64,
}

fn default_recycle_bin_age_days() -> i64 {
    14
}

fn default_import_stall_hours() -> i64 {
    24
}

/// The question about a media root that looks like an unmounted share's
/// folder (`library_root::doubted`).
#[derive(Default)]
pub struct MediaRootNotice {
    pub doubted: Option<config::LibraryRoot>,
    /// Shown beside a save that went through, so it is a toast too.
    pub saved: bool,
    /// The answer to its button.
    pub message: Option<String>,
    pub error: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/settings/media_root_notice.html")]
struct MediaRootNoticePartial {
    media_root_notice: MediaRootNotice,
}

#[derive(Template)]
#[template(path = "partials/settings/library_form.html")]
struct LibraryFormPartial {
    naming: NamingPanel,
    config: config::Config,
    media_root_notice: MediaRootNotice,
    message: Option<String>,
    warning: Option<String>,
    error: Option<String>,
}

/// The stored form of the subtitle extension list: lowercase, no
/// dots, deduplicated; blank falls back to the default list.
pub(super) fn normalize_extra_file_extensions(value: &str) -> String {
    let list = crate::services::post_processing::extras::parse_extensions(value);
    if list.is_empty() {
        crate::services::post_processing::extras::DEFAULT_EXTRA_FILE_EXTENSIONS.to_string()
    } else {
        list.join(",")
    }
}

/// `POST /settings/library`.
pub async fn submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<LibraryForm>,
) -> Response {
    let answer = save(&state, form).await;
    respond(&state, answer, is_htmx).await
}

async fn save(state: &AppState, form: LibraryForm) -> Answer {
    // See `CONFIG_WRITE_LOCK`. Dropped before the folder checks below.
    let guard = CONFIG_WRITE_LOCK.lock().await;
    let Ok(Some(existing)) = config::get_config(&state.db).await else {
        return Answer::no_config_row();
    };
    let typed_bin = form.recycle_bin_path.trim().to_string();
    let cfg = config::Config {
        media_root: form.media_root.trim().trim_end_matches('/').to_string(),
        post_processing_enabled: form.post_processing_enabled.is_some(),
        post_processing_mode: match form.post_processing_mode.as_str() {
            "move" | "copy" | "hardlink" => form.post_processing_mode,
            _ => "hardlink".to_string(),
        },
        import_extra_files: form.import_extra_files.is_some(),
        extra_file_extensions: normalize_extra_file_extensions(&form.extra_file_extensions),
        import_stall_hours: form.import_stall_hours.clamp(0, 720),
        series_folder_format: naming_or_default(
            &form.series_folder_format,
            TemplateKind::SeriesFolder,
        ),
        season_folder_format: naming_or_default(
            &form.season_folder_format,
            TemplateKind::SeasonFolder,
        ),
        episode_file_format: naming_or_default(
            &form.episode_file_format,
            TemplateKind::EpisodeFile,
        ),
        recycle_bin_path: typed_bin.trim_end_matches('/').to_string(),
        recycle_bin_age_days: form.recycle_bin_age_days.clamp(0, 3650),
        ..existing
    };

    // The server check is the one that counts; the live preview calls the
    // same function. A rejected template re-renders the input and saves
    // nothing.
    let naming_error = [
        (
            TemplateKind::SeriesFolder,
            cfg.series_folder_format.as_str(),
        ),
        (
            TemplateKind::SeasonFolder,
            cfg.season_folder_format.as_str(),
        ),
        (TemplateKind::EpisodeFile, cfg.episode_file_format.as_str()),
    ]
    .into_iter()
    .find_map(|(kind, template)| naming_service::validate(kind, template).err());
    if let Some(e) = naming_error {
        return Answer::refused(Some(cfg), e);
    }
    if let Err(e) = save_section(state, "Media Library", &cfg).await {
        return Answer::refused(Some(cfg), e);
    }
    drop(guard);

    // `notices` is the toast; `warnings` are problems beside the save and
    // stay on the page.
    let mut notices = vec!["Settings saved.".to_string()];
    let mut warnings: Vec<String> = Vec::new();
    // One that is there and looks unmounted has its own notice.
    if !cfg.media_root.is_empty()
        && !library_root::media_root_is_there(&state.db, &cfg).await
        && library_root::doubted(&state.db, &cfg).await.is_none()
    {
        warnings.push(format!(
            "The media root '{}' is not accessible.",
            cfg.media_root
        ));
    }
    if !typed_bin.is_empty() && cfg.recycle_bin_path.is_empty() {
        warnings.push(format!(
            "The recycle bin path '{typed_bin}' is not allowed. The recycle bin is left off."
        ));
    }
    if !cfg.recycle_bin_path.is_empty() {
        recycle::invalidate_probe_cache();
        match recycle::probe_writable(&cfg.recycle_bin_path, &cfg.media_root).await {
            Ok(()) => {
                let bin = std::path::Path::new(&cfg.recycle_bin_path);
                let root = std::path::Path::new(&cfg.media_root);
                match recycle::same_filesystem(bin, root) {
                    Some(true) => notices.push(
                        "Recycle bin is on the same filesystem as the media root (instant move)."
                            .to_string(),
                    ),
                    Some(false) => notices.push(
                        "Recycle bin is on a different filesystem or Docker mount than the media root. Moves copy then delete, and use extra disk space while in progress."
                            .to_string(),
                    ),
                    None => {}
                }
            }
            Err(e) => warnings.push(format!(
                "The recycle bin '{}' is not writable. Deletes will be refused until this is fixed ({}).",
                cfg.recycle_bin_path, e
            )),
        }
        // Keep the banner flag in step with the fresh probe.
        recycle::check_unwritable(&cfg.recycle_bin_path, &cfg.media_root).await;
    }

    Answer {
        warning: (!warnings.is_empty()).then(|| warnings.join(" ")),
        ..Answer::saved(cfg, notices.join(" "))
    }
}

/// The form partial for HTMX, the full page otherwise.
async fn respond(state: &AppState, mut answer: Answer, is_htmx: bool) -> Response {
    if !is_htmx {
        return answer.page(state, "library").await;
    }
    let config = answer.take_cfg(state).await;
    Html(
        LibraryFormPartial {
            media_root_notice: MediaRootNotice {
                doubted: library_root::doubted(&state.db, &config).await,
                saved: answer.message.is_some(),
                ..Default::default()
            },
            naming: naming_panel(&config),
            config,
            message: answer.message,
            warning: answer.warning,
            error: answer.error,
        }
        .render()
        .unwrap_or_default(),
    )
    .into_response()
}

/// The folder the notice showed.
#[derive(Deserialize)]
pub struct MediaRootAcceptForm {
    path: String,
    inode: i64,
    entries: i64,
}

/// `POST /settings/library/media-root/accept`: the button of the notice
/// about a media root that looks unmounted. The htmx answer is the notice
/// alone, so what is typed in the form below it stays.
pub async fn accept_media_root(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<MediaRootAcceptForm>,
) -> Response {
    let shown = config::LibraryRoot {
        path: form.path,
        inode: form.inode,
        entries: form.entries,
    };
    let guard = CONFIG_WRITE_LOCK.lock().await;
    let cfg = config::get_config(&state.db).await;
    let cfg = cfg.ok().flatten().unwrap_or_default();
    let accepted = library_root::accept(&state.db, &cfg, &shown).await;
    drop(guard);
    let (message, error) = match accepted {
        Ok(()) => (Some("This folder is the library now.".to_string()), None),
        Err(e) => (None, Some(e)),
    };
    if !is_htmx {
        let answer = Answer {
            cfg: Some(cfg),
            message,
            error,
            ..Answer::default()
        };
        return answer.page(&state, "library").await;
    }
    let partial = MediaRootNoticePartial {
        media_root_notice: MediaRootNotice {
            doubted: library_root::doubted(&state.db, &cfg).await,
            message,
            error,
            ..Default::default()
        },
    };
    Html(partial.render().unwrap_or_default()).into_response()
}

#[cfg(test)]
mod tests;
