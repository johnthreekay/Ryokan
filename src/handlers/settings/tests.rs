use super::*;

/// A form as the browser posts it. An unticked box is not in `body`.
pub(in crate::handlers) async fn posted<T: serde::de::DeserializeOwned>(body: &str) -> Form<T> {
    use axum::extract::FromRequest;
    let request = axum::http::Request::post("/")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    Form::from_request(request, &())
        .await
        .unwrap_or_else(|refused| panic!("{body:?} is refused: {refused}"))
}

pub(in crate::handlers) async fn page_text(page: Response) -> String {
    let body = axum::body::to_bytes(page.into_body(), usize::MAX).await;
    String::from_utf8(body.unwrap().to_vec()).unwrap()
}

/// Each section's form writes the values posted, and only its own
/// settings. An htmx save is answered with the form, any other with the
/// whole page.
#[tokio::test]
async fn a_section_saves_its_own_settings_and_no_others() {
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use axum::routing::post;
    use sqlx::{Column, Row, ValueRef};
    use std::collections::BTreeMap;
    use tower::ServiceExt;

    /// The config row by column, whatever the types.
    async fn stored(db: &sqlx::SqlitePool) -> BTreeMap<String, String> {
        let row = sqlx::query("SELECT * FROM config")
            .fetch_one(db)
            .await
            .unwrap();
        let text = |i: usize| match row.try_get_raw(i).unwrap().is_null() {
            true => String::new(),
            false => row.try_get_unchecked::<String, _>(i).unwrap(),
        };
        row.columns()
            .iter()
            .map(|column| (column.name().to_string(), text(column.ordinal())))
            .collect()
    }

    // The section, its form's address, what is posted, and what changes.
    // An empty body is every box unticked, the rest as absent fields.
    let library = "media_root=/new/media&post_processing_enabled=on&post_processing_mode=move\
         &import_extra_files=on&extra_file_extensions=.SRT,sup&import_stall_hours=36\
         &series_folder_format={series.year} {series.title}&season_folder_format=S{season.number}\
         &episode_file_format=E{episode.number}{ext}&recycle_bin_path=/new/bin/&recycle_bin_age_days=45";
    let grabbing = "rss_master_enabled=on&rss_interval_minutes=45&auto_grab_on_add=on\
         &search_on_monitoring_change=on&auto_redownload_failed=on\
         &default_custom_query_tokens= bd 1080p &manual_search_auto_add=on\
         &grab_preview_mode=never&misgrab_auto_remove=on&search_default_sort=date";
    let quality = "preferred_source=web&preferred_resolution=2160&cutoff_source=bluray\
         &cutoff_resolution=1080&finished_series_quality=bd_only&prefer_subs=1\
         &proper_policy=do_not_prefer&custom_format_cutoff_score=10\
         &custom_format_upgrade_increment=5&custom_format_minimum_score=-20\
         &upgrade_search_enabled=on&seadex_enabled=on";
    // Section, address, body, and the columns the save changes.
    type Case<'a> = (&'a str, &'a str, &'a str, &'a [(&'a str, &'a str)]);
    let cases: [Case; 6] = [
        (
            "general",
            "/settings/general",
            "title_language=romaji",
            &[("title_language", "romaji")],
        ),
        (
            "library",
            "/settings/library",
            library,
            &[
                ("media_root", "/new/media"),
                ("post_processing_enabled", "1"),
                ("post_processing_mode", "move"),
                ("import_extra_files", "1"),
                ("extra_file_extensions", "srt,sup"),
                ("import_stall_hours", "36"),
                ("series_folder_format", "{series.year} {series.title}"),
                ("season_folder_format", "S{season.number}"),
                ("episode_file_format", "E{episode.number}{ext}"),
                ("recycle_bin_path", "/new/bin"),
                ("recycle_bin_age_days", "45"),
                // Another folder: `save_config` forgets the one on record.
                ("library_root_path", "(set since)"),
            ],
        ),
        (
            "grabbing",
            "/settings/grabbing",
            grabbing,
            &[
                ("rss_master_enabled", "1"),
                ("rss_interval_minutes", "45"),
                ("auto_grab_on_add", "1"),
                ("search_on_monitoring_change", "1"),
                ("auto_redownload_failed", "1"),
                ("default_custom_query_tokens", "bd 1080p"),
                ("manual_search_auto_add", "1"),
                ("grab_preview_mode", "never"),
                ("misgrab_auto_remove", "1"),
                ("search_default_sort", "date"),
            ],
        ),
        (
            "grabbing",
            "/settings/grabbing",
            "rss_interval_minutes=45",
            &[
                ("rss_master_enabled", "0"),
                ("auto_grab_on_add", "0"),
                ("search_on_monitoring_change", "0"),
                ("auto_redownload_failed", "0"),
                ("default_custom_query_tokens", ""),
                ("manual_search_auto_add", "0"),
                ("grab_preview_mode", "batches_only"),
                ("misgrab_auto_remove", "0"),
            ],
        ),
        (
            "quality",
            "/settings/quality",
            quality,
            &[
                ("preferred_source", "web"),
                ("preferred_resolution", "2160"),
                ("cutoff_source", "bluray"),
                ("cutoff_resolution", "1080"),
                ("finished_series_quality", "bd_only"),
                ("prefer_subs", "1"),
                ("proper_policy", "do_not_prefer"),
                ("custom_format_cutoff_score", "10"),
                ("custom_format_upgrade_increment", "5"),
                ("custom_format_minimum_score", "-20"),
                ("upgrade_search_enabled", "1"),
                ("seadex_enabled", "1"),
            ],
        ),
        (
            "groups",
            "/settings/groups/preferences",
            "preferred_groups= NewFirst, NewSecond &blocked_groups=NewBlocked&strict_preferred_groups=on",
            &[
                ("preferred_groups", "NewFirst, NewSecond"),
                ("blocked_groups", "NewBlocked"),
                ("strict_preferred_groups", "1"),
            ],
        ),
    ];

    let db = in_memory_pool().await;
    // Differs from every value posted and, where it can, from the defaults.
    let seeded = config::Config {
        title_language: "native".to_string(),
        rss_master_enabled: false,
        auto_grab_on_add: false,
        auto_redownload_failed: false,
        manual_search_auto_add: false,
        misgrab_auto_remove: false,
        preferred_source: "bluray".to_string(),
        preferred_resolution: "720".to_string(),
        cutoff_source: "dvd".to_string(),
        cutoff_resolution: "480".to_string(),
        finished_series_quality: "same".to_string(),
        prefer_subs: false,
        jellyfin_url: "http://jelly.seed:8096".to_string(),
        media_server_kind: "plex".to_string(),
        write_nfo_files: false,
        default_restrict_to_uploader: "seed-uploader".to_string(),
        skip_native_script_queries: true,
        ..config::Config::default()
    };
    config::save_config(&db, &seeded).await.unwrap();
    let app = axum::Router::new()
        .route("/settings/general", post(settings_general_submit))
        .route("/settings/library", post(library::submit))
        .route("/settings/grabbing", post(grabbing::submit))
        .route("/settings/quality", post(settings_quality_submit))
        .route("/settings/groups/preferences", post(release_groups::submit))
        .with_state(build_test_app_state(db.clone(), None));
    let save = |address: &str, body: &str, htmx: bool| {
        let mut request = axum::http::Request::post(address)
            .header("content-type", "application/x-www-form-urlencoded");
        if htmx {
            request = request.header("hx-request", "true");
        }
        let request = request.body(axum::body::Body::from(body.to_string()));
        app.clone().oneshot(request.unwrap())
    };

    for (section, address, body, own) in cases {
        let before = stored(&db).await;
        let page = save(address, body, false).await.unwrap();
        assert_eq!(page.status(), StatusCode::OK, "{section}");
        let page = page_text(page).await;
        assert!(page.contains("<html"), "{section}: the whole page");
        assert!(page.contains("Settings saved."), "{section}");

        let after = stored(&db).await;
        let changed: BTreeMap<&str, &str> = after
            .iter()
            .filter(|(column, value)| before[*column] != **value)
            .map(|(column, value)| (column.as_str(), value.as_str()))
            .collect();
        assert_eq!(changed, own.iter().copied().collect(), "{section}");

        let part = page_text(save(address, body, true).await.unwrap()).await;
        assert!(!part.contains("<html"), "{section}: only the form");
        assert!(
            part.contains(&format!("settings-{section}-form")),
            "{section}"
        );
        assert_eq!(stored(&db).await, after, "{section}: saved twice");
    }
}

