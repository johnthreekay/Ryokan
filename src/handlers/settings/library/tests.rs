use super::*;
use crate::handlers::settings::naming::{NamingPreviewRequest, naming_preview};
use crate::handlers::settings::tests::page_text;
use crate::services::naming::{
    DEFAULT_EPISODE_FILE_FORMAT, DEFAULT_SEASON_FOLDER_FORMAT, DEFAULT_SERIES_FOLDER_FORMAT,
};
use crate::test_support::{build_test_app_state, in_memory_pool};

/// The page as it is with nothing set up.
fn form() -> LibraryForm {
    LibraryForm {
        media_root: String::new(),
        post_processing_enabled: None,
        post_processing_mode: "hardlink".to_string(),
        import_extra_files: None,
        extra_file_extensions: String::new(),
        import_stall_hours: 24,
        series_folder_format: String::new(),
        season_folder_format: String::new(),
        episode_file_format: String::new(),
        recycle_bin_path: String::new(),
        recycle_bin_age_days: 14,
    }
}

fn templates(series: &str, season: &str, episode: &str) -> LibraryForm {
    LibraryForm {
        series_folder_format: series.to_string(),
        season_folder_format: season.to_string(),
        episode_file_format: episode.to_string(),
        ..form()
    }
}

async fn seed_config(db: &sqlx::SqlitePool) {
    config::save_config(db, &config::Config::default())
        .await
        .expect("seed config");
}

/// Saves `form` over the default settings: the answer and what is stored.
async fn saved(form: LibraryForm) -> (String, config::Config) {
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let page = page_text(submit(State(state), HxRequest(true), Form(form)).await).await;
    (page, config::get_config(&db).await.unwrap().unwrap())
}

#[tokio::test]
async fn a_value_out_of_range_is_brought_back_into_it() {
    for (submitted, expected) in [(36, 36), (0, 0), (-5, 0), (9000, 720)] {
        let (_, cfg) = saved(LibraryForm {
            import_stall_hours: submitted,
            ..form()
        })
        .await;
        assert_eq!(cfg.import_stall_hours, expected, "submitted {submitted}");
    }
    let (_, cfg) = saved(LibraryForm {
        post_processing_mode: "garbage".to_string(),
        ..form()
    })
    .await;
    assert_eq!(cfg.post_processing_mode, "hardlink");
}

