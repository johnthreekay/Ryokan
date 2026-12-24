//! Tests for the manual-import wizard handlers: start-form validation,
//! the preview routes, and the confirm / cancel / report routes.

mod moved_tests {
    use super::super::*;

    // The wizard's old address, kept for bookmarks.
    #[tokio::test]
    async fn the_old_address_goes_on_to_the_new_one_with_its_query() {
        let plain = moved(HxRequest(false), RawQuery(None)).await;
        assert_eq!(plain.status(), axum::http::StatusCode::SEE_OTHER);
        assert_eq!(plain.headers()["location"], "/library/import");

        let session = moved(HxRequest(false), RawQuery(Some("session=abc123".into()))).await;
        assert_eq!(
            session.headers()["location"],
            "/library/import?session=abc123"
        );

        // A boosted link is told to navigate, not handed a 3xx whose
        // target htmx would swap into the page it came from.
        let boosted = moved(HxRequest(true), RawQuery(Some("session=abc123".into()))).await;
        assert_eq!(boosted.status(), axum::http::StatusCode::OK);
        assert_eq!(
            boosted.headers()["HX-Redirect"],
            "/library/import?session=abc123"
        );
    }
}

mod validate_tests {
    use super::super::*;

    fn form(path: &str, mode: &str) -> StartForm {
        StartForm {
            path: path.to_string(),
            mode: mode.to_string(),
            follow_symlinks: Some("1".into()),
            include_hidden: None,
        }
    }

    #[test]
    fn validate_requires_media_root_then_path() {
        let err = validate_start(&form("/tmp", "hardlink"), "").unwrap_err();
        assert!(err.contains("media root"), "{err}");
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let err = validate_start(&form("  ", "hardlink"), media.to_str().unwrap()).unwrap_err();
        assert!(err.contains("Enter the folder"), "{err}");
        let err = validate_start(&form("relative/path", "hardlink"), media.to_str().unwrap())
            .unwrap_err();
        assert!(err.contains("absolute"), "{err}");
    }

    #[test]
    fn validate_rejects_missing_dir_and_media_root_subtree() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        let inside = media.join("Show");
        std::fs::create_dir_all(&inside).unwrap();
        let media_s = media.to_str().unwrap();

        let missing = tmp.path().join("missing");
        let err = validate_start(&form(missing.to_str().unwrap(), "copy"), media_s).unwrap_err();
        assert!(err.contains("not a folder"), "{err}");

        let err = validate_start(&form(inside.to_str().unwrap(), "copy"), media_s).unwrap_err();
        assert!(err.contains("inside your Ryokan media root"), "{err}");
        let err = validate_start(&form(media_s, "copy"), media_s).unwrap_err();
        assert!(err.contains("inside your Ryokan media root"), "{err}");
    }

    #[test]
    fn validate_builds_session_with_mode_and_toggles() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        let s = validate_start(
            &form(src.to_str().unwrap(), "move"),
            media.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(s.mode, ImportMode::Move);
        assert!(s.follow_symlinks);
        assert!(!s.include_hidden);
        assert!(session::is_valid_id(&s.id));
        assert_eq!(s.status, SessionStatus::Scanning);

        // Empty mode defaults to hardlink; garbage is rejected.
        let s = validate_start(&form(src.to_str().unwrap(), ""), media.to_str().unwrap()).unwrap();
        assert_eq!(s.mode, ImportMode::Hardlink);
        let err = validate_start(
            &form(src.to_str().unwrap(), "symlink"),
            media.to_str().unwrap(),
        )
        .unwrap_err();
        assert!(err.contains("Unknown import mode"), "{err}");
    }

    #[test]
    fn format_display_maps_al_enums() {
        assert_eq!(format_display("TV"), "TV");
        assert_eq!(format_display("TV_SHORT"), "TV Short");
        assert_eq!(format_display("MOVIE"), "Movie");
        assert_eq!(format_display(""), "TBA");
    }
}