#[test]
fn extract_trash_description_returns_string_when_present() {
    let json = serde_json::json!({
        "name": "Example",
        "trash_description": "This CF matches high-quality BluRay releases.",
        "specifications": []
    })
    .to_string();
    assert_eq!(
        extract_trash_description(&json),
        Some("This CF matches high-quality BluRay releases.".to_string())
    );
}

#[test]
fn extract_trash_description_returns_none_for_missing_or_invalid() {
    let no_field = serde_json::json!({"name": "X", "specifications": []}).to_string();
    assert_eq!(extract_trash_description(&no_field), None);

    let empty = serde_json::json!({"trash_description": ""}).to_string();
    assert_eq!(extract_trash_description(&empty), None);

    let whitespace = serde_json::json!({"trash_description": "   "}).to_string();
    assert_eq!(extract_trash_description(&whitespace), None);

    let wrong_type = serde_json::json!({"trash_description": 42}).to_string();
    assert_eq!(extract_trash_description(&wrong_type), None);

    assert_eq!(extract_trash_description("not json at all"), None);
}

// ── watch-list sync interval resolver ─────────────────────

#[test]
fn a_sync_interval_in_range_is_kept_and_any_other_resets() {
    let saved = |posted| resolve_external_sync_interval_minutes(posted, 60);
    // 15 and 10080 are inclusive bounds.
    for v in [15, 120, 10080] {
        assert_eq!(saved(Some(v)), v);
    }
    for v in [14, 10081, 0, -1] {
        assert_eq!(saved(Some(v)), EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN);
    }
    // An absent field keeps the stored value.
    assert_eq!(saved(None), 60);
}

// ── validate_source ───────────────────────────────────────────────
//
// The CF and scoring matchers compare the stored column case-sensitively,
// so a mixed-case value would break them.

#[test]
fn validate_source_canonicalizes_known_values_to_lowercase() {
    assert_eq!(validate_source("BluRay", "web"), "bluray");
    assert_eq!(validate_source("BD", "web"), "bluray");
    assert_eq!(validate_source("BDRIP", "web"), "bluray");
    assert_eq!(validate_source("Web-DL", "bluray"), "web");
    assert_eq!(validate_source("WEBRIP", "bluray"), "web");
    assert_eq!(validate_source("HDTV", "web"), "hdtv");
    assert_eq!(validate_source("DVD", "web"), "dvd");
}

#[test]
fn validate_source_falls_back_to_default_on_unknown() {
    assert_eq!(validate_source("garbage", "web"), "web");
    assert_eq!(validate_source("", "bluray"), "bluray");
    // The default is returned as given, not canonicalized.
    assert_eq!(validate_source("unknown-source", "WEB"), "WEB");
}

#[test]
fn validate_source_trims_whitespace() {
    assert_eq!(validate_source("  bluray  ", "web"), "bluray");
}

// ── validate_cutoff_source ────────────────────────────────────────

#[test]
fn validate_cutoff_source_passes_through_bluray_subtiers() {
    // The BluRay sub-tiers are stored as-is for `parse_cutoff_source`.
    assert_eq!(
        validate_cutoff_source("bluray_remux", "bluray"),
        "bluray_remux"
    );
    assert_eq!(
        validate_cutoff_source("bluray_bdmv", "bluray"),
        "bluray_bdmv"
    );
}

#[test]
fn validate_cutoff_source_falls_through_to_validate_source_for_other_values() {
    assert_eq!(validate_cutoff_source("BluRay", "web"), "bluray");
    assert_eq!(validate_cutoff_source("garbage", "bluray"), "bluray");
}

#[test]
fn validate_cutoff_source_is_case_sensitive_on_subtier_markers() {
    // The sub-tier passthrough is exact-match and `Source::from_str` doesn't
    // know "bluray_remux", so an uppercase marker falls to the default.
    // Pinned so case-folding either path is a deliberate change.
    assert_eq!(validate_cutoff_source("BLURAY_REMUX", "web"), "web");
}

// ── validate_resolution ───────────────────────────────────────────

#[test]
fn validate_resolution_strips_p_suffix_for_db_storage() {
    // Stored as bare digits; the dropdown's trailing `p` is stripped.
    assert_eq!(validate_resolution("1080p", "1080"), "1080");
    assert_eq!(validate_resolution("720p", "1080"), "720");
    assert_eq!(validate_resolution("2160p", "1080"), "2160");
    assert_eq!(validate_resolution("480p", "1080"), "480");
}

#[test]
fn validate_resolution_accepts_bare_digit() {
    assert_eq!(validate_resolution("1080", "720"), "1080");
    assert_eq!(validate_resolution("720", "1080"), "720");
}

#[test]
fn validate_resolution_accepts_4k_aliases() {
    // 4k / UHD aliases canonicalize to "2160" via Resolution::from_str.
    assert_eq!(validate_resolution("4k", "1080"), "2160");
    assert_eq!(validate_resolution("UHD", "1080"), "2160");
}

#[test]
fn validate_resolution_falls_back_to_default_on_garbage() {
    assert_eq!(validate_resolution("garbage", "1080"), "1080");
    assert_eq!(validate_resolution("", "720"), "720");
    // Sonarr's 360p / 540p have no Ryokan tier and fall to the default.
    assert_eq!(validate_resolution("360p", "1080"), "1080");
    assert_eq!(validate_resolution("540p", "1080"), "1080");
}