/// No media root yet, or one that is there, has nothing to warn about.
#[tokio::test]
async fn a_media_root_is_warned_about_only_when_it_is_not_there() {
    let disk = tempfile::tempdir().unwrap();
    for media_root in [String::new(), disk.path().display().to_string()] {
        let (page, _) = saved(LibraryForm {
            media_root: media_root.clone(),
            ..form()
        })
        .await;
        assert!(page.contains("Settings saved."), "{media_root:?}");
        assert!(!page.contains("not accessible"), "{media_root:?}");
    }

    let (page, _) = saved(LibraryForm {
        media_root: "/nonexistent-test-path-9b3a2".to_string(),
        ..form()
    })
    .await;
    assert!(page.contains("/nonexistent-test-path-9b3a2"));
    // The problem is a warning on the page; the confirmation is only
    // the hidden toast element, with no banner.
    let confirmation = page
        .split(r#"data-ryokan-toast="success""#)
        .nth(1)
        .and_then(|rest| rest.split("</div>").next())
        .unwrap_or("");
    assert!(confirmation.contains("Settings saved."));
    assert!(
        !confirmation.contains("not accessible"),
        "the warning is not part of the confirmation toast"
    );
    let (_, warning) = page
        .split_once(r#"class="alert alert-warn" data-ryokan-toast="warn""#)
        .expect("the warning is a banner of its own");
    assert!(warning.contains("not accessible"));
    assert!(
        !page.contains("alert-success"),
        "a save has no confirmation banner"
    );
    // A folder that isn't there has nothing to accept.
    assert!(!page.contains("This folder is right"), "{page}");
}

/// A save while the library share is not mounted, with the recycle bin
/// inside the media root, creates neither.
#[tokio::test]
async fn a_save_never_creates_a_missing_media_root() {
    let tmp = tempfile::tempdir().unwrap();
    let share = tmp.path().join("nas");
    let media_root = share.join("anime");
    let (page, _) = saved(LibraryForm {
        media_root: media_root.display().to_string(),
        recycle_bin_path: media_root.join(".recycle").display().to_string(),
        ..form()
    })
    .await;
    assert!(page.contains("not accessible"), "{page}");
    assert!(page.contains("Deletes will be refused"), "{page}");
    assert!(!share.exists());
}

#[tokio::test]
async fn custom_templates_round_trip_and_render_previews() {
    let (body, saved) = saved(templates(
        "{series.title} ({series.year})",
        "S{season.number:00}",
        "[{group}] {series.title} - {episode.number:00} [{quality.full}]{ext}",
    ))
    .await;
    assert!(body.contains("Settings saved."), "{body}");
    assert!(
        body.contains("[SubsPlease] Sousou no Frieren - 07 [1080p WEB-DL].mkv"),
        "the saved form re-renders the sample under the episode field: {body}"
    );
    assert!(
        body.contains("Sousou no Frieren (2023)/S01/[SubsPlease]"),
        "{body}"
    );
    assert_eq!(saved.series_folder_format, "{series.title} ({series.year})");
    assert_eq!(saved.season_folder_format, "S{season.number:00}");
    assert_eq!(
        saved.episode_file_format,
        "[{group}] {series.title} - {episode.number:00} [{quality.full}]{ext}"
    );
}

#[tokio::test]
async fn empty_template_fields_store_the_defaults() {
    let (_, saved) = saved(templates("", "  ", "")).await;
    assert_eq!(saved.series_folder_format, DEFAULT_SERIES_FOLDER_FORMAT);
    assert_eq!(saved.season_folder_format, DEFAULT_SEASON_FOLDER_FORMAT);
    assert_eq!(saved.episode_file_format, DEFAULT_EPISODE_FILE_FORMAT);
}

#[tokio::test]
async fn invalid_template_is_rejected_without_saving_anything() {
    let (body, saved) = saved(LibraryForm {
        media_root: "/changed".to_string(),
        ..templates(
            "{series.title}",
            "Season {season.number:00}",
            "{series.title} - {episode.number:00}",
        )
    })
    .await;
    assert!(body.contains("must end with {ext}"), "{body}");
    assert!(
        body.contains("value=\"{series.title} - {episode.number:00}\""),
        "the rejected input stays in the field for editing: {body}"
    );
    assert_eq!(
        saved.media_root, "",
        "nothing on the tab is saved when a template is rejected"
    );
    assert_eq!(saved.episode_file_format, DEFAULT_EPISODE_FILE_FORMAT);
}

#[tokio::test]
async fn preview_endpoint_reports_each_field_and_the_sample_path() {
    let db = in_memory_pool().await;
    seed_config(&db).await;
    sqlx::query("UPDATE config SET media_root = '/srv/media/anime' WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let out = naming_preview(
        State(state.clone()),
        axum::Json(NamingPreviewRequest {
            series_folder_format: "{series.title} ({series.year})".to_string(),
            season_folder_format: String::new(),
            episode_file_format: "{series.title} {episode.number}{ext}".to_string(),
        }),
    )
    .await
    .0;
    assert_eq!(out["ok"], true);
    assert_eq!(out["fields"]["series_folder_format"]["ok"], true);
    assert_eq!(
        out["fields"]["series_folder_format"]["preview"],
        "Sousou no Frieren (2023)"
    );
    assert_eq!(
        out["fields"]["season_folder_format"]["preview"],
        "Season 01"
    );
    assert_eq!(out["fields"]["episode_file_format"]["ok"], false);
    assert!(
        out["fields"]["episode_file_format"]["error"]
            .as_str()
            .unwrap()
            .contains("cannot read the episode number back")
    );
    assert_eq!(out["path"], "", "no combined path while a field is invalid");

    let out = naming_preview(
        State(state),
        axum::Json(NamingPreviewRequest {
            series_folder_format: String::new(),
            season_folder_format: String::new(),
            episode_file_format: String::new(),
        }),
    )
    .await
    .0;
    assert_eq!(
        out["path"],
        "Sousou no Frieren/Season 01/Sousou no Frieren - S01E07 - Like a Fairy Tale.mkv"
    );
    assert!(out["warning"].is_null());
}

#[tokio::test]
async fn a_template_some_titles_break_is_saved_with_a_warning() {
    const TEMPLATE: &str = "{series.title} ({series.year}) {episode.number:00}{ext}";
    const WARNING: &str =
        "Files of Kidou Senshi Gundam: Dai 08 MS Shoutai, for example, get the default name";
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let out = naming_preview(
        State(state),
        axum::Json(NamingPreviewRequest {
            series_folder_format: String::new(),
            season_folder_format: String::new(),
            episode_file_format: TEMPLATE.to_string(),
        }),
    )
    .await
    .0;
    assert_eq!(out["fields"]["episode_file_format"]["ok"], true);
    assert!(out["warning"].as_str().unwrap().contains(WARNING), "{out}");

    let (body, saved) = saved(templates("", "", TEMPLATE)).await;
    assert!(body.contains("Settings saved."), "{body}");
    assert!(body.contains(WARNING), "{body}");
    assert_eq!(saved.episode_file_format, TEMPLATE);
}

#[tokio::test]
async fn preview_warns_past_the_windows_path_limit() {
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let long_root = format!("/{}", "m".repeat(230));
    sqlx::query("UPDATE config SET media_root = ? WHERE id = 1")
        .bind(&long_root)
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let out = naming_preview(
        State(state),
        axum::Json(NamingPreviewRequest {
            series_folder_format: String::new(),
            season_folder_format: String::new(),
            episode_file_format: String::new(),
        }),
    )
    .await
    .0;
    assert!(
        out["warning"]
            .as_str()
            .unwrap()
            .contains("Windows limits paths to 260"),
        "{out}"
    );
}

/// The value of a hidden field of the media root notice's form.
fn notice_field(page: &str, name: &str) -> String {
    let field = format!(r#"<input type="hidden" name="{name}" value=""#);
    let (_, rest) = page
        .split_once(&field)
        .unwrap_or_else(|| panic!("no {name}: {page}"));
    rest.split_once('"').unwrap().0.to_string()
}

/// A media root that looks like an unmounted share's folder
/// (`services::library_root`) is asked about on the Media Library tab, opened
/// or saved, and the button takes the folder that was shown and no other.
#[tokio::test]
async fn a_doubted_media_root_is_taken_by_the_button_that_shows_it() {
    use crate::models::episode_tags;
    use crate::services::library_root::media_root_is_there;
    use crate::test_support::seed_series;

    const DOUBT: &str = "Check that the library is mounted";
    const BUTTON: &str = "This folder is right</button>";

    let db = in_memory_pool().await;
    let disk = tempfile::tempdir().unwrap();
    let root = disk.path().join("anime");
    std::fs::create_dir(&root).unwrap();
    let cfg = config::Config {
        media_root: root.display().to_string(),
        ..Default::default()
    };
    config::save_config(&db, &cfg).await.unwrap();
    let state = build_test_app_state(db.clone(), None);
    let open = |tab: &str| {
        let state = state.clone();
        let tab = Some(tab.to_string());
        async move {
            super::super::build_settings_template(&state, tab, None, None, None, None, None)
                .await
                .render()
                .unwrap()
        }
    };
    let save = |media_root: &str| {
        let state = state.clone();
        let form = LibraryForm {
            media_root: media_root.to_string(),
            ..form()
        };
        async move { page_text(submit(State(state), HxRequest(true), Form(form)).await).await }
    };
    let press = |page: &str, htmx: bool| {
        let state = state.clone();
        let form = MediaRootAcceptForm {
            path: notice_field(page, "path"),
            inode: notice_field(page, "inode").parse().unwrap(),
            entries: notice_field(page, "entries").parse().unwrap(),
        };
        async move {
            page_text(accept_media_root(State(state), HxRequest(htmx), Form(form)).await).await
        }
    };

    // Nothing is on record: an empty folder is a new library.
    assert!(!open("library").await.contains(DOUBT));

    let name = "Show - S01E01.mkv";
    let series_id = seed_series(&db, 1, "Show").await;
    let class = crate::services::source::classify_release_sync(name, None);
    episode_tags::record_grab(&db, series_id, 1, &class, name, "", 5, false)
        .await
        .unwrap();
    episode_tags::mark_completed(&db, series_id, &[1])
        .await
        .unwrap();
    episode_tags::mark_grab_history_completed(&db, series_id, 1, name, 5)
        .await
        .unwrap();
    // Any look in between would have taken the folder.
    sqlx::query("UPDATE config SET library_root_path = ''")
        .execute(&db)
        .await
        .unwrap();

    let shown = open("library").await;
    assert!(shown.contains(DOUBT) && shown.contains(BUTTON), "{shown}");
    assert!(
        !shown.contains("Saved, with a problem"),
        "nothing was saved"
    );
    assert!(!open("quality").await.contains(DOUBT));
    let saved = save(&cfg.media_root).await;
    assert!(saved.contains(DOUBT) && saved.contains(BUTTON), "{saved}");
    assert!(saved.contains("Saved, with a problem"));
    assert!(!saved.contains("is not accessible"), "{saved}");

    // The folder is gone, and then there is another one.
    std::fs::rename(&root, disk.path().join("shown")).unwrap();
    let gone = press(&shown, true).await;
    assert!(gone.contains("can&#39;t be read now"), "{gone}");
    assert!(!gone.contains(BUTTON), "{gone}");
    std::fs::create_dir(&root).unwrap();
    let other = press(&shown, true).await;
    assert!(
        other.contains("has changed since this page was opened"),
        "{other}"
    );
    assert!(
        other.contains(BUTTON),
        "the folder there now is asked about"
    );
    assert!(!media_root_is_there(&db, &cfg).await);
    std::fs::remove_dir(&root).unwrap();
    std::fs::rename(disk.path().join("shown"), &root).unwrap();

    // Another tab saved another path.
    let elsewhere = config::Config {
        media_root: "/nonexistent-test-path-9b3a2".to_string(),
        ..cfg.clone()
    };
    config::save_config(&db, &elsewhere).await.unwrap();
    let moved = press(&shown, true).await;
    assert!(moved.contains("The media root was changed"), "{moved}");
    let now = config::get_config(&db).await.unwrap().unwrap();
    assert_eq!(now.media_root, elsewhere.media_root);
    config::save_config(&db, &cfg).await.unwrap();

    for htmx in [true, false] {
        sqlx::query("UPDATE config SET library_root_path = ''")
            .execute(&db)
            .await
            .unwrap();
        assert!(!media_root_is_there(&db, &cfg).await);
        let answer = press(&shown, htmx).await;
        assert!(answer.contains("This folder is the library now."));
        assert!(!answer.contains(DOUBT), "{answer}");
        // The rest of the tab is left as it is typed.
        assert_eq!(answer.contains("settings-library-form"), !htmx);
        assert!(media_root_is_there(&db, &cfg).await);
        assert!(!open("library").await.contains(DOUBT));
    }
}
