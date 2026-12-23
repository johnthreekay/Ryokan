use super::*;

#[test]
fn sanitize_label_strips_control_chars() {
    // A newline would end rtorrent's inline `d.custom1.set="..."` early.
    assert_eq!(sanitize_label("ryokan\nmalicious"), "ryokanmalicious");
    assert_eq!(sanitize_label("ry\tokan"), "ryokan");
    assert_eq!(sanitize_label("ryokan\0"), "ryokan");
    assert_eq!(sanitize_label("  ryokan  "), "ryokan");
}

#[test]
fn sanitize_label_defaults_to_ryokan_when_empty_or_only_control() {
    assert_eq!(sanitize_label(""), "ryokan");
    assert_eq!(sanitize_label("   "), "ryokan");
    assert_eq!(sanitize_label("\n\t\r"), "ryokan");
}

#[test]
fn sanitize_label_preserves_unicode_and_spaces() {
    // Only control characters go: spaces and non-ASCII survive.
    assert_eq!(sanitize_label("anime batch"), "anime batch");
    assert_eq!(sanitize_label("アニメ"), "アニメ");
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

#[test]
fn resolve_grab_preview_mode_general_tab_accepts_form_value() {
    assert_eq!(
        resolve_grab_preview_mode(Some("never"), Some("general"), Some("batches_only")),
        "never"
    );
    assert_eq!(
        resolve_grab_preview_mode(Some("batches_only"), Some("general"), Some("never")),
        "batches_only"
    );
}

#[test]
fn resolve_grab_preview_mode_unknown_form_value_coerces_to_default() {
    // An unknown value (a hand-written POST) becomes "batches_only".
    assert_eq!(
        resolve_grab_preview_mode(Some(""), Some("general"), Some("never")),
        "batches_only"
    );
    assert_eq!(
        resolve_grab_preview_mode(Some("always"), Some("general"), Some("never")),
        "batches_only"
    );
    assert_eq!(
        resolve_grab_preview_mode(None, Some("general"), Some("never")),
        "batches_only"
    );
}

#[test]
fn resolve_grab_preview_mode_other_tabs_preserve_existing() {
    // Every tab posts the same form shape, without the picker outside
    // General, so other tabs must not reset it.
    assert_eq!(
        resolve_grab_preview_mode(None, Some("quality"), Some("never")),
        "never"
    );
    assert_eq!(
        resolve_grab_preview_mode(None, Some("groups"), Some("batches_only")),
        "batches_only"
    );
    assert_eq!(
        resolve_grab_preview_mode(Some("never"), Some("library"), Some("batches_only")),
        "batches_only"
    );
}

#[test]
fn resolve_grab_preview_mode_missing_tab_uses_form_value() {
    // No tab: treated like General.
    assert_eq!(
        resolve_grab_preview_mode(Some("never"), None, Some("batches_only")),
        "never"
    );
}

#[test]
fn resolve_grab_preview_mode_missing_existing_defaults_to_batches_only() {
    assert_eq!(
        resolve_grab_preview_mode(None, Some("quality"), None),
        "batches_only"
    );
}

// ── watch-list sync interval resolver ─────────────────────

#[test]
fn resolve_external_sync_interval_integrations_tab_accepts_in_range() {
    // 15 and 10080 are inclusive bounds.
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(15), Some("integrations"), Some(30)),
        15
    );
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(10080), Some("integrations"), Some(30)),
        10080
    );
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(60), Some("integrations"), Some(30)),
        60
    );
}

#[test]
fn resolve_external_sync_interval_out_of_range_coerces_to_default() {
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(14), Some("integrations"), Some(30)),
        EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN
    );
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(10081), Some("integrations"), Some(30)),
        EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN
    );
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(0), Some("integrations"), Some(30)),
        EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN
    );
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(-1), Some("integrations"), Some(30)),
        EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN
    );
}

#[test]
fn resolve_external_sync_interval_other_tabs_preserve_existing() {
    assert_eq!(
        resolve_external_sync_interval_minutes(None, Some("quality"), Some(60)),
        60
    );
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(120), Some("quality"), Some(60)),
        60
    );
}

#[test]
fn resolve_external_sync_interval_missing_tab_uses_form_value() {
    assert_eq!(
        resolve_external_sync_interval_minutes(Some(120), None, Some(30)),
        120
    );
}

#[test]
fn resolve_external_sync_interval_missing_form_value_preserves_existing() {
    // Field absent: keep the stored value, so a UI bug can't reset it.
    assert_eq!(
        resolve_external_sync_interval_minutes(None, Some("integrations"), Some(60)),
        60
    );
}

#[test]
fn resolve_external_sync_interval_missing_existing_uses_default() {
    assert_eq!(
        resolve_external_sync_interval_minutes(None, Some("quality"), None),
        EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN
    );
}