// ── an address naming a section that does not exist ──────────────

/// An unknown section redirects to the address of the section shown: a
/// 303 for a plain request, `HX-Redirect` for a boosted one. A real
/// section, and no `tab` at all, answer with the page.
#[tokio::test]
async fn an_unknown_section_goes_on_to_the_one_shown() {
    use crate::test_support::{build_test_app_state, in_memory_pool};
    let state = build_test_app_state(in_memory_pool().await, None);
    let ask = |uri: &'static str, is_htmx: bool| {
        let state = state.clone();
        async move {
            let uri: axum::http::Uri = uri.parse().unwrap();
            let query = Query::<SettingsQuery>::try_from_uri(&uri).unwrap();
            settings_page(
                State(state),
                HxRequest(is_htmx),
                axum::http::HeaderMap::new(),
                query,
            )
            .await
        }
    };

    let plain = ask("/settings?tab=api", false).await;
    assert_eq!(plain.status(), StatusCode::SEE_OTHER);
    assert_eq!(plain.headers()["location"], "/settings?tab=general");

    let boosted = ask("/settings?tab=custom", true).await;
    assert_eq!(boosted.status(), StatusCode::OK);
    assert_eq!(boosted.headers()["hx-redirect"], "/settings?tab=general");

    for shown in ["/settings?tab=api_keys", "/settings"] {
        let page = ask(shown, false).await;
        assert_eq!(page.status(), StatusCode::OK, "{shown}");
        assert!(page.headers().get("location").is_none(), "{shown}");
    }
}

// ── normalize_settings_tab ───────────────────────────────────────

#[test]
fn normalize_settings_tab_known_tabs_pass_through() {
    for (tab, _) in SECTIONS {
        assert_eq!(normalize_settings_tab(Some(tab.to_string())), *tab);
    }
}

#[test]
fn normalize_settings_tab_unknown_or_missing_defaults_to_general() {
    assert_eq!(normalize_settings_tab(None), "general");
    assert_eq!(normalize_settings_tab(Some("garbage".into())), "general");
    assert_eq!(normalize_settings_tab(Some("".into())), "general");
}

// ── min_score_display ────────────────────────────────────────────

#[test]
fn min_score_display_renders_blank_for_no_floor_sentinel() {
    // The "no minimum" sentinel renders as a blank input, not
    // "-2147483648".
    assert_eq!(min_score_display(i32::MIN), "");
}

#[test]
fn min_score_display_renders_normal_values_as_string() {
    assert_eq!(min_score_display(0), "0");
    assert_eq!(min_score_display(50), "50");
    assert_eq!(min_score_display(-5), "-5");
    assert_eq!(min_score_display(i32::MIN + 1), (i32::MIN + 1).to_string());
}

// ── humanize_relative_time ───────────────────────────────────────

#[test]
fn humanize_relative_time_none_renders_never() {
    assert_eq!(humanize_relative_time(None), "Never");
}

fn now_ts() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[test]
fn humanize_relative_time_under_one_minute_says_just_now() {
    assert_eq!(humanize_relative_time(Some(now_ts())), "Just now");
    assert_eq!(humanize_relative_time(Some(now_ts() - 30)), "Just now");
}

#[test]
fn humanize_relative_time_under_one_hour_uses_minutes() {
    assert_eq!(humanize_relative_time(Some(now_ts() - 60)), "1 minute ago");
    assert_eq!(
        humanize_relative_time(Some(now_ts() - 120)),
        "2 minutes ago"
    );
    assert_eq!(
        humanize_relative_time(Some(now_ts() - 30 * 60)),
        "30 minutes ago"
    );
}

#[test]
fn humanize_relative_time_under_one_day_uses_hours() {
    assert_eq!(humanize_relative_time(Some(now_ts() - 3600)), "1 hour ago");
    assert_eq!(humanize_relative_time(Some(now_ts() - 7200)), "2 hours ago");
    // 23h59m is still in hours.
    assert_eq!(
        humanize_relative_time(Some(now_ts() - (23 * 3600 + 59 * 60))),
        "23 hours ago"
    );
}

#[test]
fn humanize_relative_time_one_day_or_more_uses_days() {
    assert_eq!(humanize_relative_time(Some(now_ts() - 86400)), "1 day ago");
    assert_eq!(
        humanize_relative_time(Some(now_ts() - 86400 * 7)),
        "7 days ago"
    );
}

#[test]
fn humanize_relative_time_future_timestamp_renders_just_now() {
    // A timestamp in the future (clock skew) reads "Just now", not a
    // negative age.
    assert_eq!(humanize_relative_time(Some(now_ts() + 10000)), "Just now");
}

// ── extract_spec_labels ──────────────────────────────────────────

#[test]
fn extract_spec_labels_parses_spec_array_into_views() {
    let json = r#"{
        "name": "BD",
        "specifications": [
            {"name": "BluRay", "implementation": "ReleaseTitleSpecification", "negate": false, "required": true},
            {"name": "WEB", "implementation": "ReleaseTitleSpecification", "negate": true, "required": false}
        ]
    }"#;
    let labels = extract_spec_labels(json);
    assert_eq!(labels.len(), 2);
    assert_eq!(labels[0].name, "BluRay");
    assert_eq!(labels[0].implementation, "ReleaseTitleSpecification");
    assert!(!labels[0].negate);
    assert!(labels[0].required);
    assert_eq!(labels[1].name, "WEB");
    assert!(labels[1].negate);
    assert!(!labels[1].required);
}

#[test]
fn extract_spec_labels_returns_empty_on_invalid_json() {
    assert!(extract_spec_labels("{not json").is_empty());
    assert!(extract_spec_labels("").is_empty());
}