/// Handlers through a hand-built router with no auth layer. The
/// background-job test uses files with no series hint, so it never
/// reaches AniList.
mod router_tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use axum::routing::{get, post};
    use tower::ServiceExt;

    use super::super::*;
    use crate::models::config::{Config, save_config};
    use crate::services::anilist::AnimeEntry;
    use crate::services::manual_import::parse::TitleSource;
    use crate::services::manual_import::{
        CandidateFile, Doubt, ExistingSeries, SeriesGroup, Unticked,
    };
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

    /// By the scan, for the match every session here begins with.
    fn unticked(why: Doubt) -> Unticked {
        Unticked { entry: 100, why }
    }

    fn router(state: AppState) -> Router {
        Router::new()
            .route("/library/import", get(page).post(start))
            .route(
                "/library/import/{session_id}/group/{idx}",
                post(group_action),
            )
            .route(
                "/library/import/{session_id}/group/{idx}/candidates",
                get(picker_candidates),
            )
            .route("/library/import/{session_id}/discard", post(discard))
            .route("/library/import/{session_id}/bulk", post(bulk_action))
            .route("/library/import-folders/{id}/delete", post(forget_folder))
            .with_state(state)
    }

    async fn body_text(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn get_page(app: &Router, uri: &str) -> (StatusCode, String) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        (status, body_text(resp).await)
    }

    async fn post_form(
        app: &Router,
        uri: &str,
        form: &str,
        htmx: bool,
    ) -> axum::response::Response {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if htmx {
            req = req.header("HX-Request", "true");
        }
        app.clone()
            .oneshot(req.body(Body::from(form.to_string())).unwrap())
            .await
            .unwrap()
    }

    async fn seed_media_root(db: &sqlx::SqlitePool, media_root: &str) {
        let cfg = Config {
            media_root: media_root.to_string(),
            ..Config::default()
        };
        save_config(db, &cfg).await.unwrap();
    }

    fn entry(id: i64, english: &str) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: format!("{english} Romaji"),
            title_english: english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: Some(2020),
            source: "anilist".into(),
            average_score: None,
        }
    }

    fn file(name: &str, episode: Option<i32>) -> CandidateFile {
        CandidateFile {
            path: PathBuf::from(format!("/src/Show/{name}")),
            rel_path: format!("Show/{name}"),
            file_name: name.to_string(),
            size_bytes: 1024,
            parsed_title: Some("Show".into()),
            title_source: TitleSource::Filename,
            season: None,
            episode,
            year: None,
            group: None,
            quality_label: "WEB-1080p".into(),
            selected: true,
            unticked_for: None,
            episode_count: 1,
            special: false,
            special_by_place: false,
            source_episode: None,
        }
    }

    /// A Ready session with one matched group and two candidates.
    fn ready_session(state: &AppState) -> String {
        let mut s = ImportSession::new(
            session::mint_id(),
            PathBuf::from("/src"),
            ImportMode::Hardlink,
            false,
            false,
        );
        s.status = SessionStatus::Ready;
        s.stats.files = 2;
        s.groups.push(SeriesGroup {
            key: "show".into(),
            parsed_title: "Show".into(),
            season: None,
            tmdb_season: None,
            year: None,
            query: "Show".into(),
            files: vec![
                file("Show - 01.mkv", Some(1)),
                file("Show - 02.mkv", Some(2)),
            ],
            candidates: vec![entry(100, "Show"), entry(101, "Show Alternative")],
            pick: Some(0),
            picked_by_hand: false,
            low_confidence: false,
            search_error: None,
            skipped: false,
            existing: None,
            resolved_by_id: false,
            mapping_note: None,
            search_results: Vec::new(),
            monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
        });
        let id = s.id.clone();
        session::insert(&state.import_sessions, s);
        id
    }

    #[tokio::test]
    async fn start_form_renders_and_warns_without_media_root() {
        let db = in_memory_pool().await;
        let app = router(build_test_app_state(db, None));
        let (status, body) = get_page(&app, "/library/import").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Import an existing library"));
        assert!(body.contains("Scan folder"));
        // The sub-page shape: the page's name in the page toolbar, then
        // the content in `.subpage`, which starts at the library grid's
        // left edge.
        assert!(
            body.contains("<div class=\"page-toolbar\">\n    <h2>Library Import</h2>"),
            "{body}"
        );
        assert!(
            body.contains("class=\"subpage subpage-narrow tabbed-page\""),
            "{body}"
        );
        // The folder field has its Browse button, which posts what is
        // typed to the picker and opens its dialog.
        assert!(body.contains("id=\"import-browse-btn\""), "{body}");
        assert!(
            body.contains("hx-post=\"/library/import/browse\"")
                && body.contains("hx-include=\"#import-path\"")
                && body.contains("data-modal-open=\"import-browse-modal\""),
            "{body}"
        );
        assert!(body.contains("id=\"import-browse-content\""), "{body}");
        // A sub-page of Library in the app sidebar, with its entry active
        // and Library marked as the section it belongs to.
        assert!(
            body.contains(
                "href=\"/library/import\" class=\"side-link side-sub active\" aria-current=\"page\""
            ),
            "{body}"
        );
        assert!(
            body.contains("href=\"/\" class=\"side-link active-parent\""),
            "{body}"
        );
        // Not a System section.
        assert!(!body.contains("/system?tab=logs"), "{body}");
        assert!(
            body.contains("No media root set"),
            "warns when media root is unset"
        );
        assert!(
            body.contains("disabled"),
            "scan button disabled without a media root"
        );
    }

    #[tokio::test]
    async fn the_folder_picker_lists_folders_and_escapes_their_names() {
        // The picker's rows post their own folder back, as JSON in an
        // attribute. A folder name is whatever the disk holds, so a
        // quote, an apostrophe, an ampersand and a tag all have to
        // come through as text and as a path that still works.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let odd = r#"It's "quoted" & <b>"#;
        std::fs::create_dir(root.join(odd)).unwrap();
        std::fs::create_dir(root.join("Plain")).unwrap();
        std::fs::write(root.join("a-file.mkv"), b"x").unwrap();

        let Html(html) = browse(Form(BrowseForm {
            path: root.to_str().unwrap().to_string(),
        }))
        .await;

        // The folder shown (import.js copies it into the dialog's path
        // field), and the button that takes it.
        assert!(
            html.contains(&format!("data-browse-path=\"{}\"", root.display())),
            "{html}"
        );
        assert!(
            html.contains(&format!("data-use-folder=\"{}\"", root.display())),
            "{html}"
        );
        // A way up, since a temp folder is never the root.
        assert!(html.contains("Up one level"), "{html}");
        // Folders only.
        assert!(html.contains("<span>Plain</span>"), "{html}");
        assert!(!html.contains("a-file.mkv"), "{html}");
        // The odd name is text, never markup.
        assert!(!html.contains("<b>"), "{html}");
        assert!(
            html.contains("<span>It&#39;s &#34;quoted&#34; &#38; &#60;b&#62;</span>"),
            "{html}"
        );
        // Its row's `hx-vals`, read back the way a browser reads the
        // attribute, is JSON naming the folder.
        let needle = "hx-vals='";
        let vals: Vec<serde_json::Value> = html
            .match_indices(needle)
            .map(|(at, _)| {
                let rest = &html[at + needle.len()..];
                let raw = &rest[..rest.find('\'').expect("single-quoted attribute")];
                let text = raw
                    .replace("&#34;", "\"")
                    .replace("&#39;", "'")
                    .replace("&#60;", "<")
                    .replace("&#62;", ">")
                    .replace("&#38;", "&");
                serde_json::from_str(&text).expect("hx-vals is JSON")
            })
            .collect();
        let paths: Vec<&str> = vals.iter().filter_map(|v| v["path"].as_str()).collect();
        assert!(
            paths.contains(&root.join(odd).to_str().unwrap()),
            "{paths:?}"
        );
        assert!(paths.contains(&root.join("Plain").to_str().unwrap()));
        assert!(paths.contains(&root.parent().unwrap().to_str().unwrap()));
    }

    #[tokio::test]
    async fn the_folder_picker_answers_for_a_folder_that_is_not_there() {
        // Always a listing, never an error: htmx would not swap an
        // error in, and the dialog would sit on "Loading folders".
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not/here");
        let Html(html) = browse(Form(BrowseForm {
            path: missing.to_str().unwrap().to_string(),
        }))
        .await;
        assert!(
            html.contains(&format!("data-browse-path=\"{}\"", dir.path().display())),
            "{html}"
        );
        assert!(html.contains("is not a folder Ryokan can see"), "{html}");
        assert!(
            !html.contains("This folder has no folders inside it."),
            "the note stands in for the empty line: {html}"
        );

        // Nothing typed, or something that is not a path: the top.
        for typed in ["", "anime"] {
            let Html(html) = browse(Form(BrowseForm {
                path: typed.to_string(),
            }))
            .await;
            assert!(html.contains("data-browse-path=\"/\""), "{typed:?}: {html}");
            assert!(!html.contains("Up one level"), "{typed:?}");
        }
    }

    #[tokio::test]
    async fn start_page_lists_live_sessions() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        let state_ref = state.clone();
        let app = router(state);
        let (_, body) = get_page(&app, "/library/import").await;
        assert!(body.contains("Scans still open"), "{body}");
        assert!(
            body.contains(&format!("/library/import?session={id}")),
            "{body}"
        );
        // A ready scan is listed without a status label; only a
        // running / failed one says so.
        assert!(!body.contains("Ready to review"), "{body}");
        session::update(&state_ref.import_sessions, &id, |s| {
            s.status = SessionStatus::Importing
        });
        let (_, body) = get_page(&app, "/library/import").await;
        assert!(body.contains("import-recent-meta\">Importing"), "{body}");
    }

    #[tokio::test]
    async fn unknown_or_malformed_session_shows_expired() {
        let db = in_memory_pool().await;
        let app = router(build_test_app_state(db, None));
        let (status, body) = get_page(&app, "/library/import?session=nope").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("That preview has expired"));
        let fresh = session::mint_id();
        let (_, body) = get_page(&app, &format!("/library/import?session={fresh}")).await;
        assert!(body.contains("That preview has expired"));
    }

    #[tokio::test]
    async fn start_with_bad_path_rerenders_form_with_error_and_echo() {
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        seed_media_root(&db, media.to_str().unwrap()).await;
        let app = router(build_test_app_state(db, None));

        let resp = post_form(
            &app,
            "/library/import",
            "path=%2Fdefinitely%2Fmissing%2Fdir&mode=copy&include_hidden=1",
            false,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains("is not a folder Ryokan can read"), "{body}");
        assert!(
            body.contains("value=\"/definitely/missing/dir\""),
            "echoes the typed path"
        );
        // The import mode is chosen on the review, so the start form has
        // no select for it. A posted `mode` is still read.
        assert!(!body.contains("id=\"import-mode\""), "{body}");
        assert!(
            body.contains("name=\"include_hidden\" value=\"1\" checked"),
            "echoes the hidden toggle"
        );
    }

    #[tokio::test]
    async fn start_runs_pipeline_and_page_reaches_ready() {
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&media).unwrap();
        // No series hint anywhere, so the preview needs no AniList
        // call: one unmatched file plus a non-video sidecar.
        std::fs::create_dir_all(src.join("Season 01")).unwrap();
        std::fs::write(src.join("Season 01/01.mkv"), b"xx").unwrap();
        std::fs::write(src.join("Season 01/01.nfo"), b"x").unwrap();
        seed_media_root(&db, media.to_str().unwrap()).await;
        let state = build_test_app_state(db, None);
        let app = router(state.clone());

        // HTMX caller gets 200 + HX-Redirect; plain caller gets 303.
        let form = format!(
            "path={}&mode=hardlink",
            urlencoding::encode(src.to_str().unwrap())
        );
        let resp = post_form(&app, "/library/import", &form, true).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let location = resp
            .headers()
            .get("HX-Redirect")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(
            location.starts_with("/library/import?session="),
            "{location}"
        );
        let session_id = location
            .trim_start_matches("/library/import?session=")
            .to_string();
        assert!(session::is_valid_id(&session_id));

        let resp = post_form(&app, "/library/import", &form, false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);

        // The job runs in the background; poll the page until Ready.
        let mut body = String::new();
        for _ in 0..100 {
            let (status, b) = get_page(&app, &location).await;
            assert_eq!(status, StatusCode::OK);
            body = b;
            if !body.contains("import-scanning") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !body.contains("import-scanning"),
            "preview never left the scanning state"
        );
        assert!(body.contains("Files with no series hint"), "{body}");
        assert!(body.contains("Season 01/01.mkv"));
        assert!(body.contains(">E01<"));
        assert!(body.contains("Discard preview"));
        let s = session::get(&state.import_sessions, &session_id).unwrap();
        assert_eq!(s.status, SessionStatus::Ready);
        assert_eq!(s.stats.files, 1);
        assert_eq!(s.stats.skipped_non_video, 1);
        assert_eq!(s.unmatched_files.len(), 1);
        assert!(s.groups.is_empty());

        // The folder is remembered, once although it was scanned
        // twice: the start page offers it again as a button that posts
        // the same scan, and says what a scan of it runs into.
        let folders = crate::models::import_folders::list(&state.db)
            .await
            .unwrap();
        assert_eq!(folders.len(), 1, "{folders:?}");
        assert_eq!(folders[0].path, src.to_str().unwrap());
        let (_, start) = get_page(&app, "/library/import").await;
        assert!(start.contains("Scanned before"), "{start}");
        assert!(
            start.contains(&format!("name=\"path\" value=\"{}\"", src.display())),
            "{start}"
        );
        assert!(
            start.contains("On the same disk as the media root, so hardlinks work."),
            "source and media root share the temp folder's disk: {start}"
        );
        assert!(start.contains("Another folder"), "{start}");
        // Not the same list as the scans whose results are still held.
        assert!(start.contains("Scans still open"), "{start}");

        // Forgetting it takes it off the list and touches nothing else.
        let resp = post_form(
            &app,
            &format!("/library/import-folders/{}/delete", folders[0].id),
            "",
            false,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let (_, start) = get_page(&app, "/library/import").await;
        assert!(!start.contains("Scanned before"), "{start}");
        assert!(start.contains("Folder to scan"), "{start}");
        assert!(src.join("Season 01/01.mkv").exists());
    }

    #[tokio::test]
    async fn a_folder_that_is_gone_is_listed_but_cannot_be_scanned() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        crate::models::import_folders::remember(&db, "/definitely/missing/dir", false, true)
            .await
            .unwrap();
        let app = router(build_test_app_state(db, None));
        let (_, body) = get_page(&app, "/library/import").await;
        assert!(body.contains("import-folder-missing"), "{body}");
        assert!(
            body.contains("Ryokan cannot see this folder any more."),
            "{body}"
        );
        assert!(
            body.contains("title=\"Scan this folder again\" disabled"),
            "{body}"
        );
        // The options it was scanned with ride along for the next scan.
        assert!(
            body.contains("name=\"include_hidden\" value=\"1\"")
                && !body.contains("type=\"hidden\" name=\"follow_symlinks\""),
            "{body}"
        );
    }

    #[tokio::test]
    async fn the_review_is_rows_with_the_files_behind_a_line() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        let app = router(state.clone());
        let (_, body) = get_page(&app, &format!("/library/import?session={id}")).await;

        // The review takes the page's whole width; the other states
        // read in the narrow column.
        assert!(body.contains("class=\"subpage tabbed-page\""), "{body}");
        // A row: its checkbox (ticked, since it has a match), and for
        // a series the import would create, its monitor choice.
        assert!(
            body.contains("id=\"import-pick-0\" checked onchange"),
            "{body}"
        );
        // The row's monitor choice is the app's dropdown, not a
        // <select>: the choice in force on the element and in its
        // trigger, and each row of the menu a button that posts it.
        assert!(
            body.contains(
                "<details class=\"dropdown import-pick\" id=\"import-monitor-0\" data-value=\"future\">"
            ),
            "{body}"
        );
        assert!(
            body.contains("<span class=\"dropdown-label\">Future Episodes</span>"),
            "{body}"
        );
        assert!(
            body.contains(
                "<button type=\"submit\" name=\"monitor\" value=\"future\" class=\"dropdown-item active\""
            ),
            "{body}"
        );
        assert!(!body.contains("<select"), "{body}");
        // The files are behind the line that counts them, closed.
        assert!(
            body.contains("<details class=\"import-files-panel\" data-import-files=\"0\">"),
            "{body}"
        );
        assert!(
            body.contains("<span class=\"import-files-count\">2 files"),
            "{body}"
        );
        assert!(
            body.contains("<strong>2</strong> to import."),
            "the line says what happens to them: {body}"
        );
        // The list the bar replaces, and the bar's own parts.
        assert!(body.contains("<div id=\"import-review\">"), "{body}");
        assert!(body.contains("<strong>1</strong> of 1 selected"), "{body}");
        assert!(body.contains("id=\"import-bar-monitor\""), "{body}");
        // The bar is one line of what is said nowhere else: the Import
        // button carries the number and size of the files, and the
        // series counts, Discard and the folder stay in the strip at
        // the top, once.
        assert!(
            body.contains(">Import 2 files (2.0 KiB)</button>"),
            "{body}"
        );
        assert!(!body.contains("import-bar-note"), "{body}");
        assert!(!body.contains("Apply to selected"), "{body}");
        assert_eq!(body.matches("/discard\"").count(), 1, "{body}");
        assert!(
            body.contains("<strong>1</strong> series, <strong>2</strong> files (0 B)\n"),
            "the strip no longer repeats how files arrive: {body}"
        );
        assert!(
            body.contains("id=\"import-bar-mode\" data-value=\"hardlink\""),
            "{body}"
        );
        // No account is linked in a test: the sync choice is listed
        // and cannot be picked, and its tooltip says why.
        let sync = body
            .split("name=\"monitor\" value=\"sync\"")
            .nth(1)
            .and_then(|rest| rest.split("</button>").next())
            .unwrap_or_default();
        assert!(sync.contains(" disabled>Sync from AL/MAL"), "{sync}");
        assert!(!sync.contains("title=\"\""), "{sync}");
    }

    #[tokio::test]
    async fn the_bar_selects_sets_monitoring_and_changes_how_files_arrive() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        let app = router(state.clone());
        let bulk = format!("/library/import/{id}/bulk");
        let row = format!("/library/import/{id}/group/0");
        let now = || session::get(&state.import_sessions, &id).unwrap();

        // Select none, then all. The answer is the list again, with
        // the summary and the bar out of band.
        let body = body_text(post_form(&app, &bulk, "action=select_none", true).await).await;
        assert!(now().groups[0].skipped);
        assert!(body.contains("import-group-skipped"), "{body}");
        assert!(body.contains("<div id=\"import-groups\">"), "{body}");
        assert!(
            body.contains("id=\"import-summary\" hx-swap-oob=\"true\"")
                && body.contains("id=\"import-confirm\" hx-swap-oob=\"true\""),
            "{body}"
        );
        assert!(body.contains("<strong>0</strong> of 1 selected"), "{body}");
        assert!(body.contains("Nothing to import"), "{body}");
        let body = body_text(post_form(&app, &bulk, "action=select_all", true).await).await;
        assert!(!now().groups[0].skipped);
        assert!(body.contains("<strong>1</strong> of 1 selected"), "{body}");

        // A monitor choice for every selected series, remembered as
        // the bar's own value.
        let body =
            body_text(post_form(&app, &bulk, "action=set_monitor&monitor=missing", true).await)
                .await;
        assert_eq!(now().groups[0].monitor, "missing");
        assert_eq!(now().monitor_default, "missing");
        assert!(
            body.contains("id=\"import-monitor-0\" data-value=\"missing\"")
                && body.contains("id=\"import-bar-monitor\" data-value=\"missing\""),
            "the row's choice and the bar's: {body}"
        );
        // A value no picker offers is refused, in the bar, and
        // nothing changes.
        let body =
            body_text(post_form(&app, &bulk, "action=set_monitor&monitor=everything", true).await)
                .await;
        assert!(body.contains("Unknown monitor mode."), "{body}");
        assert_eq!(now().groups[0].monitor, "missing");
        // One row's own choice. A series that is not ticked is left
        // out of the bar's.
        post_form(&app, &row, "action=set_monitor&monitor=none", true).await;
        assert_eq!(now().groups[0].monitor, "none");
        post_form(&app, &row, "action=skip", true).await;
        post_form(&app, &bulk, "action=set_monitor&monitor=all", true).await;
        assert_eq!(now().groups[0].monitor, "none");
        assert_eq!(now().monitor_default, "all");
        let body =
            body_text(post_form(&app, &row, "action=set_monitor&monitor=nope", true).await).await;
        assert!(body.contains("Unknown monitor mode."), "{body}");
        post_form(&app, &row, "action=unskip", true).await;

        // How files reach the media root, changed on the review.
        let body = body_text(post_form(&app, &bulk, "action=set_mode&mode=move", true).await).await;
        assert_eq!(now().mode, ImportMode::Move);
        assert!(
            body.contains("id=\"import-bar-mode\" data-value=\"move\""),
            "{body}"
        );
        assert!(body.contains("will be moved into the media root"), "{body}");
        let body =
            body_text(post_form(&app, &bulk, "action=set_mode&mode=teleport", true).await).await;
        assert!(body.contains("Unknown import mode."), "{body}");
        assert_eq!(now().mode, ImportMode::Move);

        // Without htmx every one of these is a redirect to the page.
        let resp = post_form(&app, &bulk, "action=select_none", false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(now().groups[0].skipped);
    }

    #[tokio::test]
    async fn the_select_all_box_is_part_ticked_when_only_some_series_are() {
        // Ticked for all, empty for none, and in between the mark the
        // stylesheet draws as a dash.
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        session::update(&state.import_sessions, &id, |s| {
            let mut second = s.groups[0].clone();
            second.key = "other".into();
            second.parsed_title = "Other".into();
            second.candidates = vec![entry(200, "Other")];
            s.groups.push(second);
        });
        let app = router(state.clone());
        let row = format!("/library/import/{id}/group/1");
        let bulk = format!("/library/import/{id}/bulk");
        let all = "<input type=\"checkbox\" id=\"import-select-all\" checked onchange";
        let some = "<input type=\"checkbox\" id=\"import-select-all\" data-partial onchange";
        let none = "<input type=\"checkbox\" id=\"import-select-all\" onchange";

        let (_, body) = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains(all), "{body}");

        // One of the two unticked: the mark, and no tick. A click on
        // it ticks them all.
        let body = body_text(post_form(&app, &row, "action=skip", true).await).await;
        assert!(body.contains("<strong>1</strong> of 2 selected"), "{body}");
        assert!(body.contains(some), "{body}");
        assert!(
            body.contains("name=\"action\" value=\"select_all\""),
            "{body}"
        );
        let (_, body) = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains(some), "the page draws it too: {body}");

        let body = body_text(post_form(&app, &bulk, "action=select_none", true).await).await;
        assert!(body.contains(none), "{body}");
        let body = body_text(post_form(&app, &bulk, "action=select_all", true).await).await;
        assert!(body.contains(all), "{body}");

        // Ticked with none of its files ticked, a series brings nothing. A
        // click then unticks the rows: ticking them again would do nothing.
        let body = body_text(post_form(&app, &row, "action=select_none", true).await).await;
        assert!(body.contains("<strong>1</strong> of 2 selected"), "{body}");
        assert!(body.contains(some), "{body}");
        // The row has a select_none of its own, for its files.
        let bar = body.split("id=\"import-confirm\"").nth(1).unwrap();
        assert!(
            bar.contains("name=\"action\" value=\"select_none\""),
            "{bar}"
        );
        let body = body_text(post_form(&app, &row, "action=toggle_file&file=0", true).await).await;
        assert!(body.contains("<strong>2</strong> of 2 selected"), "{body}");
        assert!(body.contains(all), "{body}");
    }

    #[tokio::test]
    async fn the_cross_filesystem_warning_follows_the_mode() {
        // Hardlinks cannot cross filesystems, so that mode warns; the
        // warning points at the bar, and goes once another mode is
        // chosen there.
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        session::update(&state.import_sessions, &id, |s| s.cross_fs = Some(true));
        let app = router(state.clone());
        let (_, body) = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains("are on different filesystems"), "{body}");
        assert!(body.contains("in the bar below"), "{body}");
        let bulk = format!("/library/import/{id}/bulk");
        let body = body_text(post_form(&app, &bulk, "action=set_mode&mode=copy", true).await).await;
        assert!(!body.contains("are on different filesystems"), "{body}");
        let body =
            body_text(post_form(&app, &bulk, "action=set_mode&mode=hardlink", true).await).await;
        assert!(body.contains("are on different filesystems"), "{body}");
    }

    #[tokio::test]
    async fn ready_page_renders_group_card_and_summary() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        let app = router(state);
        let (status, body) = get_page(&app, &format!("/library/import?session={id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("import-group-new"), "new-series card");
        assert!(body.contains("Show Alternative"), "alternative offered");
        assert!(
            body.contains("Show/Season 01/Show - 01.mkv"),
            "projected destination"
        );
        assert!(
            body.contains("<strong>1</strong> new"),
            "summary counts one new series"
        );
        assert!(body.contains("Import 2 files"), "{body}");
    }

    #[tokio::test]
    async fn a_choice_on_one_card_redraws_the_others_of_its_series() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        // The same show under another name, with a copy of episode 1, and a
        // show of its own.
        session::update(&state.import_sessions, &id, |s| {
            let mut other_name = s.groups[0].clone();
            other_name.parsed_title = "Shou".into();
            other_name.files = vec![file("Shou - 01.mkv", Some(1))];
            let mut other_show = other_name.clone();
            other_show.candidates = vec![entry(200, "Another")];
            s.groups.extend([other_name, other_show]);
        });
        let app = router(state.clone());
        let uri = format!("/library/import/{id}/group/0");
        let duplicate = "import-status-duplicate";
        let beside = "id=\"import-group-1\" hx-swap-oob=\"true\"";

        let (_, page) = get_page(&app, &format!("/library/import?session={id}")).await;
        assert_eq!(page.matches(duplicate).count(), 1, "{page}");
        assert!(page.contains("to import, 1 duplicate."), "{page}");
        assert!(!page.contains(beside), "{page}");

        // The first card's episode 1 is unticked: the second's imports.
        let answer = body_text(post_form(&app, &uri, "action=toggle_file&file=0", true).await);
        let answer = answer.await;
        assert!(answer.contains(beside), "{answer}");
        assert!(!answer.contains(duplicate), "{answer}");
        assert!(!answer.contains("id=\"import-group-2\""), "{answer}");

        // The first card changes to another series: the second follows once
        // more, for the series it was.
        body_text(post_form(&app, &uri, "action=toggle_file&file=0", true).await).await;
        let answer = body_text(post_form(&app, &uri, "action=pick&candidate=1", true).await).await;
        assert!(answer.contains(beside), "{answer}");
        assert!(!answer.contains(duplicate), "{answer}");
    }

    #[tokio::test]
    async fn group_actions_swap_card_via_htmx_and_redirect_otherwise() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        let app = router(state.clone());
        let uri = format!("/library/import/{id}/group/0");

        // Skip: card re-renders as skipped, files gone from the table,
        // and the summary strip + confirm bar come along out-of-band
        // with the new totals (nothing left to import).
        let resp = post_form(&app, &uri, "action=skip", true).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(body.contains("import-group-skipped"), "{body}");
        assert!(body.contains("Include"), "offers to include again");
        assert!(
            !body.contains("import-files"),
            "skipped card hides the file table"
        );
        assert!(
            body.contains("id=\"import-summary\" hx-swap-oob=\"true\""),
            "{body}"
        );
        assert!(
            body.contains("id=\"import-confirm\" hx-swap-oob=\"true\""),
            "{body}"
        );
        assert!(body.contains("<strong>1</strong> skipped"), "{body}");
        assert!(body.contains("Nothing to import"), "{body}");

        // Unskip via plain POST: 303 back to the card anchor.
        let resp = post_form(&app, &uri, "action=unskip", false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let loc = resp
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(loc, format!("/library/import?session={id}#import-group-0"));
        assert!(!session::get(&state.import_sessions, &id).unwrap().groups[0].skipped);

        // Toggle a file off: row shows Excluded and counts drop.
        let body = body_text(post_form(&app, &uri, "action=toggle_file&file=1", true).await).await;
        assert!(body.contains("import-file-deselected"), "{body}");
        assert!(
            body.contains("<strong>1</strong> to import, 1 excluded"),
            "{body}"
        );
        let body = body_text(post_form(&app, &uri, "action=select_all", true).await).await;
        assert!(!body.contains("import-file-deselected"));
        let body = body_text(post_form(&app, &uri, "action=select_none", true).await).await;
        assert!(
            body.contains("<strong>0</strong> to import, 2 excluded"),
            "{body}"
        );

        // Pick the alternative, then none.
        let body = body_text(post_form(&app, &uri, "action=pick&candidate=1", true).await).await;
        assert!(body.contains("anilist.co/anime/101"), "{body}");
        assert_eq!(
            session::get(&state.import_sessions, &id).unwrap().groups[0].pick,
            Some(1)
        );
        let body = body_text(post_form(&app, &uri, "action=pick&candidate=9", true).await).await;
        assert!(body.contains("Unknown candidate"), "inline error: {body}");
        let body = body_text(post_form(&app, &uri, "action=unpick", true).await).await;
        assert!(body.contains("No match found"), "{body}");
        assert!(body.contains("import-group-nomatch"));

        // Empty re-search is refused inline without touching AL.
        let body = body_text(post_form(&app, &uri, "action=research&query=+", true).await).await;
        assert!(body.contains("Type a title to search for"), "{body}");
    }

    #[tokio::test]
    async fn a_pick_by_hand_leaves_nothing_to_check() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let app = router(state.clone());
        for pick in ["action=pick_id&id=101", "action=pick&candidate=1"] {
            let id = ready_session(&state);
            // As the scan leaves files that several library series match.
            session::update(&state.import_sessions, &id, |s| {
                s.groups[0].pick = None;
                s.groups[0].search_error = Some("Pick the right one below.".into());
            });
            let (_, page) = get_page(&app, &format!("/library/import?session={id}")).await;
            assert!(page.contains("<strong>1</strong> unmatched"), "{page}");
            assert!(page.contains("<strong>1</strong> to check"), "{page}");

            let uri = format!("/library/import/{id}/group/0");
            let body = body_text(post_form(&app, &uri, pick, true).await).await;
            assert!(body.contains("<strong>1</strong> new"), "{body}");
            assert!(body.contains("<strong>0</strong> unmatched"), "{body}");
            assert!(!body.contains("to check"), "{pick}: {body}");
        }
    }

    #[tokio::test]
    async fn a_series_with_no_file_to_import_does_not_count_as_new() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        // As the scan leaves numbers past the end of the season it matched.
        session::update(&state.import_sessions, &id, |s| {
            let g = &mut s.groups[0];
            g.low_confidence = true;
            for f in &mut g.files {
                f.selected = false;
                f.unticked_for = Some(unticked(Doubt::PastTheEnd));
            }
        });
        let app = router(state.clone());
        let (_, page) = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(page.contains("<strong>0</strong> new"), "{page}");
        assert!(page.contains("<strong>1</strong> skipped"), "{page}");
        assert!(page.contains("<strong>1</strong> to check"), "{page}");

        // One file ticked, and the import creates the series after all.
        let uri = format!("/library/import/{id}/group/0");
        let body = body_text(post_form(&app, &uri, "action=toggle_file&file=0", true).await).await;
        assert!(body.contains("<strong>1</strong> new"), "{body}");
        assert!(!body.contains("</strong> skipped"), "{body}");
    }

    /// A file the scan left out says why. One the user leaves out doesn't.
    #[tokio::test]
    async fn an_excluded_file_says_why_unless_the_user_excluded_it() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        for why in [
            Doubt::PastTheEnd,
            Doubt::SurerFile,
            Doubt::WhichSeason,
            Doubt::Match,
        ] {
            let id = ready_session(&state);
            session::update(&state.import_sessions, &id, |s| {
                let f = &mut s.groups[0].files[1];
                f.selected = false;
                f.unticked_for = Some(unticked(why));
            });
            let app = router(state.clone());
            let (_, body) = get_page(&app, &format!("/library/import?session={id}")).await;
            assert!(body.contains(why.reason()), "{body}");
            assert_eq!(body.matches("import-reason").count(), 1, "{body}");

            let uri = format!("/library/import/{id}/group/0");
            for _ in ["ticked", "unticked"] {
                let form = "action=toggle_file&file=1";
                let body = body_text(post_form(&app, &uri, form, true).await).await;
                assert!(!body.contains("import-reason"), "{body}");
            }
        }
    }

    #[tokio::test]
    async fn another_match_ticks_no_file_the_user_unticked() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        for by_hand in [
            &["action=toggle_file&file=1", "action=toggle_file&file=1"][..],
            &["action=select_none"],
            &[],
        ] {
            let id = ready_session(&state);
            // As the scan leaves a file of an unsure match.
            session::update(&state.import_sessions, &id, |s| {
                let f = &mut s.groups[0].files[1];
                f.selected = false;
                f.unticked_for = Some(unticked(Doubt::PastTheEnd));
            });
            let app = router(state.clone());
            let uri = format!("/library/import/{id}/group/0");
            for action in by_hand {
                post_form(&app, &uri, action, true).await;
            }
            post_form(&app, &uri, "action=pick&candidate=1", true).await;
            let s = session::get(&state.import_sessions, &id).unwrap();
            assert_eq!(s.groups[0].pick, Some(1));
            assert_eq!(s.groups[0].files[1].selected, by_hand.is_empty());
        }
    }

    #[tokio::test]
    async fn picker_lists_ranked_candidates_and_pick_id_switches() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        let app = router(state.clone());

        // The card embeds the picker with the current pick marked.
        let (_, body) = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains("import-picker"), "{body}");
        assert!(body.contains("Change match"));
        // On a matched row the picker is the panel behind the
        // magnifier by the title, closed until it is pressed.
        assert!(
            body.contains("<details class=\"import-picker import-picker-pop\">"),
            "{body}"
        );
        // A candidate is one line, and the line is the button that
        // takes it. The one in force is marked and cannot be pressed.
        assert!(
            body.contains(
                "<button type=\"button\" class=\"import-pick-row import-picker-current\" disabled aria-current=\"true\">"
            ),
            "{body}"
        );
        assert!(
            body.contains("<span class=\"import-pick-state\">Current</span>"),
            "{body}"
        );
        assert!(
            body.contains("name=\"id\" value=\"101\""),
            "the alternative is offered"
        );
        assert!(
            body.contains("<button type=\"submit\" class=\"import-pick-row\""),
            "{body}"
        );

        // The candidates endpoint serves the same list on its own.
        let (status, body) =
            get_page(&app, &format!("/library/import/{id}/group/0/candidates")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Show Alternative"), "{body}");
        assert!(
            body.contains("<span class=\"import-pick-state\">Use</span>"),
            "{body}"
        );
        assert!(!body.contains("tabbed-page"), "a fragment, not a page");

        // pick_id switches the card; an unknown id is refused inline.
        let uri = format!("/library/import/{id}/group/0");
        let body = body_text(post_form(&app, &uri, "action=pick_id&id=101", true).await).await;
        assert!(body.contains("anilist.co/anime/101"), "{body}");
        assert_eq!(
            session::get(&state.import_sessions, &id).unwrap().groups[0].pick,
            Some(1)
        );
        let body = body_text(post_form(&app, &uri, "action=pick_id&id=999", true).await).await;
        assert!(body.contains("Unknown candidate"), "{body}");

        // A no-match card opens the picker by itself.
        let body = body_text(post_form(&app, &uri, "action=unpick", true).await).await;
        assert!(
            body.contains("<details class=\"import-picker\" open>"),
            "{body}"
        );
        assert!(body.contains("Find a match"));
    }

    #[tokio::test]
    async fn merge_card_marks_existing_series_and_present_episode() {
        let db = in_memory_pool().await;
        seed_media_root(&db, "/media").await;
        let series_id = seed_series(&db, 100, "Show On Disk").await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        // Attach the library row the way the resolver would.
        let mut tags = HashMap::new();
        tags.insert(
            1,
            manual_import::ExistingTag {
                quality_label: "BD-1080p".into(),
                release_title: String::new(),
                state: "completed".into(),
                manual_override: false,
                classification: crate::services::source::classify_release_sync(
                    "[G] Show - 01 [BD 1080p].mkv",
                    None,
                ),
            },
        );
        session::update(&state.import_sessions, &id, |s| {
            s.groups[0].existing = Some(ExistingSeries {
                episodes: None,
                id: series_id,
                anilist_id: 100,
                title: "Show On Disk".into(),
                title_romaji: String::new(),
                title_english: String::new(),
                title_native: String::new(),
                season_year: None,
                folder_name: "Show On Disk".into(),
                tags,
                replaces: HashMap::new(),
            });
        });
        let app = router(state);
        let (_, body) = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains("import-group-merge"), "{body}");
        assert!(body.contains("In your library as"));
        assert!(
            body.contains(&format!("/series/{series_id}")),
            "links by the library id"
        );
        assert!(
            body.contains("import-status-present"),
            "episode 1 already have"
        );
        assert!(body.contains("have BD-1080p"));
        assert!(body.contains("Show On Disk/Season 01/Show - 02.mkv"));
        assert!(body.contains("<strong>1</strong> already in library"));
    }

    /// A Replace names the file it takes, and says when there is no way back.
    #[tokio::test]
    async fn a_replace_names_the_file_that_goes() {
        let old = "Show - 01 [WEB 480p].mkv";
        let path = format!("/media/Show On Disk/Season 01/{old}");
        let title = format!("title=\"{path}\"");
        for (bin, says) in [
            ("", "<strong>Deleted for good:</strong> "),
            ("/bin-for-tests", "To the recycle bin: "),
        ] {
            let db = in_memory_pool().await;
            let cfg = Config {
                media_root: "/media".into(),
                recycle_bin_path: bin.into(),
                ..Config::default()
            };
            save_config(&db, &cfg).await.unwrap();
            let series_id = seed_series(&db, 100, "Show On Disk").await;
            let state = build_test_app_state(db, None);
            let id = ready_session(&state);
            let tag = manual_import::ExistingTag {
                quality_label: "WEB-480p".into(),
                release_title: String::new(),
                state: "completed".into(),
                manual_override: false,
                classification: crate::services::source::classify_release_sync(old, None),
            };
            session::update(&state.import_sessions, &id, |s| {
                let better = &mut s.groups[0].files[0];
                better.file_name = "Show - 01 [BD 1080p].mkv".into();
                let retires =
                    manual_import::replace::Replacement::Retires(vec![PathBuf::from(&path)]);
                let replaces = HashMap::from([(better.path.clone(), retires)]);
                s.groups[0].existing = Some(ExistingSeries {
                    episodes: None,
                    id: series_id,
                    anilist_id: 100,
                    title: "Show On Disk".into(),
                    title_romaji: String::new(),
                    title_english: String::new(),
                    title_native: String::new(),
                    season_year: None,
                    folder_name: "Show On Disk".into(),
                    tags: HashMap::from([(1, tag.clone())]),
                    replaces,
                });
            });
            let app = router(state.clone());
            let uri = format!("/library/import?session={id}");
            let (_, body) = get_page(&app, &uri).await;
            assert!(body.contains(&format!("{says}{old}</span>")), "{body}");
            assert!(body.contains(&title), "{body}");

            // Left out of the import, it takes nothing.
            session::update(&state.import_sessions, &id, |s| {
                s.groups[0].files[0].set_selected(false);
            });
            let (_, body) = get_page(&app, &uri).await;
            assert!(!body.contains(old), "{body}");
        }
    }

    #[tokio::test]
    async fn expired_session_actions_redirect_and_discard_removes() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let id = ready_session(&state);
        let app = router(state.clone());

        let ghost = session::mint_id();
        let resp = post_form(
            &app,
            &format!("/library/import/{ghost}/group/0"),
            "action=skip",
            true,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().contains_key("HX-Redirect"));

        let resp = post_form(&app, &format!("/library/import/{id}/discard"), "", false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "/library/import"
        );
        assert!(session::get(&state.import_sessions, &id).is_none());
    }
}