#[test]
fn resolve_external_sync_interval_missing_form_and_existing_uses_default() {
    assert_eq!(
        resolve_external_sync_interval_minutes(None, Some("integrations"), None),
        EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN
    );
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
    for tab in [
        "integrations",
        "quality",
        "custom_formats",
        "groups",
        "general",
        "indexers",
    ] {
        assert_eq!(normalize_settings_tab(Some(tab.into())), tab);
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
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use axum::body::to_bytes;
    use axum::extract::State;
    use axum::response::IntoResponse;
    use axum_htmx::HxRequest;
    use sqlx::SqlitePool;

    async fn body_string(resp: axum::response::Response) -> String {
        let bytes = to_bytes(resp.into_body(), 2 * 1024 * 1024)
            .await
            .expect("read body");
        String::from_utf8(bytes.to_vec()).expect("utf-8 body")
    }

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
            active_client: "deluge".to_string(),
            qbit_url: "http://qbit.seed:8080".to_string(),
            qbit_user: "qbit-seed-user".to_string(),
            qbit_pass: "qbit-seed-pass".to_string(),
            qbit_category: "qbit-seed-cat".to_string(),
            qbit_download_path: "/seed/qbit".to_string(),
            deluge_url: "http://deluge.seed:8112".to_string(),
            deluge_password: "deluge-seed-pass".to_string(),
            deluge_label: "deluge-seed-label".to_string(),
            deluge_download_path: "/seed/deluge".to_string(),
            transmission_url: "http://trans.seed:9091".to_string(),
            transmission_user: "trans-seed-user".to_string(),
            transmission_password: "trans-seed-pass".to_string(),
            transmission_label: "trans-seed-label".to_string(),
            transmission_download_path: "/seed/trans".to_string(),
            rtorrent_url: "http://rt.seed:8081".to_string(),
            rtorrent_user: "rt-seed-user".to_string(),
            rtorrent_password: "rt-seed-pass".to_string(),
            rtorrent_label: "rt-seed-label".to_string(),
            rtorrent_download_path: "/seed/rt".to_string(),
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
    async fn general_submit_non_htmx_round_trips_every_field() {
        // Every owned field must land at the submitted value (see
        // `seed_distinct_config`), and the answer is the full page.
        let db = in_memory_pool().await;
        seed_distinct_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_general_submit(
            State(state),
            HxRequest(false),
            axum::Form(GeneralForm {
                media_root: "/submit/media".to_string(),
                title_language: "romaji".to_string(),
                rss_master_enabled: None,      // submit→false, seed=true
                rss_interval_minutes: 45,      // seed=20
                post_processing_enabled: None, // submit→false, seed=true
                post_processing_mode: "move".to_string(), // seed=copy
                search_on_monitoring_change: None,
                manual_search_auto_add: None, // submit→false, seed=true
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: "/submit/recycle/".to_string(), // seed=/seed/recycle; trailing slash trimmed
                recycle_bin_age_days: 45,                         // seed=7
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: String::new(),
                backup_directory: String::new(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp).await;
        assert!(
            body.contains(r#"class="page-toolbar settings-toolbar""#),
            "non-HTMX response must be the full SettingsTemplate, not the partial"
        );
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        // Every General-tab field round-trips at the submitted value.
        assert_eq!(saved.media_root, "/submit/media");
        assert_eq!(saved.title_language, "romaji");
        assert!(!saved.rss_master_enabled);
        assert!(saved.rss_enabled, "Nyaa-card fields are preserved");
        assert_eq!(saved.rss_interval_minutes, 45);
        assert!(!saved.disable_nyaa_rss, "Nyaa-card fields are preserved");
        assert!(
            saved.skip_native_script_queries,
            "Nyaa-card fields are preserved"
        );
        assert!(!saved.post_processing_enabled);
        assert_eq!(saved.post_processing_mode, "move");
        assert!(!saved.search_on_monitoring_change);
        assert_eq!(saved.recycle_bin_path, "/submit/recycle");
        assert_eq!(saved.recycle_bin_age_days, 45);
        // Fields of other tabs keep the seed values.
        assert_eq!(saved.preferred_resolution, "720");
        assert_eq!(saved.jellyfin_url, "http://jelly.seed:8096");
        assert_eq!(
            saved.media_server_kind, "plex",
            "#315: another tab keeps the type"
        );
        assert!(!saved.write_nfo_files, "another tab keeps the files switch");
    }

    #[tokio::test]
    async fn quality_submit_non_htmx_round_trips_every_field() {
        // Same shape as `general_submit_non_htmx_round_trips_every_field`.
        let db = in_memory_pool().await;
        seed_distinct_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_quality_submit(
            State(state),
            HxRequest(false),
            axum::Form(QualityForm {
                preferred_groups: "SubmitPreferred".to_string(), // seed=SeedPreferred
                blocked_groups: "SubmitBlocked".to_string(),     // seed=SeedBlocked
                strict_preferred_groups: Some("1".to_string()),  // seed=false → submit→true
                preferred_source: "web".to_string(),             // seed=bluray
                preferred_resolution: "2160".to_string(),        // seed=720
                cutoff_source: "bluray".to_string(),             // seed=dvd
                cutoff_resolution: "1080".to_string(),           // seed=480
                proper_policy: "prefer_and_upgrade".to_string(),
                custom_format_cutoff_score: String::new(),
                custom_format_upgrade_increment: String::new(),
                custom_format_minimum_score: None,
                finished_series_quality: "bd_only".to_string(), // seed=same
                prefer_subs: "1".to_string(),                   // seed=false → submit→true
                upgrade_search_enabled: Some(String::new()),    // seed=false → submit→true
                seadex_enabled: None,                           // seed=true → submit→false
                default_custom_query_tokens: Some("submit-tokens".to_string()), // seed=seed-tokens
                search_default_sort: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp).await;
        assert!(
            body.contains(r#"class="page-toolbar settings-toolbar""#),
            "non-HTMX response must be the full SettingsTemplate, not the partial"
        );
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.preferred_groups, "SubmitPreferred");
        assert_eq!(saved.blocked_groups, "SubmitBlocked");
        assert!(saved.strict_preferred_groups);
        assert_eq!(saved.preferred_source, "web");
        assert_eq!(saved.preferred_resolution, "2160");
        assert_eq!(saved.cutoff_source, "bluray");
        assert_eq!(saved.cutoff_resolution, "1080");
        assert_eq!(saved.finished_series_quality, "bd_only");
        assert!(saved.prefer_subs);
        assert!(saved.upgrade_search_enabled);
        assert!(!saved.seadex_enabled);
        assert_eq!(saved.default_custom_query_tokens, "submit-tokens");
        assert_eq!(
            saved.default_restrict_to_uploader, "seed-uploader",
            "Nyaa-card fields are preserved"
        );
        assert!(
            saved.skip_native_script_queries,
            "Nyaa-card fields are preserved"
        );
        // Cross-tab fields (General + Integrations) stay at seed.
        assert_eq!(saved.media_root, "/seed/media");
        assert_eq!(saved.jellyfin_url, "http://jelly.seed:8096");
        assert_eq!(
            saved.media_server_kind, "plex",
            "#315: another tab keeps the type"
        );
        assert!(!saved.write_nfo_files, "another tab keeps the files switch");
        assert_eq!(saved.qbit_url, "http://qbit.seed:8080");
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
                active_client: "transmission".to_string(), // seed=deluge
                qbit_url: "http://qbit.submit:9090".to_string(), // seed=...:8080
                qbit_user: "qbit-submit-user".to_string(),
                qbit_category: "qbit-submit-cat".to_string(),
                qbit_download_path: "/submit/qbit".to_string(),
                deluge_url: "http://deluge.submit:8112".to_string(),
                deluge_label: "deluge-submit-label".to_string(),
                deluge_download_path: "/submit/deluge".to_string(),
                transmission_url: "http://trans.submit:9091".to_string(),
                transmission_user: "trans-submit-user".to_string(),
                transmission_label: "trans-submit-label".to_string(),
                transmission_download_path: "/submit/trans".to_string(),
                rtorrent_url: "http://rt.submit:8081".to_string(),
                rtorrent_user: "rt-submit-user".to_string(),
                rtorrent_label: "rt-submit-label".to_string(),
                rtorrent_download_path: "/submit/rt".to_string(),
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
        let body = body_string(resp).await;
        assert!(
            body.contains(r#"class="page-toolbar settings-toolbar""#),
            "non-HTMX response must be the full SettingsTemplate, not the partial"
        );
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.active_client, "transmission");
        assert_eq!(saved.qbit_url, "http://qbit.submit:9090");
        assert_eq!(saved.qbit_user, "qbit-submit-user");
        assert_eq!(saved.qbit_pass, "qbit-seed-pass", "never posted, kept");
        assert_eq!(saved.qbit_category, "qbit-submit-cat");
        assert_eq!(saved.qbit_download_path, "/submit/qbit");
        assert_eq!(saved.deluge_url, "http://deluge.submit:8112");
        assert_eq!(saved.deluge_password, "deluge-seed-pass");
        assert_eq!(saved.deluge_label, "deluge-submit-label");
        assert_eq!(saved.deluge_download_path, "/submit/deluge");
        assert_eq!(saved.transmission_url, "http://trans.submit:9091");
        assert_eq!(saved.transmission_user, "trans-submit-user");
        assert_eq!(saved.transmission_password, "trans-seed-pass");
        assert_eq!(saved.transmission_label, "trans-submit-label");
        assert_eq!(saved.transmission_download_path, "/submit/trans");
        assert_eq!(saved.rtorrent_url, "http://rt.submit:8081");
        assert_eq!(saved.rtorrent_user, "rt-submit-user");
        assert_eq!(saved.rtorrent_password, "rt-seed-pass");
        assert_eq!(saved.rtorrent_label, "rt-submit-label");
        assert_eq!(saved.rtorrent_download_path, "/submit/rt");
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

    /// Empty media_root → no warning. Mutating `!cfg.media_root.is_empty()`
    /// to drop the `!` would emit a warning here (since
    /// !"".is_empty() is false, and `false && X` short-circuits).
    #[tokio::test]
    async fn general_tab_save_persists_misgrab_auto_remove_off_and_on() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let form = |checked: bool| GeneralForm {
            media_root: String::new(),
            title_language: "english".to_string(),
            rss_master_enabled: None,
            rss_interval_minutes: 15,
            post_processing_enabled: None,
            post_processing_mode: "hardlink".to_string(),
            search_on_monitoring_change: None,
            manual_search_auto_add: None,
            misgrab_auto_remove: checked.then(String::new),
            auto_redownload_failed: checked.then(String::new),
            import_extra_files: None,
            extra_file_extensions: String::new(),
            grab_preview_mode: None,
            auto_grab_on_add: None,
            recycle_bin_path: String::new(),
            recycle_bin_age_days: 30,
            import_stall_hours: 24,
            series_folder_format: String::new(),
            season_folder_format: String::new(),
            episode_file_format: String::new(),
            backup_schedule: String::new(),
            backup_directory: String::new(),
            backup_retention_count: 7,
            backup_include_artwork: None,
            theme: None,
        };
        // An unchecked box is absent from the POST body: off.
        let _ = settings_general_submit(
            State(state.clone()),
            HxRequest(true),
            axum::Form(form(false)),
        )
        .await
        .into_response();
        let saved = config::get_config(&db).await.unwrap().unwrap();
        assert!(!saved.misgrab_auto_remove, "unchecked saves off");
        let _ = settings_general_submit(State(state), HxRequest(true), axum::Form(form(true)))
            .await
            .into_response();
        let saved = config::get_config(&db).await.unwrap().unwrap();
        assert!(saved.misgrab_auto_remove, "checked saves on");
    }

    /// The General tab saves the stall window, clamped to 0..=720 hours.
    #[tokio::test]
    async fn general_tab_save_persists_and_clamps_import_stall_hours() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let form = |hours: i64| GeneralForm {
            media_root: String::new(),
            title_language: "english".to_string(),
            rss_master_enabled: None,
            rss_interval_minutes: 15,
            post_processing_enabled: None,
            post_processing_mode: "hardlink".to_string(),
            search_on_monitoring_change: None,
            manual_search_auto_add: None,
            misgrab_auto_remove: None,
            auto_redownload_failed: None,
            import_extra_files: None,
            extra_file_extensions: String::new(),
            grab_preview_mode: None,
            auto_grab_on_add: None,
            recycle_bin_path: String::new(),
            recycle_bin_age_days: 30,
            import_stall_hours: hours,
            series_folder_format: String::new(),
            season_folder_format: String::new(),
            episode_file_format: String::new(),
            backup_schedule: String::new(),
            backup_directory: String::new(),
            backup_retention_count: 7,
            backup_include_artwork: None,
            theme: None,
        };
        for (submitted, expected) in [(36, 36), (0, 0), (-5, 0), (9000, 720)] {
            let _ = settings_general_submit(
                State(state.clone()),
                HxRequest(true),
                axum::Form(form(submitted)),
            )
            .await
            .into_response();
            let saved = config::get_config(&db).await.unwrap().unwrap();
            assert_eq!(saved.import_stall_hours, expected, "submitted {submitted}");
        }
    }

    #[tokio::test]
    async fn general_save_with_empty_media_root_emits_no_warning() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(GeneralForm {
                media_root: String::new(),
                title_language: "english".to_string(),
                rss_master_enabled: None,
                rss_interval_minutes: 15,
                post_processing_enabled: None,
                post_processing_mode: "hardlink".to_string(),
                search_on_monitoring_change: None,
                manual_search_auto_add: None,
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: String::new(),
                recycle_bin_age_days: 30,
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: String::new(),
                backup_directory: String::new(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        )
        .await
        .into_response();
        let body = body_string(resp).await;
        assert!(body.contains("Settings saved."));
        assert!(
            !body.contains("not accessible"),
            "empty media_root must not surface the inaccessible-path warning"
        );
    }

    /// A media root that doesn't exist gives a warning.
    #[tokio::test]
    async fn general_save_with_nonexistent_media_root_emits_warning() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(GeneralForm {
                media_root: "/nonexistent-test-path-9b3a2".to_string(),
                title_language: "english".to_string(),
                rss_master_enabled: None,
                rss_interval_minutes: 15,
                post_processing_enabled: None,
                post_processing_mode: "hardlink".to_string(),
                search_on_monitoring_change: None,
                manual_search_auto_add: None,
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: String::new(),
                recycle_bin_age_days: 30,
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: String::new(),
                backup_directory: String::new(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        )
        .await
        .into_response();
        let body = body_string(resp).await;
        assert!(body.contains("Settings saved."));
        assert!(
            body.contains("not accessible"),
            "non-existent media_root must surface the inaccessible-path warning"
        );
        assert!(body.contains("/nonexistent-test-path-9b3a2"));
        // The problem is a warning on the page; the confirmation is only
        // the hidden toast element, with no banner.
        let confirmation = body
            .split(r#"data-ryokan-toast="success""#)
            .nth(1)
            .and_then(|rest| rest.split("</div>").next())
            .unwrap_or("");
        assert!(confirmation.contains("Settings saved."));
        assert!(
            !confirmation.contains("not accessible"),
            "the warning is not part of the confirmation toast"
        );
        assert!(
            body.contains(r#"class="alert alert-warn" data-ryokan-toast="warn""#),
            "the warning is a banner of its own"
        );
        assert!(
            !body.contains("alert-success"),
            "a save has no confirmation banner"
        );
    }

    /// A save while the library share is not mounted, with the recycle bin
    /// and the backup folder inside the media root, creates none of them.
    #[tokio::test]
    async fn general_save_never_creates_a_missing_media_root() {
        let tmp = tempfile::tempdir().unwrap();
        let share = tmp.path().join("nas");
        let media_root = share.join("anime");
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(GeneralForm {
                media_root: media_root.display().to_string(),
                title_language: "english".to_string(),
                rss_master_enabled: None,
                rss_interval_minutes: 15,
                post_processing_enabled: None,
                post_processing_mode: "hardlink".to_string(),
                search_on_monitoring_change: None,
                manual_search_auto_add: None,
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: media_root.join(".recycle").display().to_string(),
                recycle_bin_age_days: 30,
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: "daily".to_string(),
                backup_directory: media_root.join("backups").display().to_string(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        )
        .await
        .into_response();
        let body = body_string(resp).await;
        assert!(body.contains("not accessible"), "{body}");
        assert!(body.contains("Deletes will be refused"), "{body}");
        assert!(body.contains("Scheduled backups will fail"), "{body}");
        assert!(!share.exists());
    }

    /// A media root that is a real directory gives no warning.
    #[tokio::test]
    async fn general_save_with_existing_media_root_emits_no_warning() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().to_string_lossy().into_owned();
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(GeneralForm {
                media_root: path.clone(),
                title_language: "english".to_string(),
                rss_master_enabled: None,
                rss_interval_minutes: 15,
                post_processing_enabled: None,
                post_processing_mode: "hardlink".to_string(),
                search_on_monitoring_change: None,
                manual_search_auto_add: None,
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: String::new(),
                recycle_bin_age_days: 30,
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: String::new(),
                backup_directory: String::new(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        )
        .await
        .into_response();
        let body = body_string(resp).await;
        assert!(body.contains("Settings saved."));
        assert!(
            !body.contains("not accessible"),
            "media_root pointing at an existing dir must not surface the warning"
        );
    }

    // ─── Validation coerce-on-bad-value paths ─────────────────────
    // An invalid value must fall to the default: tests with valid values
    // alone can't tell a deleted default arm from a working match.

    #[tokio::test]
    async fn general_save_coerces_invalid_post_processing_mode_to_hardlink() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(GeneralForm {
                media_root: String::new(),
                title_language: "english".to_string(),
                rss_master_enabled: None,
                rss_interval_minutes: 15,
                post_processing_enabled: None,
                post_processing_mode: "garbage".to_string(),
                search_on_monitoring_change: None,
                manual_search_auto_add: None,
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: String::new(),
                recycle_bin_age_days: 30,
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: String::new(),
                backup_directory: String::new(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        )
        .await
        .into_response();
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.post_processing_mode, "hardlink");
    }

    #[tokio::test]
    async fn general_save_coerces_invalid_title_language_to_english() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(GeneralForm {
                media_root: String::new(),
                title_language: "klingon".to_string(),
                rss_master_enabled: None,
                rss_interval_minutes: 15,
                post_processing_enabled: None,
                post_processing_mode: "hardlink".to_string(),
                search_on_monitoring_change: None,
                manual_search_auto_add: None,
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: String::new(),
                recycle_bin_age_days: 30,
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: String::new(),
                backup_directory: String::new(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        )
        .await
        .into_response();
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.title_language, "english");
    }

    #[tokio::test]
    async fn quality_save_coerces_invalid_finished_series_quality_to_prefer_bd() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_quality_submit(
            State(state),
            HxRequest(true),
            axum::Form(QualityForm {
                preferred_groups: String::new(),
                blocked_groups: String::new(),
                strict_preferred_groups: None,
                preferred_source: "web".to_string(),
                preferred_resolution: "1080".to_string(),
                cutoff_source: "bluray".to_string(),
                cutoff_resolution: "1080".to_string(),
                proper_policy: "prefer_and_upgrade".to_string(),
                custom_format_cutoff_score: String::new(),
                custom_format_upgrade_increment: String::new(),
                custom_format_minimum_score: None,
                finished_series_quality: "garbage".to_string(),
                prefer_subs: "1".to_string(),
                upgrade_search_enabled: None,
                seadex_enabled: None,
                default_custom_query_tokens: None,
                search_default_sort: None,
            }),
        )
        .await
        .into_response();
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.finished_series_quality, "prefer_bd");
    }

    #[tokio::test]
    async fn integrations_save_coerces_unknown_active_client_to_qbittorrent() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_integrations_submit(
            State(state),
            HxRequest(true),
            axum::Form(IntegrationsForm {
                active_client: "garbage".to_string(),
                qbit_url: String::new(),
                qbit_user: String::new(),
                qbit_category: String::new(),
                qbit_download_path: String::new(),
                deluge_url: String::new(),
                deluge_label: String::new(),
                deluge_download_path: String::new(),
                transmission_url: String::new(),
                transmission_user: String::new(),
                transmission_label: String::new(),
                transmission_download_path: String::new(),
                rtorrent_url: String::new(),
                rtorrent_user: String::new(),
                rtorrent_label: String::new(),
                rtorrent_download_path: String::new(),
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
            }),
        )
        .await
        .into_response();
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.active_client, "qbittorrent");
    }

    /// A Connections form with every field blank.
    fn integrations_form() -> IntegrationsForm {
        IntegrationsForm {
            active_client: String::new(),
            qbit_url: String::new(),
            qbit_user: String::new(),
            qbit_category: String::new(),
            qbit_download_path: String::new(),
            deluge_url: String::new(),
            deluge_label: String::new(),
            deluge_download_path: String::new(),
            transmission_url: String::new(),
            transmission_user: String::new(),
            transmission_label: String::new(),
            transmission_download_path: String::new(),
            rtorrent_url: String::new(),
            rtorrent_user: String::new(),
            rtorrent_label: String::new(),
            rtorrent_download_path: String::new(),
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
        let body = body_string(resp).await;
        assert!(body.contains("Settings saved."), "the save is not refused");
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.external_sync_interval_minutes, 45);
    }

    /// A blank interval is a number field's own empty value: the rest of
    /// the form is saved, and the interval is reset like one out of range.
    #[tokio::test]
    async fn integrations_save_with_a_blank_interval_saves_the_rest() {
        use axum::extract::FromRequest;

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
            let body = format!(
                "radarr_enabled=on&radarr_api_key=radarr-key-of-{stored}-minutes\
                 &external_sync_interval_minutes={typed}"
            );
            let request = axum::http::Request::post("/settings/integrations")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(body))
                .unwrap();
            let form = axum::Form::<IntegrationsForm>::from_request(request, &())
                .await
                .unwrap_or_else(|refused| panic!("{typed:?} is refused: {refused}"));
            let resp = settings_integrations_submit(State(state.clone()), HxRequest(true), form)
                .await
                .into_response();
            assert!(
                body_string(resp).await.contains("Settings saved."),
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
        let body = body_string(resp).await;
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

        let body = body_string(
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
        let body = body_string(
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
        let body = body_string(resp).await;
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

    /// `general_response` with `cfg = None` renders the stored row, not
    /// `Config::default()`.
    #[tokio::test]
    async fn general_response_with_no_cfg_falls_back_to_db_row() {
        let db = in_memory_pool().await;
        seed_distinct_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = general_response(&state, None, None, None, true).await;
        let body = body_string(resp).await;
        assert!(
            body.contains("/seed/media"),
            "general_response with cfg=None must read the row from the DB"
        );
    }

    /// A Quality form that changes nothing but what a test sets.
    fn quality_form() -> QualityForm {
        QualityForm {
            preferred_groups: String::new(),
            blocked_groups: String::new(),
            strict_preferred_groups: None,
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
            default_custom_query_tokens: None,
            search_default_sort: None,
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
        let _ = {
            let mut form = quality_form();
            form.custom_format_minimum_score = Some("40".to_string());
            settings_quality_submit(State(state.clone()), HxRequest(true), axum::Form(form)).await
        };

        let mut form = quality_form();
        form.custom_format_minimum_score = Some("lots".to_string());
        form.preferred_groups = "TypedGroup".to_string();
        form.search_default_sort = Some("size".to_string());
        let resp = settings_quality_submit(State(state), HxRequest(true), axum::Form(form))
            .await
            .into_response();
        let body = body_string(resp).await;
        assert!(
            body.contains("Minimum Custom Format score must be a whole number"),
            "the refusal names the field"
        );
        assert!(
            body.contains("TypedGroup"),
            "the other fields come back as typed"
        );
        // The Search page order isn't in `Config`, so the answer must
        // carry the posted one separately.
        assert!(
            body.contains(r#"<option value="size" selected>"#),
            "the order that was picked comes back: {body}"
        );
        assert_eq!(
            config::get_search_default_sort(&db).await,
            "score",
            "and is not saved"
        );
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.custom_format_minimum_score, 40, "nothing is saved");
        assert_ne!(saved.preferred_groups, "TypedGroup", "nothing is saved");
    }

    /// The Search page order is saved with the Quality form, and only an
    /// order the page knows.
    #[tokio::test]
    async fn quality_save_stores_the_search_page_order_when_the_page_knows_it() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        // Unset: the score.
        assert_eq!(config::get_search_default_sort(&db).await, "score");
        let save = |sort: Option<&str>| {
            let mut form = quality_form();
            form.search_default_sort = sort.map(str::to_string);
            settings_quality_submit(State(state.clone()), HxRequest(true), axum::Form(form))
        };

        let resp = save(Some("date")).await.into_response();
        assert_eq!(config::get_search_default_sort(&db).await, "date");
        let body = body_string(resp).await;
        assert!(
            body.contains(r#"<option value="date" selected>"#),
            "the answer shows the order that was saved"
        );
        // An unknown order, or no field, keeps the saved one.
        let _ = save(Some("comments")).await;
        assert_eq!(config::get_search_default_sort(&db).await, "date");
        let _ = save(None).await;
        assert_eq!(config::get_search_default_sort(&db).await, "date");
        let _ = save(Some("score")).await;
        assert_eq!(config::get_search_default_sort(&db).await, "score");
    }

    /// `quality_response` with `cfg = None` renders the stored row.
    #[tokio::test]
    async fn quality_response_with_no_cfg_falls_back_to_db_row() {
        let db = in_memory_pool().await;
        seed_distinct_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = quality_response(&state, None, None, None, true).await;
        let body = body_string(resp).await;
        assert!(
            body.contains("SeedPreferred"),
            "quality_response with cfg=None must read the row from the DB"
        );
    }

    /// `integrations_response` with `cfg = None` renders the stored row.
    #[tokio::test]
    async fn integrations_response_with_no_cfg_falls_back_to_db_row() {
        let db = in_memory_pool().await;
        seed_distinct_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = integrations_response(&state, None, None, None, true).await;
        let body = body_string(resp).await;
        // Seeded jellyfin_url renders as an input value attribute.
        assert!(
            body.contains("http://jelly.seed:8096"),
            "integrations_response with cfg=None must read the row from the DB"
        );
    }

    // ─── Integrations active_client coercion ──────────────────────
    // The round-trip test only posts "transmission"; these cover the other
    // named arms. Unknown values are covered above.

    #[tokio::test]
    async fn integrations_save_preserves_active_client_deluge() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_integrations_submit(
            State(state),
            HxRequest(true),
            axum::Form(IntegrationsForm {
                active_client: "deluge".to_string(),
                qbit_url: String::new(),
                qbit_user: String::new(),
                qbit_category: String::new(),
                qbit_download_path: String::new(),
                deluge_url: String::new(),
                deluge_label: String::new(),
                deluge_download_path: String::new(),
                transmission_url: String::new(),
                transmission_user: String::new(),
                transmission_label: String::new(),
                transmission_download_path: String::new(),
                rtorrent_url: String::new(),
                rtorrent_user: String::new(),
                rtorrent_label: String::new(),
                rtorrent_download_path: String::new(),
                jellyfin_url: String::new(),
                jellyfin_api_key: String::new(),
                media_server_kind: Some("Emby".to_string()),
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
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.active_client, "deluge");
        assert_eq!(
            saved.media_server_kind, "emby",
            "#315: the posted type is stored"
        );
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
        let body = body_string(save(Some("tvdb"), Some("short")).await).await;
        assert!(body.contains(TVDB_PICKED), "{body}");
        assert_eq!(stored().await, SeasonNumbers::Tmdb);

        let body = body_string(save(Some("tvdb"), None).await).await;
        assert!(body.contains(TVDB_PICKED), "{body}");
        assert_eq!(stored().await, SeasonNumbers::Tvdb);
        for keeps in [None, Some("anidb")] {
            let _ = save(keeps, None).await;
            assert_eq!(stored().await, SeasonNumbers::Tvdb, "{keeps:?}");
        }
        let _ = save(Some("tmdb"), None).await;
        assert_eq!(stored().await, SeasonNumbers::Tmdb);
    }

    #[tokio::test]
    async fn integrations_save_preserves_active_client_rtorrent() {
        let db = in_memory_pool().await;
        seed_initial_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_integrations_submit(
            State(state),
            HxRequest(true),
            axum::Form(IntegrationsForm {
                active_client: "rtorrent".to_string(),
                qbit_url: String::new(),
                qbit_user: String::new(),
                qbit_category: String::new(),
                qbit_download_path: String::new(),
                deluge_url: String::new(),
                deluge_label: String::new(),
                deluge_download_path: String::new(),
                transmission_url: String::new(),
                transmission_user: String::new(),
                transmission_label: String::new(),
                transmission_download_path: String::new(),
                rtorrent_url: String::new(),
                rtorrent_user: String::new(),
                rtorrent_label: String::new(),
                rtorrent_download_path: String::new(),
                jellyfin_url: String::new(),
                jellyfin_api_key: String::new(),
                media_server_kind: Some("kodi".to_string()),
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
        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.active_client, "rtorrent");
        assert_eq!(
            saved.media_server_kind, "jellyfin",
            "#315: an unknown type is Jellyfin"
        );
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
        form.active_client = "qbittorrent".to_string();
        form.jellyfin_url = "http://127.0.0.1:1".to_string();
        form.jellyfin_api_key = "media-key".to_string();
        let resp =
            settings_integrations_submit(State(state.clone()), HxRequest(false), axum::Form(form))
                .await
                .into_response();
        let body = body_string(resp).await;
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
        form.active_client = "qbittorrent".to_string();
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
                active_client: "qbittorrent".to_string(),
                qbit_url: String::new(),
                qbit_user: String::new(),
                qbit_category: String::new(),
                qbit_download_path: String::new(),
                deluge_url: String::new(),
                deluge_label: String::new(),
                deluge_download_path: String::new(),
                transmission_url: String::new(),
                transmission_user: String::new(),
                transmission_label: String::new(),
                transmission_download_path: String::new(),
                rtorrent_url: String::new(),
                rtorrent_user: String::new(),
                rtorrent_label: String::new(),
                rtorrent_download_path: String::new(),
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
        let body = body_string(resp).await;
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
                active_client: "qbittorrent".to_string(),
                qbit_url: String::new(),
                qbit_user: String::new(),
                qbit_category: String::new(),
                qbit_download_path: String::new(),
                deluge_url: String::new(),
                deluge_label: String::new(),
                deluge_download_path: String::new(),
                transmission_url: String::new(),
                transmission_user: String::new(),
                transmission_label: String::new(),
                transmission_download_path: String::new(),
                rtorrent_url: String::new(),
                rtorrent_user: String::new(),
                rtorrent_label: String::new(),
                rtorrent_download_path: String::new(),
                jellyfin_url: String::new(), // empty — gate must skip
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
        let body = body_string(resp).await;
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

        let general_state = state.clone();
        let quality_state = state.clone();
        let general = settings_general_submit(
            State(general_state),
            HxRequest(false),
            axum::Form(GeneralForm {
                media_root: String::new(),
                title_language: "romaji".to_string(),
                rss_master_enabled: None,
                rss_interval_minutes: 15,
                post_processing_enabled: None,
                post_processing_mode: "hardlink".to_string(),
                search_on_monitoring_change: None,
                manual_search_auto_add: None,
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: String::new(),
                recycle_bin_age_days: 30,
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: String::new(),
                backup_directory: String::new(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        );
        let quality = settings_quality_submit(
            State(quality_state),
            HxRequest(false),
            axum::Form(QualityForm {
                preferred_groups: String::new(),
                blocked_groups: String::new(),
                strict_preferred_groups: None,
                preferred_source: "web".to_string(),
                preferred_resolution: "2160".to_string(),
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
                default_custom_query_tokens: None,
                search_default_sort: None,
            }),
        );
        let (_a, _b) = tokio::join!(general, quality);

        let saved = config::get_config(&db)
            .await
            .expect("get_config")
            .expect("config row");
        assert_eq!(saved.title_language, "romaji");
        assert_eq!(saved.preferred_resolution, "2160");
    }

    /// With no config row the save answers the "No config row found"
    /// error instead of writing.
    #[tokio::test]
    async fn general_submit_with_no_config_row_renders_friendly_error() {
        // No config row seeded.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let resp = settings_general_submit(
            State(state),
            HxRequest(false),
            axum::Form(GeneralForm {
                media_root: String::new(),
                title_language: "english".to_string(),
                rss_master_enabled: None,
                rss_interval_minutes: 15,
                post_processing_enabled: None,
                post_processing_mode: "hardlink".to_string(),
                search_on_monitoring_change: None,
                manual_search_auto_add: None,
                misgrab_auto_remove: None,
                auto_redownload_failed: None,
                import_extra_files: None,
                extra_file_extensions: String::new(),
                grab_preview_mode: None,
                auto_grab_on_add: None,
                recycle_bin_path: String::new(),
                recycle_bin_age_days: 30,
                import_stall_hours: 24,
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: String::new(),
                backup_schedule: String::new(),
                backup_directory: String::new(),
                backup_retention_count: 7,
                backup_include_artwork: None,
                theme: None,
            }),
        )
        .await
        .into_response();
        let body = body_string(resp).await;
        assert!(
            body.contains("No config row found"),
            "expected friendly first-run error in response body"
        );
    }
}

/// Naming templates on the General tab.
mod naming_templates {
    use super::super::*;
    use crate::services::naming::{
        DEFAULT_EPISODE_FILE_FORMAT, DEFAULT_SEASON_FOLDER_FORMAT, DEFAULT_SERIES_FOLDER_FORMAT,
    };
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use axum::body::to_bytes;
    use axum::extract::State;
    use axum::response::IntoResponse;
    use axum_htmx::HxRequest;

    async fn body_string(resp: axum::response::Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        String::from_utf8(bytes.to_vec()).expect("utf8 body")
    }

    async fn seed_config(db: &sqlx::SqlitePool) {
        config::save_config(db, &config::Config::default())
            .await
            .expect("seed config");
    }

    pub(super) fn form(series: &str, season: &str, episode: &str) -> GeneralForm {
        GeneralForm {
            media_root: "/media".to_string(),
            title_language: "english".to_string(),
            rss_master_enabled: None,
            rss_interval_minutes: 15,
            post_processing_enabled: Some(String::new()),
            post_processing_mode: "hardlink".to_string(),
            search_on_monitoring_change: None,
            manual_search_auto_add: None,
            misgrab_auto_remove: None,
            auto_redownload_failed: None,
            import_extra_files: None,
            extra_file_extensions: String::new(),
            grab_preview_mode: None,
            auto_grab_on_add: None,
            recycle_bin_path: String::new(),
            recycle_bin_age_days: 14,
            import_stall_hours: 24,
            series_folder_format: series.to_string(),
            season_folder_format: season.to_string(),
            episode_file_format: episode.to_string(),
            backup_schedule: String::new(),
            backup_directory: String::new(),
            backup_retention_count: 7,
            backup_include_artwork: None,
            theme: None,
        }
    }

    #[tokio::test]
    async fn custom_templates_round_trip_and_render_previews() {
        let db = in_memory_pool().await;
        seed_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(form(
                "{series.title} ({series.year})",
                "S{season.number:00}",
                "[{group}] {series.title} - {episode.number:00} [{quality.full}]{ext}",
            )),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains("Settings saved."), "{body}");
        assert!(
            body.contains("[SubsPlease] Sousou no Frieren - 07 [1080p WEB-DL].mkv"),
            "the saved form re-renders the sample under the episode field: {body}"
        );
        assert!(
            body.contains("Sousou no Frieren (2023)/S01/[SubsPlease]"),
            "{body}"
        );
        let saved = config::get_config(&db).await.unwrap().unwrap();
        assert_eq!(saved.series_folder_format, "{series.title} ({series.year})");
        assert_eq!(saved.season_folder_format, "S{season.number:00}");
        assert_eq!(
            saved.episode_file_format,
            "[{group}] {series.title} - {episode.number:00} [{quality.full}]{ext}"
        );
    }

    #[tokio::test]
    async fn empty_template_fields_store_the_defaults() {
        let db = in_memory_pool().await;
        seed_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(form("", "  ", "")),
        )
        .await
        .into_response();
        let saved = config::get_config(&db).await.unwrap().unwrap();
        assert_eq!(saved.series_folder_format, DEFAULT_SERIES_FOLDER_FORMAT);
        assert_eq!(saved.season_folder_format, DEFAULT_SEASON_FOLDER_FORMAT);
        assert_eq!(saved.episode_file_format, DEFAULT_EPISODE_FILE_FORMAT);
    }

    #[tokio::test]
    async fn invalid_template_is_rejected_without_saving_anything() {
        let db = in_memory_pool().await;
        seed_config(&db).await;
        let state = build_test_app_state(db.clone(), None);
        let mut f = form(
            "{series.title}",
            "Season {season.number:00}",
            "{series.title} - {episode.number:00}",
        );
        f.media_root = "/changed".to_string();
        let resp = settings_general_submit(State(state), HxRequest(true), axum::Form(f))
            .await
            .into_response();
        let body = body_string(resp).await;
        assert!(body.contains("must end with {ext}"), "{body}");
        assert!(
            body.contains("value=\"{series.title} - {episode.number:00}\""),
            "the rejected input stays in the field for editing: {body}"
        );
        let saved = config::get_config(&db).await.unwrap().unwrap();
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
        let out = naming::naming_preview(
            State(state.clone()),
            axum::Json(naming::NamingPreviewRequest {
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

        let out = naming::naming_preview(
            State(state),
            axum::Json(naming::NamingPreviewRequest {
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
        let out = naming::naming_preview(
            State(state.clone()),
            axum::Json(naming::NamingPreviewRequest {
                series_folder_format: String::new(),
                season_folder_format: String::new(),
                episode_file_format: TEMPLATE.to_string(),
            }),
        )
        .await
        .0;
        assert_eq!(out["fields"]["episode_file_format"]["ok"], true);
        assert!(out["warning"].as_str().unwrap().contains(WARNING), "{out}");

        let resp = settings_general_submit(
            State(state),
            HxRequest(true),
            axum::Form(form("", "", TEMPLATE)),
        )
        .await
        .into_response();
        let body = body_string(resp).await;
        assert!(body.contains("Settings saved."), "{body}");
        assert!(body.contains(WARNING), "{body}");
        let saved = config::get_config(&db).await.unwrap().unwrap();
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
        let out = naming::naming_preview(
            State(state),
            axum::Json(naming::NamingPreviewRequest {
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
async fn the_legacy_bulk_save_refuses_a_short_shim_key_too() {
    // `POST /settings` writes the shim keys too.
    use axum::extract::FromRequest;
    let db = crate::test_support::in_memory_pool().await;
    config::save_config(&db, &config::Config::default())
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/settings")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(
            "tab=integrations&sonarr_api_key=seerr&radarr_api_key=\
             &qbit_url=&qbit_user=&qbit_pass=&qbit_category=&qbit_download_path=\
             &jellyfin_url=&jellyfin_api_key=&preferred_groups=&blocked_groups=\
             &preferred_source=&preferred_resolution=&cutoff_source=&cutoff_resolution=\
             &finished_series_quality=&media_root=&title_language=romaji\
             &rss_interval_minutes=15&post_processing_mode=hardlink&prefer_subs=",
        ))
        .unwrap();
    let form = Form::<SettingsForm>::from_request(req, &()).await.unwrap();
    let page = settings_submit(State(state), form).await.0;
    assert!(page.contains("at least"), "the refusal is shown");
    let saved = config::get_config(&db).await.unwrap().unwrap();
    assert_ne!(saved.sonarr_api_key, "seerr");
}

#[tokio::test]
async fn the_legacy_bulk_save_keeps_the_nyaa_card_settings() {
    // `POST /settings` writes a whole row; the Nyaa card's columns come
    // from the saved row, since only the card's own save writes them.
    use axum::extract::FromRequest;
    let db = crate::test_support::in_memory_pool().await;
    let seed = config::Config {
        allow_non_english: true,
        skip_native_script_queries: true,
        ..Default::default()
    };
    config::save_config(&db, &seed).await.unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/settings")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(
            "tab=general&sonarr_api_key=&radarr_api_key=\
             &qbit_url=&qbit_user=&qbit_pass=&qbit_category=&qbit_download_path=\
             &jellyfin_url=&jellyfin_api_key=&preferred_groups=&blocked_groups=\
             &preferred_source=&preferred_resolution=&cutoff_source=&cutoff_resolution=\
             &finished_series_quality=&media_root=&title_language=romaji\
             &rss_interval_minutes=20&post_processing_mode=hardlink&prefer_subs=",
        ))
        .unwrap();
    let form = Form::<SettingsForm>::from_request(req, &()).await.unwrap();
    let _ = settings_submit(State(state), form).await;
    let saved = config::get_config(&db).await.unwrap().unwrap();
    assert_eq!(saved.rss_interval_minutes, 20, "the save went through");
    assert!(saved.allow_non_english);
    assert!(saved.skip_native_script_queries);
}

#[tokio::test]
async fn the_legacy_client_passwords_are_cleared_once_after_the_seed() {
    let db = crate::test_support::in_memory_pool().await;
    let cfg = config::Config {
        qbit_pass: "old-qbit".into(),
        deluge_password: "old-deluge".into(),
        ..Default::default()
    };
    config::save_config(&db, &cfg).await.unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE id = 'legacy_client_passwords_cleared_v1'")
        .execute(&db)
        .await
        .unwrap();
    crate::models::migrate(&db).await.unwrap();
    let saved = config::get_config(&db).await.unwrap().unwrap();
    assert_eq!(
        (saved.qbit_pass.as_str(), saved.deluge_password.as_str()),
        ("", "")
    );
    // Once: a later value (a restore, a hand edit) is not touched again.
    sqlx::query("UPDATE config SET qbit_pass = 'later'")
        .execute(&db)
        .await
        .unwrap();
    crate::models::migrate(&db).await.unwrap();
    assert_eq!(
        config::get_config(&db).await.unwrap().unwrap().qbit_pass,
        "later"
    );
}

#[tokio::test]
async fn the_integrations_tab_never_carries_a_saved_credential() {
    // Neither the Jellyfin key nor the legacy passwords (hidden inputs)
    // may appear in the page.
    let db = crate::test_support::in_memory_pool().await;
    let cfg = config::Config {
        jellyfin_url: "http://jelly:8096".into(),
        jellyfin_api_key: "jf-secret-321".into(),
        qbit_pass: "legacy-secret-654".into(),
        rtorrent_password: "legacy-secret-987".into(),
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
    for secret in ["jf-secret-321", "legacy-secret-654", "legacy-secret-987"] {
        assert!(!page.contains(secret), "{secret} reached the page");
    }
    assert!(page.contains(crate::handlers::secret_field::KEEP_PLACEHOLDER));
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
/// (`services::library_root`) is asked about on the General tab, opened or
/// saved, and the button takes the folder that was shown and no other.
#[tokio::test]
async fn a_doubted_media_root_is_taken_by_the_button_that_shows_it() {
    use crate::models::episode_tags;
    use crate::services::library_root::media_root_is_there;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

    async fn text(page: Response) -> String {
        let body = axum::body::to_bytes(page.into_body(), usize::MAX);
        String::from_utf8(body.await.unwrap().to_vec()).unwrap()
    }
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
            build_settings_template(&state, tab, None, None, None, None, None)
                .await
                .render()
                .unwrap()
        }
    };
    let save = |media_root: &str| {
        let state = state.clone();
        let form = GeneralForm {
            media_root: media_root.to_string(),
            ..naming_templates::form("", "", "")
        };
        async move {
            text(settings_general_submit(State(state), HxRequest(true), axum::Form(form)).await)
                .await
        }
    };
    let press = |page: &str, htmx: bool| {
        let state = state.clone();
        let form = MediaRootAcceptForm {
            path: notice_field(page, "path"),
            inode: notice_field(page, "inode").parse().unwrap(),
            entries: notice_field(page, "entries").parse().unwrap(),
        };
        async move {
            text(settings_media_root_accept(State(state), HxRequest(htmx), axum::Form(form)).await)
                .await
        }
    };

    // Nothing is on record: an empty folder is a new library.
    assert!(!open("general").await.contains(DOUBT));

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

    let shown = open("general").await;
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
        assert_eq!(answer.contains("settings-general-form"), !htmx);
        assert!(media_root_is_there(&db, &cfg).await);
        assert!(!open("general").await.contains(DOUBT));
    }
}

/// A media root that is not there at all has nothing to accept.
#[tokio::test]
async fn a_missing_media_root_is_not_offered_the_button() {
    use crate::test_support::{build_test_app_state, in_memory_pool};
    let db = in_memory_pool().await;
    config::save_config(&db, &config::Config::default())
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let form = GeneralForm {
        media_root: "/nonexistent-test-path-9b3a2".to_string(),
        ..naming_templates::form("", "", "")
    };
    let page = settings_general_submit(State(state), HxRequest(true), axum::Form(form)).await;
    let body = axum::body::to_bytes(page.into_body(), usize::MAX).await;
    let page = String::from_utf8(body.unwrap().to_vec()).unwrap();
    assert!(page.contains("is not accessible"), "{page}");
    assert!(!page.contains("This folder is right"), "{page}");
}