#[test]
fn extract_spec_labels_returns_empty_when_specifications_missing() {
    // No "specifications" array, or not an array: no labels, no panic.
    assert!(extract_spec_labels(r#"{"name": "BD"}"#).is_empty());
    assert!(extract_spec_labels(r#"{"specifications": "oops"}"#).is_empty());
}

#[test]
fn extract_spec_labels_uses_defaults_for_missing_fields() {
    // Missing spec fields fall back to empty strings and false.
    let json = r#"{"specifications": [{}]}"#;
    let labels = extract_spec_labels(json);
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].name, "");
    assert_eq!(labels[0].implementation, "");
    assert!(!labels[0].negate);
    assert!(!labels[0].required);
}

/// The Indexers tab's catalog grid always renders from the static seed
/// list.
mod indexer_picker {
    use super::super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};

    #[tokio::test]
    async fn catalog_grid_is_always_populated() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let template = build_settings_template(
            &state,
            Some("indexers".to_string()),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
        assert!(
            !template.indexer_catalog.is_empty(),
            "picker grid is always populated from the static catalog"
        );
    }
}

/// The per-tab save handlers without htmx (`HxRequest(false)`: a no-JS
/// browser or `curl`), which the browser suite can't reach. Each test
/// checks the write and that the answer is the full page (the toolbar is
/// only in `settings.html`), not the partial.
mod non_htmx_path {
    use super::super::*;
    use super::{page_text, posted};
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use axum::extract::State;
    use axum::response::IntoResponse;
    use axum_htmx::HxRequest;
    use sqlx::SqlitePool;

    async fn seed_initial_config(db: &SqlitePool) {
        // Every save reads the existing row; without one it errors out.
        config::save_config(db, &config::Config::default())
            .await
            .expect("seed config");
    }

    /// A config row whose owned fields differ from the form defaults. The
    /// tests submit values different from both, so a save that drops a
    /// field's write leaves the seed value and fails the assertion.
    async fn seed_distinct_config(db: &SqlitePool) {
        let cfg = config::Config {
            // Integrations seeds.
            jellyfin_url: "http://jelly.seed:8096".to_string(),
            jellyfin_api_key: "jelly-seed-key".to_string(),
            media_server_kind: "plex".to_string(),
            write_nfo_files: false,
            sonarr_enabled: false,
            sonarr_api_key: "sonarr-seed-key".to_string(),
            radarr_enabled: true,
            radarr_api_key: "radarr-seed-key".to_string(),
            grab_preview_mode: "never".to_string(),
            external_sync_interval_minutes: 60,
            // Quality seeds.
            preferred_groups: "SeedPreferred".to_string(),
            blocked_groups: "SeedBlocked".to_string(),
            strict_preferred_groups: false,
            preferred_source: "bluray".to_string(),
            preferred_resolution: "720".to_string(),
            cutoff_source: "dvd".to_string(),
            cutoff_resolution: "480".to_string(),
            finished_series_quality: "same".to_string(),
            prefer_subs: false,
            upgrade_search_enabled: false,
            seadex_enabled: true,
            default_custom_query_tokens: "seed-tokens".to_string(),
            default_restrict_to_uploader: "seed-uploader".to_string(),
            // Nyaa card seed (the card's own save is its one writer).
            skip_native_script_queries: true,
            // General seeds.
            media_root: "/seed/media".to_string(),
            title_language: "native".to_string(),
            rss_enabled: true,
            rss_interval_minutes: 20,
            disable_nyaa_rss: false,
            nyaa_enabled: true,
            post_processing_enabled: true,
            post_processing_mode: "copy".to_string(),
            search_on_monitoring_change: true,
            recycle_bin_path: "/seed/recycle".to_string(),
            recycle_bin_age_days: 7,
            import_stall_hours: 24,
            ..config::Config::default()
        };
        config::save_config(db, &cfg)
            .await
            .expect("seed distinct config");
    }

    #[tokio::test]
    async fn integrations_submit_non_htmx_round_trips_every_field() {
        // Same shape as the General and Quality tests. The Jellyfin URL
        // is empty so no connection test runs.
        let db = in_memory_pool().await;
        seed_distinct_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_integrations_submit(
            State(state),
            HxRequest(false),
            axum::Form(IntegrationsForm {
                jellyfin_url: String::new(), // empty — skips connection-test
                jellyfin_api_key: String::new(),
                media_server_kind: None,
                write_nfo_files: None,
                write_nfo_files_shown: None,
                sonarr_enabled: Some(String::new()), // seed=false → submit→true
                sonarr_api_key: Some("sonarr-submit-key-0123".to_string()),
                sonarr_season_numbers: None,
                radarr_enabled: None, // seed=true → submit→false
                radarr_api_key: Some("radarr-submit-key-0123".to_string()),
                external_sync_interval_minutes: Some(120), // seed=60
                ext_prefs: None,
                ext_import_watching: None,
                ext_import_planning: None,
                ext_import_paused: None,
                ext_import_dropped: None,
                ext_import_completed: None,
                ext_skip_already_watched: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = page_text(resp).await;
        assert!(
            body.contains(r#"class="page-toolbar settings-toolbar""#),
            "non-HTMX response must be the full SettingsTemplate, not the partial"
        );
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert!(saved.jellyfin_url.is_empty());
        assert!(saved.jellyfin_api_key.is_empty());
        // A form with no Type field (an older page) keeps the stored type.
        assert_eq!(saved.media_server_kind, "plex");
        // Nor does a form from before the files switch change it: no box
        // and an unticked box both post nothing.
        assert!(!saved.write_nfo_files);
        assert!(saved.sonarr_enabled);
        assert_eq!(saved.sonarr_api_key, "sonarr-submit-key-0123");
        assert!(!saved.radarr_enabled);
        assert_eq!(saved.radarr_api_key, "radarr-submit-key-0123");
        // The picker lives on General now; an Integrations save preserves it.
        assert_eq!(saved.grab_preview_mode, "never");
        assert_eq!(saved.external_sync_interval_minutes, 120);
        // Cross-tab fields stay at seed values.
        assert_eq!(saved.media_root, "/seed/media");
        assert_eq!(saved.preferred_resolution, "720");
        assert!(
            saved.skip_native_script_queries,
            "Nyaa-card fields are preserved"
        );
    }

    // ─── media_root accessibility-warning paths ──────────────────
    // Three tests pinning the `if !cfg.media_root.is_empty() &&
    // !std::path::Path::new(&cfg.media_root).is_dir()` branch in
    // settings_general_submit. The cargo-mutants run flagged 4
    // missed mutants on this expression (replace && with ||,
    // delete each !) because no test ever exercised the warning
    // surface. These three tests cover the three legitimate
    // states (empty, non-existent path, real dir) so any flip of
    // the boolean logic produces a wrong output for at least one
    // input.

    // ─── Validation coerce-on-bad-value paths ─────────────────────
    // An invalid value must fall to the default: tests with valid values
    // alone can't tell a deleted default arm from a working match.

    #[tokio::test]
    async fn general_save_coerces_invalid_title_language_to_english() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let form = posted("title_language=klingon").await;
        settings_general_submit(State(state), HxRequest(true), form).await;
        let saved = config::get_config(&db).await.unwrap().unwrap();
        assert_eq!(saved.title_language, "english");
    }

    #[tokio::test]
    async fn quality_save_coerces_invalid_finished_series_quality_to_prefer_bd() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let form = QualityForm {
            finished_series_quality: "garbage".to_string(),
            ..quality_form()
        };
        settings_quality_submit(State(state), HxRequest(true), axum::Form(form)).await;
        let saved = config::get_config(&db).await.unwrap().unwrap();
        assert_eq!(saved.finished_series_quality, "prefer_bd");
    }

    /// A Connections form with every field blank.
    fn integrations_form() -> IntegrationsForm {
        IntegrationsForm {
            jellyfin_url: String::new(),
            jellyfin_api_key: String::new(),
            media_server_kind: None,
            write_nfo_files: None,
            write_nfo_files_shown: None,
            sonarr_enabled: None,
            sonarr_api_key: None,
            sonarr_season_numbers: None,
            radarr_enabled: None,
            radarr_api_key: None,
            external_sync_interval_minutes: None,
            ext_prefs: None,
            ext_import_watching: None,
            ext_import_planning: None,
            ext_import_paused: None,
            ext_import_dropped: None,
            ext_import_completed: None,
            ext_skip_already_watched: None,
        }
    }

    async fn link_an_account(db: &SqlitePool) {
        use crate::models::external_accounts::{LinkRequest, PROVIDER_ANILIST, link};
        link(
            db,
            LinkRequest {
                provider: PROVIDER_ANILIST.to_string(),
                provider_user_id: "1".to_string(),
                username: "u".to_string(),
                access_token: "tok".to_string(),
                refresh_token: String::new(),
                access_token_expires_at: None,
                score_format: "POINT_10".to_string(),
            },
        )
        .await
        .expect("link");
    }

    /// The linked account's import options are saved with the Connections
    /// form.
    #[tokio::test]
    async fn integrations_save_writes_the_linked_account_s_import_options() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        link_an_account(&db).await;
        let state = build_test_app_state(db.clone(), None);

        let mut form = integrations_form();
        form.ext_prefs = Some("1".to_string());
        form.ext_import_watching = Some("on".to_string());
        form.ext_import_paused = Some("on".to_string());
        form.ext_skip_already_watched = Some("on".to_string());
        let _ = settings_integrations_submit(State(state), HxRequest(true), axum::Form(form))
            .await
            .into_response();

        let acct = crate::models::external_accounts::get_current(&db)
            .await
            .expect("get_current")
            .expect("account");
        assert!(acct.import_watching);
        assert!(!acct.import_planning, "an unticked box is off");
        assert!(acct.import_paused);
        assert!(!acct.import_dropped);
        assert!(!acct.import_completed);
        assert!(acct.skip_already_watched);
    }

    /// A form without the options' marker field (a page with no account
    /// linked) leaves them alone: without it, "no box ticked" can't be told
    /// from "no boxes".
    #[tokio::test]
    async fn integrations_save_without_the_options_leaves_them_alone() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        link_an_account(&db).await;
        let before = crate::models::external_accounts::get_current(&db)
            .await
            .expect("get_current")
            .expect("account");
        let state = build_test_app_state(db.clone(), None);

        let _ = settings_integrations_submit(
            State(state),
            HxRequest(true),
            axum::Form(integrations_form()),
        )
        .await
        .into_response();

        let after = crate::models::external_accounts::get_current(&db)
            .await
            .expect("get_current")
            .expect("account");
        assert_eq!(
            (
                after.import_watching,
                after.import_planning,
                after.import_paused,
                after.import_dropped,
                after.import_completed,
                after.skip_already_watched,
            ),
            (
                before.import_watching,
                before.import_planning,
                before.import_paused,
                before.import_dropped,
                before.import_completed,
                before.skip_already_watched,
            ),
        );
        // The test needs a default that is on.
        assert!(before.import_watching || before.import_planning);
    }

    /// With the marker and no account (unlinked in another tab) the save
    /// still goes through.
    #[tokio::test]
    async fn integrations_save_with_options_and_no_account_still_saves() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let mut form = integrations_form();
        form.ext_prefs = Some("1".to_string());
        form.external_sync_interval_minutes = Some(45);
        let resp = settings_integrations_submit(State(state), HxRequest(true), axum::Form(form))
            .await
            .into_response();
        let body = page_text(resp).await;
        assert!(body.contains("Settings saved."), "the save is not refused");
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.external_sync_interval_minutes, 45);
    }

    /// A blank or unreadable interval doesn't refuse the form: the rest of
    /// the form is saved, and the interval is reset like one out of range.
    #[tokio::test]
    async fn integrations_save_with_a_blank_interval_saves_the_rest() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        for (typed, stored) in [
            ("45", 45),
            ("", 30),
            ("90", 90),
            ("soon", 30),
            ("99999999999", 30),
        ] {
            let form = posted(&format!(
                "radarr_enabled=on&radarr_api_key=radarr-key-of-{stored}-minutes\
                 &external_sync_interval_minutes={typed}"
            ))
            .await;
            let page =
                settings_integrations_submit(State(state.clone()), HxRequest(true), form).await;
            assert!(
                page_text(page).await.contains("Settings saved."),
                "{typed:?}"
            );
            let saved = config::get_config(&db).await.unwrap().unwrap();
            assert_eq!(saved.external_sync_interval_minutes, stored, "{typed:?}");
            assert_eq!(
                saved.radarr_api_key,
                format!("radarr-key-of-{stored}-minutes")
            );
        }
    }

    /// A refused save answers with the import options as posted, not as
    /// stored (they live in another table).
    #[tokio::test]
    async fn integrations_save_refused_hands_back_the_import_options_as_ticked() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        link_an_account(&db).await;
        let before = crate::models::external_accounts::get_current(&db)
            .await
            .expect("get_current")
            .expect("account");
        assert!(
            before.import_watching && !before.import_dropped,
            "the defaults this test turns over"
        );
        let state = build_test_app_state(db.clone(), None);

        let mut form = integrations_form();
        form.sonarr_api_key = Some("short".to_string());
        form.ext_prefs = Some("1".to_string());
        // Watching unticked, Dropped ticked: the reverse of what is stored.
        form.ext_import_dropped = Some("on".to_string());
        let resp = settings_integrations_submit(State(state), HxRequest(true), axum::Form(form))
            .await
            .into_response();
        let body = page_text(resp).await;
        assert!(
            body.contains("The Sonarr API key must be at least"),
            "refused"
        );
        let box_of = |name: &str| {
            let at = body
                .find(&format!(r#"name="{name}""#))
                .unwrap_or_else(|| panic!("no {name} box in {body}"));
            let end = at + body[at..].find('>').expect("tag end");
            body[at..end].to_string()
        };
        assert!(
            box_of("ext_import_dropped").contains("checked"),
            "ticked stays ticked"
        );
        assert!(
            !box_of("ext_import_watching").contains("checked"),
            "unticked stays unticked"
        );

        let after = crate::models::external_accounts::get_current(&db)
            .await
            .expect("get_current")
            .expect("account");
        assert_eq!(
            (after.import_watching, after.import_dropped),
            (before.import_watching, before.import_dropped),
            "nothing is saved"
        );
    }

    /// "Allow again" answers with the exclusions field alone and a toast,
    /// never the whole form (which would drop unsaved edits) or an error
    /// banner (which the page's script takes for a refused save).
    #[tokio::test]
    async fn allow_again_answers_with_the_exclusions_field_and_not_the_form() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let series = crate::test_support::seed_series(&db, 21, "One Piece").await;
        let row = crate::models::series::get_by_id(&db, series)
            .await
            .unwrap()
            .unwrap();
        crate::models::sync_exclusions::add(&db, row.anilist_id, row.mal_id, &row.title)
            .await
            .expect("exclude");
        let id = crate::models::sync_exclusions::list(&db).await.unwrap()[0].id;
        let state = build_test_app_state(db.clone(), None);

        let body = page_text(
            sync_exclusion_delete(
                State(state.clone()),
                HxRequest(true),
                axum::extract::Path(id),
            )
            .await,
        )
        .await;
        assert!(body.contains("Exclusion removed."), "{body}");
        assert!(body.contains(r#"data-ryokan-toast="success""#), "{body}");
        assert!(
            !body.contains("settings-integrations-form"),
            "not the form: {body}"
        );
        assert!(!body.contains("alert-error"), "{body}");
        assert!(
            crate::models::sync_exclusions::list(&db)
                .await
                .unwrap()
                .is_empty()
        );

        // Gone already: an error toast, and still no banner or form.
        let body = page_text(
            sync_exclusion_delete(State(state), HxRequest(true), axum::extract::Path(id)).await,
        )
        .await;
        assert!(body.contains("That exclusion no longer exists."), "{body}");
        assert!(body.contains(r#"data-ryokan-toast="error""#), "{body}");
        assert!(!body.contains("alert-error"), "{body}");
        assert!(!body.contains("settings-integrations-form"), "{body}");
    }

    /// A refused save (a shim key under the minimum) answers with what was
    /// typed, not the saved settings.
    #[tokio::test]
    async fn integrations_save_refused_hands_back_what_was_typed() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let mut form = integrations_form();
        form.sonarr_api_key = Some("short".to_string());
        form.jellyfin_url = "http://typed.example:8096".to_string();
        let resp = settings_integrations_submit(State(state), HxRequest(true), axum::Form(form))
            .await
            .into_response();
        let body = page_text(resp).await;
        assert!(
            body.contains("The Sonarr API key must be at least"),
            "the refusal says why"
        );
        assert!(
            body.contains("http://typed.example:8096"),
            "the other fields come back as typed"
        );
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_ne!(
            saved.jellyfin_url, "http://typed.example:8096",
            "nothing is saved"
        );
    }

    // ─── general_response cfg-fallback path ───────────────────────

    /// A Quality form that changes nothing but what a test sets.
    fn quality_form() -> QualityForm {
        QualityForm {
            preferred_source: "web".to_string(),
            preferred_resolution: "1080".to_string(),
            cutoff_source: "bluray".to_string(),
            cutoff_resolution: "1080".to_string(),
            proper_policy: "prefer_and_upgrade".to_string(),
            custom_format_cutoff_score: String::new(),
            custom_format_upgrade_increment: String::new(),
            custom_format_minimum_score: None,
            finished_series_quality: "prefer_bd".to_string(),
            prefer_subs: "1".to_string(),
            upgrade_search_enabled: None,
            seadex_enabled: None,
        }
    }

    async fn saved_minimum_score(db: &SqlitePool) -> i32 {
        config::get_config(db)
            .await
            .expect("get_config")
            .expect("config row")
            .custom_format_minimum_score
    }

    /// The minimum Custom Format score is saved with the Quality form: a
    /// number sets it, blank clears it, an absent field leaves it alone.
    #[tokio::test]
    async fn quality_save_sets_clears_and_keeps_the_minimum_score() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let save = |typed: Option<&str>| {
            let mut form = quality_form();
            form.custom_format_minimum_score = typed.map(str::to_string);
            settings_quality_submit(State(state.clone()), HxRequest(true), axum::Form(form))
        };

        let _ = save(Some(" 150 ")).await;
        assert_eq!(saved_minimum_score(&db).await, 150);
        // A page left open across an upgrade posts no such field.
        let _ = save(None).await;
        assert_eq!(saved_minimum_score(&db).await, 150);
        let _ = save(Some("-20")).await;
        assert_eq!(saved_minimum_score(&db).await, -20);
        let _ = save(Some("")).await;
        assert_eq!(
            saved_minimum_score(&db).await,
            i32::MIN,
            "blank is no minimum"
        );
    }

    /// A field that isn't a number refuses the whole save, and the answer
    /// is the form with everything else as typed.
    #[tokio::test]
    async fn quality_save_refused_for_a_bad_number_hands_back_what_was_typed() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let save = |form| settings_quality_submit(State(state.clone()), HxRequest(true), form);
        let mut form = quality_form();
        form.custom_format_minimum_score = Some("40".to_string());
        save(axum::Form(form)).await;

        let mut form = quality_form();
        form.custom_format_minimum_score = Some("lots".to_string());
        form.preferred_resolution = "2160".to_string();
        let body = page_text(save(axum::Form(form)).await).await;
        assert!(
            body.contains("Minimum Custom Format score must be a whole number"),
            "the refusal names the field"
        );
        let (_, select) = body.split_once(r#"id="preferred_resolution""#).unwrap();
        let (options, _) = select.split_once("</select>").unwrap();
        assert!(
            options.contains(r#"value="2160" selected"#),
            "the other fields come back as typed: {options}"
        );
        let saved = config::get_config(&db).await.unwrap().unwrap();
        assert_eq!(saved.custom_format_minimum_score, 40, "nothing is saved");
        assert_eq!(saved.preferred_resolution, "1080", "nothing is saved");
    }

    /// `integrations_response` with `cfg = None` renders the stored row.
    #[tokio::test]
    async fn integrations_response_with_no_cfg_falls_back_to_db_row() {
        let db = in_memory_pool().await;
        seed_distinct_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = integrations_response(&state, None, None, None, true).await;
        let body = page_text(resp).await;
        // Seeded jellyfin_url renders as an input value attribute.
        assert!(
            body.contains("http://jelly.seed:8096"),
            "integrations_response with cfg=None must read the row from the DB"
        );
    }

    #[tokio::test]
    async fn integrations_save_stores_the_media_server_kind() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        for (posted, stored) in [("Emby", "emby"), ("plex", "plex"), ("kodi", "jellyfin")] {
            let form = IntegrationsForm {
                media_server_kind: Some(posted.to_string()),
                ..integrations_form()
            };
            let _ = settings_integrations_submit(
                State(state.clone()),
                HxRequest(true),
                axum::Form(form),
            )
            .await
            .into_response();
            let saved = config::get_config(&db).await.unwrap().unwrap();
            assert_eq!(saved.media_server_kind, stored);
        }
    }

    /// The Media Server card's files switch is saved as the box says when
    /// the posting page had the box.
    #[tokio::test]
    async fn integrations_save_writes_the_files_switch() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let stored = || async {
            config::get_config(&db)
                .await
                .unwrap()
                .unwrap()
                .write_nfo_files
        };
        assert!(stored().await, "on until somebody turns it off");

        for (ticked, expected) in [(None, false), (Some("1".to_string()), true)] {
            let form = IntegrationsForm {
                write_nfo_files: ticked,
                write_nfo_files_shown: Some("1".to_string()),
                ..integrations_form()
            };
            let _ = settings_integrations_submit(
                State(state.clone()),
                HxRequest(true),
                axum::Form(form),
            )
            .await
            .into_response();
            assert_eq!(stored().await, expected);
        }
    }

    /// Whose season numbers Seerr sends: TMDB's until somebody says
    /// otherwise, and only a choice the page offers is saved.
    #[tokio::test]
    async fn integrations_save_stores_whose_season_numbers_seerr_sends() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let stored = || config::get_sonarr_season_numbers(&db);
        assert_eq!(stored().await, SeasonNumbers::Tmdb);
        let save = |numbers: Option<&str>, key: Option<&str>| {
            let form = IntegrationsForm {
                sonarr_season_numbers: numbers.map(str::to_string),
                sonarr_api_key: key.map(str::to_string),
                ..integrations_form()
            };
            settings_integrations_submit(State(state.clone()), HxRequest(true), axum::Form(form))
        };
        const TVDB_PICKED: &str = r#"<option value="tvdb" selected>TheTVDB</option>"#;

        // A refused save (a key too short to be safe) shows what was picked
        // and stores nothing.
        let body = page_text(save(Some("tvdb"), Some("short")).await).await;
        assert!(body.contains(TVDB_PICKED), "{body}");
        assert_eq!(stored().await, SeasonNumbers::Tmdb);

        let body = page_text(save(Some("tvdb"), None).await).await;
        assert!(body.contains(TVDB_PICKED), "{body}");
        assert_eq!(stored().await, SeasonNumbers::Tvdb);
        for keeps in [None, Some("anidb")] {
            let _ = save(keeps, None).await;
            assert_eq!(stored().await, SeasonNumbers::Tvdb, "{keeps:?}");
        }
        let _ = save(Some("tmdb"), None).await;
        assert_eq!(stored().await, SeasonNumbers::Tmdb);
    }

    // ─── Jellyfin connection-test gate ────────────────────────────
    // The test runs only when both URL and key are set; these cover each
    // one alone, which a test with both set can't tell apart.

    /// A save while the media server is briefly down keeps the saved
    /// connection as the live client, as boot does, so refreshes after
    /// imports keep working.
    #[tokio::test]
    async fn a_save_while_the_media_server_is_down_keeps_the_connection() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        // Nothing listens on port 1.
        let mut form = integrations_form();
        form.jellyfin_url = "http://127.0.0.1:1".to_string();
        form.jellyfin_api_key = "media-key".to_string();
        let resp =
            settings_integrations_submit(State(state.clone()), HxRequest(false), axum::Form(form))
                .await
                .into_response();
        let body = page_text(resp).await;
        assert!(
            body.contains("Jellyfin connection failed"),
            "the warning is still given: {body}"
        );
        let live = state.jellyfin.read().await;
        assert!(
            live.as_ref().is_some_and(|c| c.is_configured()),
            "a server that did not answer is still the configured one"
        );
    }

    /// Clearing the address is what disconnects.
    #[tokio::test]
    async fn a_save_with_the_media_server_cleared_disconnects() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        *state.jellyfin.write().await = Some(crate::services::jellyfin::JellyfinClient::new(
            crate::services::jellyfin::MediaServerKind::Jellyfin,
            "http://127.0.0.1:1",
            "media-key",
        ));
        let mut form = integrations_form();
        form.jellyfin_api_key = crate::handlers::secret_field::CLEAR.to_string();
        let _ =
            settings_integrations_submit(State(state.clone()), HxRequest(false), axum::Form(form))
                .await
                .into_response();
        assert!(state.jellyfin.read().await.is_none());
    }

    #[tokio::test]
    async fn integrations_save_with_only_jellyfin_url_skips_connection_test() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_integrations_submit(
            State(state),
            HxRequest(false),
            axum::Form(IntegrationsForm {
                jellyfin_url: "http://127.0.0.1:1".to_string(), // would-fail address
                jellyfin_api_key: String::new(),                // empty — gate must skip
                media_server_kind: None,
                write_nfo_files: None,
                write_nfo_files_shown: None,
                sonarr_enabled: None,
                sonarr_api_key: None,
                sonarr_season_numbers: None,
                radarr_enabled: None,
                radarr_api_key: None,
                external_sync_interval_minutes: None,
                ext_prefs: None,
                ext_import_watching: None,
                ext_import_planning: None,
                ext_import_paused: None,
                ext_import_dropped: None,
                ext_import_completed: None,
                ext_skip_already_watched: None,
            }),
        )
        .await
        .into_response();
        let body = page_text(resp).await;
        assert!(
            !body.contains("Jellyfin connection failed"),
            "empty jellyfin_api_key must skip the connection test — \
             a `&&` → `||` mutation would attempt to connect against \
             the URL and surface 'connection failed:' here"
        );
        assert!(
            !body.contains("Jellyfin") || !body.contains("connected"),
            "skipped gate must not emit a 'connected' notice either"
        );
    }

    #[tokio::test]
    async fn integrations_save_with_only_jellyfin_api_key_skips_connection_test() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_integrations_submit(
            State(state),
            HxRequest(false),
            axum::Form(IntegrationsForm {
                jellyfin_url: String::new(),              // empty — gate must skip
                jellyfin_api_key: "some-key".to_string(), // present
                media_server_kind: None,
                write_nfo_files: None,
                write_nfo_files_shown: None,
                sonarr_enabled: None,
                sonarr_api_key: None,
                sonarr_season_numbers: None,
                radarr_enabled: None,
                radarr_api_key: None,
                external_sync_interval_minutes: None,
                ext_prefs: None,
                ext_import_watching: None,
                ext_import_planning: None,
                ext_import_paused: None,
                ext_import_dropped: None,
                ext_import_completed: None,
                ext_skip_already_watched: None,
            }),
        )
        .await
        .into_response();
        let body = page_text(resp).await;
        assert!(
            !body.contains("Jellyfin connection failed"),
            "empty jellyfin_url must skip the connection test"
        );
    }

    /// Two concurrent saves (General sets `title_language`, Quality sets
    /// `preferred_resolution`) both land: `CONFIG_WRITE_LOCK` keeps the
    /// second from merging onto a stale row.
    #[tokio::test]
    async fn concurrent_general_and_quality_saves_dont_lose_updates() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let quality = QualityForm {
            preferred_resolution: "2160".to_string(),
            ..quality_form()
        };
        let general = posted("title_language=romaji").await;
        tokio::join!(
            settings_general_submit(State(state.clone()), HxRequest(false), general),
            settings_quality_submit(State(state), HxRequest(false), axum::Form(quality)),
        );
        let saved = config::get_config(&db).await.unwrap().unwrap();
        assert_eq!(saved.title_language, "romaji");
        assert_eq!(saved.preferred_resolution, "2160");
    }

    /// With no config row the save answers the "No config row found"
    /// error instead of writing.
    #[tokio::test]
    async fn general_submit_with_no_config_row_renders_friendly_error() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let form = posted("title_language=english").await;
        let page = settings_general_submit(State(state), HxRequest(false), form).await;
        assert!(page_text(page).await.contains("No config row found"));
    }
}