/// Confirm / cancel / report coverage. The confirm test runs the real
/// job: AniList is pointed at a closed local port so the metadata
/// hydration path executes and fails fast without the network.
mod import_router_tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use axum::routing::{get, post};
    use tower::ServiceExt;

    use super::super::*;
    use crate::models::config::{Config, save_config};
    use crate::services::anilist::{self, AnimeEntry};
    use crate::services::manual_import::{CandidateFile, SeriesGroup, parse::TitleSource};
    use crate::test_support::{build_test_app_state, in_memory_pool};

    fn router(state: AppState) -> Router {
        Router::new()
            .route("/library/import", get(page).post(start))
            .route("/library/import/{session_id}/confirm", post(confirm))
            .route("/library/import/{session_id}/cancel", post(cancel))
            .route("/library/import/{session_id}/discard", post(discard))
            .with_state(state)
    }

    async fn body_text(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    async fn get_page(app: &Router, uri: &str) -> String {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        body_text(resp).await
    }

    async fn post_empty(app: &Router, uri: &str, htmx: bool) -> axum::response::Response {
        let mut req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if htmx {
            req = req.header("HX-Request", "true");
        }
        app.clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    fn entry(id: i64, english: &str) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: format!("{english} Romaji"),
            title_english: english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: Some(2020),
            source: "anilist".into(),
            average_score: None,
        }
    }

    /// Real files under a tempdir so the job has something to link.
    fn session_with_files(state: &AppState, root: &std::path::Path, selected: bool) -> String {
        let mut files = Vec::new();
        for (i, name) in ["Show - 01.mkv", "Show - 02.mkv"].iter().enumerate() {
            let path = root.join("Show").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"xx").unwrap();
            files.push(CandidateFile {
                path,
                rel_path: format!("Show/{name}"),
                file_name: name.to_string(),
                size_bytes: 2,
                parsed_title: Some("Show".into()),
                title_source: TitleSource::Filename,
                season: None,
                episode: Some(i as i32 + 1),
                year: None,
                group: None,
                quality_label: "Unknown".into(),
                selected,
                unticked_for: None,
                episode_count: 1,
                special: false,
                special_by_place: false,
                source_episode: None,
            });
        }
        let mut s = ImportSession::new(
            session::mint_id(),
            root.to_path_buf(),
            ImportMode::Hardlink,
            false,
            false,
        );
        s.status = SessionStatus::Ready;
        s.stats.files = 2;
        s.groups.push(SeriesGroup {
            key: "show".into(),
            parsed_title: "Show".into(),
            season: None,
            tmdb_season: None,
            year: None,
            query: "Show".into(),
            files,
            candidates: vec![entry(100, "Show")],
            pick: Some(0),
            picked_by_hand: false,
            low_confidence: false,
            search_error: None,
            skipped: false,
            existing: None,
            resolved_by_id: false,
            mapping_note: None,
            search_results: Vec::new(),
            monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
        });
        let id = s.id.clone();
        session::insert(&state.import_sessions, s);
        id
    }

    async fn seed_media_root(db: &sqlx::SqlitePool, media_root: &str) {
        let cfg = Config {
            media_root: media_root.to_string(),
            ..Config::default()
        };
        save_config(db, &cfg).await.unwrap();
    }

    #[tokio::test]
    async fn confirm_runs_the_job_and_page_shows_the_report() {
        // A closed port for every metadata provider: hydration fails fast
        // and the import carries on as through an outage, offline.
        anilist::reset_state_for_tests();
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let db = in_memory_pool().await;
        seed_media_root(&db, media.to_str().unwrap()).await;
        let state = build_test_app_state(db, None);
        let id = session_with_files(&state, &tmp.path().join("src"), true);
        let app = router(state.clone());

        // Ready page carries the confirm bar.
        let body = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains("Import 2 files"), "{body}");
        assert!(body.contains("data-ryokan-confirm-title"));

        let resp = post_empty(&app, &format!("/library/import/{id}/confirm"), true).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("HX-Redirect").unwrap().to_str().unwrap(),
            format!("/library/import?session={id}")
        );

        let mut body = String::new();
        for _ in 0..1500 {
            body = get_page(&app, &format!("/library/import?session={id}")).await;
            if !body.contains("import-importing") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(body.contains("Import complete"), "{body}");
        assert!(body.contains("import-status-import\">Created"), "{body}");
        assert!(body.contains("<strong>2</strong> imported"), "{body}");
        assert!(media.join("Show/Season 01/Show - 01.mkv").exists());
        let row = series::get_by_anilist_id(&state.db, 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.folder_name, "Show");

        // A second confirm on the finished session is refused (not
        // Ready) and just routes back to the page.
        let resp = post_empty(&app, &format!("/library/import/{id}/confirm"), false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        anilist::reset_state_for_tests();
    }

    #[tokio::test]
    async fn confirm_refuses_when_nothing_would_be_written() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let db = in_memory_pool().await;
        seed_media_root(&db, media.to_str().unwrap()).await;
        let state = build_test_app_state(db, None);
        let id = session_with_files(&state, &tmp.path().join("src"), false);
        let app = router(state.clone());

        let body = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains("Nothing to import"), "{body}");
        let resp = post_empty(&app, &format!("/library/import/{id}/confirm"), true).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get("HX-Redirect").is_none());
        let body = body_text(resp).await;
        assert!(
            body.contains("Nothing to import: every file is excluded"),
            "{body}"
        );
        assert_eq!(
            session::get(&state.import_sessions, &id).unwrap().status,
            SessionStatus::Ready
        );
    }

    #[tokio::test]
    async fn confirm_refuses_without_media_root() {
        let tmp = tempfile::tempdir().unwrap();
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let id = session_with_files(&state, &tmp.path().join("src"), true);
        let app = router(state.clone());
        let resp = post_empty(&app, &format!("/library/import/{id}/confirm"), true).await;
        let body = body_text(resp).await;
        assert!(
            body.contains("Set a media root under Settings before importing"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn malformed_session_ids_redirect_to_the_start_page() {
        let tmp = tempfile::tempdir().unwrap();
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let _id = session_with_files(&state, &tmp.path().join("src"), true);
        let app = router(state);
        // A percent-encoded newline decodes to a control character;
        // interpolated into a redirect it would panic the handler.
        for uri in [
            "/library/import/%0A/confirm",
            "/library/import/%0A/cancel",
            "/library/import/%0A/discard",
        ] {
            let resp = post_empty(&app, uri, false).await;
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{uri}");
            assert_eq!(
                resp.headers()
                    .get(header::LOCATION)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "/library/import",
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn refused_confirm_renders_into_the_bar_under_htmx() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let db = in_memory_pool().await;
        seed_media_root(&db, media.to_str().unwrap()).await;
        let state = build_test_app_state(db, None);
        let id = session_with_files(&state, &tmp.path().join("src"), true);
        let app = router(state.clone());
        // Hold the import lock so the confirm is refused with
        // "already running"; the HTMX reply is the confirm bar itself
        // (the form targets it), carrying the reason.
        let guard = manual_import::import::IMPORT_LOCK.lock().await;
        let resp = post_empty(&app, &format!("/library/import/{id}/confirm"), true).await;
        drop(guard);
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get("HX-Redirect").is_none());
        let body = body_text(resp).await;
        assert!(body.contains("id=\"import-confirm\""), "{body}");
        assert!(body.contains("already running"), "{body}");
        assert!(!body.contains("tabbed-page"), "a fragment, not the page");
    }

    #[tokio::test]
    async fn cancel_flags_only_a_running_import() {
        let tmp = tempfile::tempdir().unwrap();
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let id = session_with_files(&state, &tmp.path().join("src"), true);
        let app = router(state.clone());

        let resp = post_empty(&app, &format!("/library/import/{id}/cancel"), false).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(
            !session::get(&state.import_sessions, &id)
                .unwrap()
                .cancel
                .load(std::sync::atomic::Ordering::Relaxed),
            "Ready session: no-op"
        );

        session::update(&state.import_sessions, &id, |s| {
            s.status = SessionStatus::Importing
        });
        let body = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains("import-importing"), "{body}");
        assert!(
            body.contains(&format!("data-import-progress=\"{id}-import\"")),
            "{body}"
        );
        let resp = post_empty(&app, &format!("/library/import/{id}/cancel"), true).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            session::get(&state.import_sessions, &id)
                .unwrap()
                .cancel
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[tokio::test]
    async fn the_failed_page_names_what_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_test_app_state(in_memory_pool().await, None);
        let src = tmp.path().join("src");
        let id = session_with_files(&state, &src, true);
        let app = router(state.clone());
        for (status, job) in [
            (SessionStatus::ScanFailed("Why.".into()), "scan of"),
            (SessionStatus::ImportFailed("Why.".into()), "import from"),
        ] {
            session::update(&state.import_sessions, &id, |s| s.status = status);
            let body = get_page(&app, &format!("/library/import?session={id}")).await;
            let said = format!(
                "The {job} <code>{}</code> failed.</strong> Why.",
                src.display()
            );
            assert!(body.contains(&said), "{said}: {body}");
        }
    }

    #[tokio::test]
    async fn done_page_renders_the_report() {
        let tmp = tempfile::tempdir().unwrap();
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let id = session_with_files(&state, &tmp.path().join("src"), true);
        let report = ImportReport {
            series_created: 1,
            files_written: 1,
            files_failed: 1,
            bytes_written: 2048,
            groups: vec![manual_import::GroupReport {
                parsed_title: "Show".into(),
                series_title: "Show".into(),
                anilist_id: 100,
                series_id: Some(7),
                folder_name: "Show".into(),
                created: true,
                written: 1,
                errors: vec!["Show/Show - 02.mkv: permission denied".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        session::update(&state.import_sessions, &id, |s| {
            s.status = SessionStatus::Done(Box::new(report));
        });
        let app = router(state);
        let body = get_page(&app, &format!("/library/import?session={id}")).await;
        assert!(body.contains("Import finished with errors"), "{body}");
        assert!(body.contains("2.0 KiB"), "{body}");
        assert!(body.contains("/series/7"), "links by the library id");
        assert!(body.contains("permission denied"));
        assert!(body.contains("Import another folder"));
    }
}