/// The "Sync exclusions" list renders only when it has a use: an account
/// is linked (empty state included), or a series is on it (an exclusion
/// from before an unlink still needs its "Allow again").
mod sync_exclusions_list {
    use super::super::*;
    use crate::models::external_accounts::{LinkRequest, PROVIDER_ANILIST, link};
    use crate::models::sync_exclusions;
    use crate::test_support::{build_test_app_state, in_memory_pool};

    async fn render_integrations(db: &sqlx::SqlitePool) -> String {
        let state = build_test_app_state(db.clone(), None);
        build_settings_template(
            &state,
            Some("integrations".to_string()),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .render()
        .expect("settings page renders")
    }

    #[tokio::test]
    async fn hidden_with_no_account_and_no_entries() {
        let db = in_memory_pool().await;
        let html = render_integrations(&db).await;
        assert!(!html.contains("Sync exclusions"));
    }

    #[tokio::test]
    async fn entries_show_without_an_account() {
        let db = in_memory_pool().await;
        sync_exclusions::add(&db, 1535, None, "Death Note")
            .await
            .expect("add exclusion");
        let html = render_integrations(&db).await;
        assert!(html.contains("Sync exclusions"));
        assert!(html.contains("Death Note"));
        assert!(html.contains("Allow again"));
        assert!(!html.contains("None yet"));
    }

    #[tokio::test]
    async fn linked_account_shows_the_empty_state() {
        let db = in_memory_pool().await;
        link(
            &db,
            LinkRequest {
                provider: PROVIDER_ANILIST.to_string(),
                provider_user_id: "42".to_string(),
                username: "tester".to_string(),
                access_token: "token".to_string(),
                refresh_token: String::new(),
                access_token_expires_at: None,
                score_format: "POINT_10".to_string(),
            },
        )
        .await
        .expect("link account");
        let html = render_integrations(&db).await;
        assert!(html.contains("Sync exclusions"));
        assert!(html.contains("None yet"));
        assert!(!html.contains("Allow again"));
    }
}

#[test]
fn a_short_shim_key_is_refused_by_name() {
    assert_eq!(shim_key_error(None, None, None), None);
    assert_eq!(
        shim_key_error(Some(""), Some("   "), None),
        None,
        "blank clears the key"
    );
    let long = "k".repeat(MIN_SHIM_KEY_CHARS);
    assert_eq!(shim_key_error(Some(&long), Some(&long), None), None);
    assert!(
        shim_key_error(Some("seerr"), None, None)
            .unwrap()
            .contains("Sonarr")
    );
    assert!(
        shim_key_error(Some(&long), Some("seerr"), None)
            .unwrap()
            .contains("Radarr")
    );
}

#[test]
fn a_stored_short_shim_key_is_kept_but_a_new_one_is_checked() {
    let stored = config::Config {
        sonarr_api_key: "seerr-key-12345".to_string(),
        ..config::Config::default()
    };
    assert_eq!(
        shim_key_error(Some("seerr-key-12345"), None, Some(&stored)),
        None,
        "the key Seerr already holds still saves"
    );
    assert!(
        shim_key_error(Some("seerr-key-99999"), None, Some(&stored)).is_some(),
        "a changed short key is refused"
    );
    assert!(
        shim_key_error(None, Some("seerr-key-12345"), Some(&stored)).is_some(),
        "each shim is compared with its own stored key"
    );
    assert!(shim_key_is_short("seerr-key-12345"));
    assert!(!shim_key_is_short(""));
    assert!(!shim_key_is_short(&"k".repeat(MIN_SHIM_KEY_CHARS)));
}

#[tokio::test]
async fn an_install_with_a_short_shim_key_still_saves_the_tab_and_is_warned() {
    // A key saved before the minimum existed must not block saving the
    // tab (a Jellyfin edit included); it is warned about instead.
    use axum::extract::FromRequest;
    let db = crate::test_support::in_memory_pool().await;
    let cfg = config::Config {
        sonarr_enabled: true,
        sonarr_api_key: "seerr-key-12345".to_string(),
        external_sync_interval_minutes: 60,
        ..config::Config::default()
    };
    config::save_config(&db, &cfg).await.unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/settings/integrations")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(
            "sonarr_enabled=on&sonarr_api_key=seerr-key-12345&external_sync_interval_minutes=90",
        ))
        .unwrap();
    let form = Form::<IntegrationsForm>::from_request(req, &())
        .await
        .unwrap();
    let resp = settings_integrations_submit(State(state), HxRequest(false), form)
        .await
        .into_response();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let page = String::from_utf8_lossy(&bytes);
    assert!(
        !page.contains("must be at least"),
        "the save is not refused"
    );
    let saved = config::get_config(&db).await.unwrap().unwrap();
    assert_eq!(saved.external_sync_interval_minutes, 90, "the edit saved");
    assert_eq!(saved.sonarr_api_key, "seerr-key-12345");
    assert!(
        page.contains("shorter than 20 characters"),
        "the tab says to replace the short key"
    );
}

#[tokio::test]
async fn the_legacy_client_passwords_are_cleared_once_after_the_seed() {
    let db = crate::test_support::in_memory_pool().await;
    config::save_config(&db, &config::Config::default())
        .await
        .unwrap();
    sqlx::query("UPDATE config SET qbit_pass = 'old-qbit', deluge_password = 'old-deluge'")
        .execute(&db)
        .await
        .unwrap();
    let passwords = || {
        sqlx::query_as::<_, (String, String)>("SELECT qbit_pass, deluge_password FROM config")
            .fetch_one(&db)
    };
    sqlx::query("DELETE FROM schema_migrations WHERE id = 'legacy_client_passwords_cleared_v1'")
        .execute(&db)
        .await
        .unwrap();
    crate::models::migrate(&db).await.unwrap();
    assert_eq!(passwords().await.unwrap(), (String::new(), String::new()));
    // Once: a later value (a restore, a hand edit) is not touched again.
    sqlx::query("UPDATE config SET qbit_pass = 'later'")
        .execute(&db)
        .await
        .unwrap();
    crate::models::migrate(&db).await.unwrap();
    assert_eq!(passwords().await.unwrap().0, "later");
}

#[tokio::test]
async fn the_integrations_tab_never_carries_a_saved_credential() {
    let db = crate::test_support::in_memory_pool().await;
    let cfg = config::Config {
        jellyfin_url: "http://jelly:8096".into(),
        jellyfin_api_key: "jf-secret-321".into(),
        ..Default::default()
    };
    config::save_config(&db, &cfg).await.unwrap();
    let state = crate::test_support::build_test_app_state(db, None);
    let page = build_settings_template(
        &state,
        Some("integrations".into()),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .render()
    .unwrap();
    assert!(!page.contains("jf-secret-321"));
    assert!(page.contains(crate::handlers::secret_field::KEEP_PLACEHOLDER));
}
