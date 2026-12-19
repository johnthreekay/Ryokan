use super::*;
use crate::services::download_client::DownloadClient;
use crate::services::download_client::qbittorrent::QbitClient;
use crate::services::download_client::test_helpers;
use crate::test_support;
use std::sync::Arc;

// ─── CI-gated library-CRUD coverage ────────────────────
//
// These tests exercise the handler functions directly (not via
// the axum router) so they don't need a download client wired
// in. The complex client-backed paths (d1 / d2 / d3 above) stay
// env-gated; what lives below is the straight DB-mutation shape
// that drives the Library UI: set_folder, set_monitoring,
// set_allow_upgrades, set_episode_monitoring, set_search_overrides,
// set_manual_override. Handler calls take `State<AppState>` and
// `Json<Form>` and return `Result<Json<Value>, (StatusCode, _)>`
// — we construct Forms directly by field (crud.rs is a child
// module of `library`, so private form fields are visible).
mod crud_ci {
    use super::super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::Json as AxumJson;

    // Wrap the Result → extract the JSON body on success,
    // panicking on Err so tests surface the status / message.
    async fn ok_json<T>(res: Result<AxumJson<T>, (StatusCode, String)>) -> T {
        match res {
            Ok(AxumJson(body)) => body,
            Err((status, msg)) => panic!("handler returned error: {status} {msg}"),
        }
    }

    // For handlers that return `Response` (HTMX-aware ones that
    // branch on `HxRequest`), parse the body bytes as JSON. Used
    // by the non-HTMX path tests where the handler returns JSON.
    async fn response_json(resp: axum::response::Response) -> serde_json::Value {
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read response body");
        serde_json::from_slice(&body).expect("parse response body as JSON")
    }

    // ─── set_folder ──────────────────────────────────────────

    #[tokio::test]
    async fn set_folder_persists_sanitized_name_on_happy_path() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 10, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::SetFolderForm {
            series_id,
            folder_name: "My Show - 2024".to_string(),
        };
        let _ = ok_json(set_folder(State(state), AxumJson(form)).await).await;
        let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(folder, "My Show - 2024");
    }

    #[tokio::test]
    async fn set_folder_rejects_name_containing_path_separator() {
        // Caller passes `show/../etc`; sanitize strips the slash
        // and the sanitized output differs from the input — the
        // handler rejects with 400 per the policy of "we don't
        // silently rewrite folder names, we refuse the grey-area
        // input so the user picks an unambiguous one."
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 11, "Show").await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetFolderForm {
            series_id,
            folder_name: "show/../etc".to_string(),
        };
        let err = set_folder(State(state), AxumJson(form))
            .await
            .expect_err("should reject slashed folder name");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn set_folder_refuses_a_folder_another_series_has() {
        // Two series naming one folder read each other's files, and a
        // delete or an upgrade of one recycles the other's episodes.
        let db = in_memory_pool().await;
        let first = seed_series(&db, 13, "Show").await;
        let second = seed_series(&db, 14, "Show Again").await;
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::SetFolderForm {
            series_id: second,
            folder_name: "show".to_string(),
        };
        let err = set_folder(State(state), AxumJson(form))
            .await
            .expect_err("the folder is taken");
        assert_eq!(err.0, StatusCode::CONFLICT);
        let folders: Vec<String> =
            sqlx::query_scalar("SELECT folder_name FROM series WHERE id IN (?, ?) ORDER BY id")
                .bind(first)
                .bind(second)
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(folders, ["Show", "Show Again"]);
    }

    #[tokio::test]
    async fn set_folder_answers_404_for_a_series_that_is_not_there() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetFolderForm {
            series_id: 99_999,
            folder_name: "Nobody".to_string(),
        };
        let err = set_folder(State(state), AxumJson(form))
            .await
            .expect_err("no such series");
        assert_eq!(err.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn set_folder_rejects_empty_name() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 12, "Show").await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetFolderForm {
            series_id,
            folder_name: String::new(),
        };
        let err = set_folder(State(state), AxumJson(form))
            .await
            .expect_err("should reject empty folder name");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
    }

    async fn monitored(db: &sqlx::SqlitePool, series_id: i64) -> Vec<i32> {
        crate::models::monitoring::get_monitored_episode_numbers(db, series_id)
            .await
            .unwrap()
    }

    async fn move_to(state: &AppState, series_id: i64, folder_name: &str) {
        let form = super::super::SetFolderForm {
            series_id,
            folder_name: folder_name.to_string(),
        };
        let _ = ok_json(set_folder(State(state.clone()), AxumJson(form)).await).await;
    }

    /// Plex's `.plexmatch` lists the files of the folder the series is
    /// in: pointed at another folder, the series gets one there.
    #[tokio::test]
    async fn set_folder_writes_the_plex_file_of_the_new_folder() {
        use crate::services::{anibridge, plexmatch};
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tmdb_episode_spans_for_tests(&[(500, 2, 1, 12, 10, 1)]).await;
        let db = in_memory_pool().await;
        let media = tempfile::tempdir().unwrap();
        crate::models::config::save_config(
            &db,
            &crate::models::config::Config {
                media_root: media.path().to_string_lossy().into_owned(),
                media_server_kind: "plex".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let series_id = seed_series(&db, 10, "Show").await;
        let kept = media.path().join("Show II (2019)");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("Show II - 03.mkv"), b"video").unwrap();
        let state = build_test_app_state(db.clone(), None);

        move_to(&state, series_id, "Show II (2019)").await;

        let text = std::fs::read_to_string(kept.join(plexmatch::FILE_NAME)).unwrap();
        assert!(
            text.ends_with("tmdbid: 500\nep: S02E03: Show II - 03.mkv\n"),
            "{text}"
        );
        assert!(!media.path().join("Show").exists(), "no folder is made");
        anibridge::clear_cache_for_tests().await;
    }

    /// Another folder is not another mode. Picking one used to apply
    /// the series' mode again: an episode turned off by hand came back,
    /// and Future Episodes dropped the episode it had been waiting for
    /// once that had aired.
    #[tokio::test]
    async fn set_folder_keeps_the_monitor_rows_of_a_mode_that_is_not_the_folder_s() {
        use crate::models::monitoring::MonitorMode;
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let by_hand = seed_series(&db, 13, "Hand Set").await;
        sqlx::query("UPDATE series SET status = 'FINISHED', episodes = 12 WHERE id = ?")
            .bind(by_hand)
            .execute(&db)
            .await
            .unwrap();
        monitoring_service::apply_monitor_mode(&db, by_hand, MonitorMode::All)
            .await
            .unwrap();
        crate::models::monitoring::set_episode_monitored(&db, by_hand, 3, false)
            .await
            .unwrap();
        move_to(&state, by_hand, "Hand Set 2").await;
        assert!(!monitored(&db, by_hand).await.contains(&3));

        let weekly = seed_series(&db, 14, "Weekly").await;
        sqlx::query("UPDATE series SET status = 'RELEASING', episodes = 12 WHERE id = ?")
            .bind(weekly)
            .execute(&db)
            .await
            .unwrap();
        let slot = |episode: i32, offset: i64| {
            let db = db.clone();
            async move {
                sqlx::query(
                    "INSERT INTO episode_airings (series_id, episode, airing_at)
                     VALUES (?, ?, unixepoch() + ?)
                     ON CONFLICT(series_id, episode) DO UPDATE SET airing_at = excluded.airing_at",
                )
                .bind(weekly)
                .bind(episode)
                .bind(offset)
                .execute(&db)
                .await
                .unwrap();
            }
        };
        for episode in 1..=12 {
            slot(episode, i64::from(episode - 5) * 7 * 86_400 + 3600).await;
        }
        monitoring_service::apply_monitor_mode(&db, weekly, MonitorMode::Future)
            .await
            .unwrap();
        assert_eq!(monitored(&db, weekly).await, (5..=12).collect::<Vec<_>>());
        // The fifth airs, and is not downloaded yet.
        slot(5, -86_400).await;
        move_to(&state, weekly, "Weekly 2").await;
        assert_eq!(monitored(&db, weekly).await, (5..=12).collect::<Vec<_>>());
    }

    /// The episodes that are in one folder and not in the other are the
    /// ones a new folder decides again, as the mode reads it: Existing
    /// Episodes takes the ones that are there now, Missing Episodes
    /// leaves them. Every other row stands, the ones set by hand too.
    #[tokio::test]
    async fn set_folder_decides_again_only_the_episodes_the_folders_differ_in() {
        use crate::models::monitoring::MonitorMode;
        let db = in_memory_pool().await;
        let root = tempfile::tempdir().unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: root.path().to_string_lossy().into_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let folder = root.path().join("Where It Is");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Show - S01E02.mkv"), b"x").unwrap();

        let existing = seed_series(&db, 15, "On Disk").await;
        let missing = seed_series(&db, 16, "Not On Disk").await;
        for (id, mode) in [
            (existing, MonitorMode::Existing),
            (missing, MonitorMode::Missing),
        ] {
            sqlx::query("UPDATE series SET status = 'FINISHED', episodes = 4 WHERE id = ?")
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
            monitoring_service::apply_monitor_mode(&db, id, mode)
                .await
                .unwrap();
        }
        assert!(monitored(&db, existing).await.is_empty());
        assert_eq!(monitored(&db, missing).await, [1, 2, 3, 4]);
        // By hand: one on that Existing leaves off, one off that Missing
        // takes.
        crate::models::monitoring::set_episode_monitored(&db, existing, 4, true)
            .await
            .unwrap();
        crate::models::monitoring::set_episode_monitored(&db, missing, 3, false)
            .await
            .unwrap();

        move_to(&state, existing, "Where It Is").await;
        assert_eq!(monitored(&db, existing).await, [2, 4]);
        // One folder for one series: the other gets its own copy.
        let other = root.path().join("Where It Is Too");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("Show - S01E02.mkv"), b"x").unwrap();
        move_to(&state, missing, "Where It Is Too").await;
        assert_eq!(monitored(&db, missing).await, [1, 4]);
    }

    // ─── set_monitoring ──────────────────────────────────────

    #[tokio::test]
    async fn set_monitoring_accepts_all_mode_and_reports_summary() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 20, "Monitored Show").await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetMonitoringForm {
            series_id,
            monitor_mode: "all".to_string(),
            auto_grab: Some(false),
        };
        let resp = set_monitoring(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["monitor_mode"], "all");
    }

    #[tokio::test]
    async fn set_monitoring_htmx_sends_the_monitored_set_instead_of_a_refresh() {
        // The dropdown's HTMX request used to get `HX-Refresh: true`, a
        // leftover of the pre-HTMX `location.reload()`. It now gets the
        // same `ryokan-monitoring-changed` event the per-episode pill
        // sends, carrying every monitored episode so the page can set
        // each pill, the count, the bookmark button, and the dropdown
        // in place. The list is what the recompute wrote, so a mode of
        // `all` on a three-episode series lists 1..=3 and `none` lists
        // nothing.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 22, "Three Episodes").await;
        sqlx::query("UPDATE series SET episodes = 3 WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);

        let event = |resp: Response| -> serde_json::Value {
            assert!(
                resp.headers().get("hx-refresh").is_none(),
                "no full refresh for a series this size"
            );
            let raw = resp
                .headers()
                .get("HX-Trigger")
                .expect("HX-Trigger header")
                .to_str()
                .unwrap()
                .to_string();
            serde_json::from_str::<serde_json::Value>(&raw).unwrap()["ryokan-monitoring-changed"]
                .clone()
        };

        let resp = set_monitoring(
            State(state.clone()),
            axum_htmx::HxRequest(true),
            axum::Form(super::super::SetMonitoringForm {
                series_id,
                monitor_mode: "all".to_string(),
                auto_grab: Some(false),
            }),
        )
        .await
        .expect("HTMX call returns Ok");
        let ev = event(resp);
        assert_eq!(ev["monitor_mode"], "all");
        assert_eq!(ev["monitor_mode_manual_override"], true);
        assert_eq!(ev["monitored_count"], 3);
        assert_eq!(ev["total_count"], 3);
        assert_eq!(ev["all_monitored"], true);
        assert_eq!(ev["monitored_episodes"], serde_json::json!([1, 2, 3]));

        let resp = set_monitoring(
            State(state),
            axum_htmx::HxRequest(true),
            axum::Form(super::super::SetMonitoringForm {
                series_id,
                monitor_mode: "none".to_string(),
                auto_grab: Some(false),
            }),
        )
        .await
        .expect("HTMX call returns Ok");
        let ev = event(resp);
        assert_eq!(ev["monitored_count"], 0);
        assert_eq!(ev["all_monitored"], false);
        assert_eq!(ev["monitored_episodes"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn set_monitoring_accepts_none_mode_without_triggering_autosearch() {
        // `None` short-circuits the auto-grab branch regardless
        // of auto_grab flag. Pin the property — a refactor that
        // starts firing auto-search even on None would eat tokens
        // on transient monitoring flips.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 21, "Unmonitored").await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetMonitoringForm {
            series_id,
            monitor_mode: "none".to_string(),
            auto_grab: Some(true),
        };
        let resp = set_monitoring(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["monitor_mode"], "none");
        assert_eq!(body["monitored_count"], 0);
    }

    /// A misspelled mode was saved as Future Episodes, with the pin, and
    /// answered as a success.
    #[tokio::test]
    async fn set_monitoring_refuses_an_unknown_mode_and_writes_nothing() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1, "Show").await;
        sqlx::query("UPDATE series SET monitor_mode = 'all' WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        for mode in ["gibberish", ""] {
            let (status, message) = set_monitoring(
                State(state.clone()),
                axum_htmx::HxRequest(false),
                Form(SetMonitoringForm {
                    series_id,
                    monitor_mode: mode.into(),
                    auto_grab: None,
                }),
            )
            .await
            .expect_err("unknown mode");
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
            assert_eq!(message, "Unknown monitor mode.");
            let err = apply_monitor_mode(&db, series_id, mode).await.unwrap_err();
            assert_eq!(err, "Unknown monitor mode.", "the bulk dialog's write");
        }
        let stored: (String, bool) = sqlx::query_as(
            "SELECT monitor_mode, monitor_mode_manual_override FROM series WHERE id = ?",
        )
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(stored, ("all".to_string(), false));
    }

    #[tokio::test]
    async fn set_monitoring_sets_manual_override_on_explicit_mode() {
        // Any explicit-mode pick from the dropdown pins
        // monitor_mode_manual_override = 1 so the next sync tick
        // doesn't silently overwrite the user's choice.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 40, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::SetMonitoringForm {
            series_id,
            monitor_mode: "all".to_string(),
            auto_grab: None,
        };
        let resp = set_monitoring(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["monitor_mode"], "all");
        assert_eq!(body["monitor_mode_manual_override"], true);

        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        assert!(
            row.monitor_mode_manual_override,
            "explicit-mode pick must set the override flag"
        );
    }

    #[test]
    fn monitor_mode_sync_sentinel_is_what_the_pickers_post() {
        // The pickers render their rows from
        // `models::monitoring::picker_choices` and post a row's value;
        // the handler's branch keys off MONITOR_MODE_SYNC_SENTINEL.
        // Both come from one constant now. Pin its value, which old
        // tabs and API callers send, and that the picker list carries
        // it and every template that posts a mode takes its rows from
        // that list.
        assert_eq!(super::super::MONITOR_MODE_SYNC_SENTINEL, "sync");
        assert!(
            crate::models::monitoring::picker_choices(Some("AniList"))
                .iter()
                .any(|c| c.value == super::super::MONITOR_MODE_SYNC_SENTINEL)
        );
        let series_page = include_str!("../../../../templates/series.html");
        assert!(
            series_page.contains(r#""monitor_mode": "{{ c.value }}""#),
            "templates/series.html must post the picker row's own value"
        );
        let dialog_rows =
            include_str!("../../../../templates/partials/library/monitor_options.html");
        assert!(dialog_rows.contains(r#"data-mode="{{ c.value }}""#));
        for page in [
            include_str!("../../../../templates/add.html"),
            include_str!("../../../../templates/index.html"),
        ] {
            assert!(page.contains(r#"{% include "partials/library/monitor_options.html" %}"#));
        }
    }

    #[tokio::test]
    async fn set_monitoring_sync_sentinel_clears_manual_override() {
        // The "sync" sentinel from the dropdown's "Sync from
        // AL/MAL" option clears the override flag without touching
        // monitor_mode — next sync tick computes the right mode
        // from the user's current AL/MAL status. Pre-condition the
        // series with the override on so we can assert the clear.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 50, "Show").await;
        sqlx::query(
            "UPDATE series SET monitor_mode = 'all', monitor_mode_manual_override = 1 WHERE id = ?",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::SetMonitoringForm {
            series_id,
            monitor_mode: "sync".to_string(),
            auto_grab: None,
        };
        let resp = set_monitoring(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["monitor_mode_manual_override"], false);

        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        assert!(
            !row.monitor_mode_manual_override,
            "the sync sentinel must clear the override flag"
        );
        // monitor_mode itself stays at "all" — the next sync tick
        // is responsible for replacing it with the AL-derived
        // value. Don't assert on the recomputed mode here since
        // the test setup didn't change it.
        assert_eq!(row.monitor_mode, "all");
    }

    // ─── apply_monitor_choice (the pickers' shared write) ────

    #[tokio::test]
    async fn the_sync_choice_on_a_new_series_starts_unmonitored_and_unpinned() {
        // Add New with "Sync from AL/MAL": until the list has
        // answered, the series is in the mode of one that is not on
        // the list, and not the airing-status default nobody chose.
        // The row is left unpinned so the sync may write its mode.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 60, "Fresh").await;
        sqlx::query("UPDATE series SET episodes = 12, status = 'FINISHED' WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);

        let outcome = apply_monitor_choice(&state, series_id, "sync", ChoiceOrigin::NewSeries)
            .await
            .expect("choice applies");
        assert!(!outcome.manual_override);
        assert_eq!(outcome.summary.monitored_count, 0);
        assert_eq!(outcome.summary.total_count, 12);
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        assert_eq!(row.monitor_mode, "none");
        assert!(!row.monitor_mode_manual_override);
    }

    #[tokio::test]
    async fn the_sync_choice_on_a_tracked_series_keeps_its_mode() {
        // The same choice from the series menu or the bulk dialog:
        // the mode in force stays until the list says otherwise.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 61, "Tracked").await;
        sqlx::query(
            "UPDATE series SET monitor_mode = 'missing', monitor_mode_manual_override = 1 WHERE id = ?",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
        let state = build_test_app_state(db.clone(), None);

        let outcome = apply_monitor_choice(
            &state,
            series_id,
            "sync",
            ChoiceOrigin::Change { auto_grab: false },
        )
        .await
        .expect("choice applies");
        assert!(!outcome.manual_override);
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        assert_eq!(row.monitor_mode, "missing");
        assert!(!row.monitor_mode_manual_override);
    }

    #[tokio::test]
    async fn future_seasons_is_pinned_and_monitors_no_episode() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 62, "Season 1").await;
        sqlx::query("UPDATE series SET episodes = 12, status = 'RELEASING' WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);

        for origin in [
            ChoiceOrigin::NewSeries,
            ChoiceOrigin::Change { auto_grab: false },
        ] {
            let outcome = apply_monitor_choice(&state, series_id, "future_seasons", origin)
                .await
                .expect("choice applies");
            assert!(outcome.manual_override);
            assert_eq!(outcome.summary.mode, monitoring::MonitorMode::FutureSeasons);
            assert_eq!(outcome.summary.monitored_count, 0, "{origin:?}");
            assert_eq!(outcome.summary.total_count, 12);
        }
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        assert_eq!(row.monitor_mode, "future_seasons");
        assert!(row.monitor_mode_manual_override);
        // The series page and the API name it.
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::SetMonitoringForm {
            series_id,
            monitor_mode: "future_seasons".to_string(),
            auto_grab: None,
        };
        let resp = set_monitoring(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["monitor_mode"], "future_seasons");
        assert_eq!(body["monitor_mode_label"], "Future Seasons");
        assert_eq!(body["monitored_episodes"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn a_choice_for_a_series_that_is_gone_is_an_error() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        for choice in ["all", "sync", "future_seasons"] {
            let res = apply_monitor_choice(
                &state,
                4242,
                choice,
                ChoiceOrigin::Change { auto_grab: false },
            )
            .await;
            assert!(res.is_err(), "{choice}");
        }
    }

    // ─── refresh_series ──────────────────────────────────────

    #[tokio::test]
    async fn refresh_series_answers_404_for_a_series_that_is_not_there() {
        // The toolbar button posts the page's library id. A page left
        // open after the series was removed elsewhere must get a clear
        // answer, and must not reach the metadata providers: with no
        // row there is nothing to ask them about. (The fetch itself is
        // `metadata_sync`'s, covered by tests/metadata_sync_e2e.rs.)
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let err = refresh_series(State(state), Form(RefreshSeriesForm { series_id: 4242 }))
            .await
            .expect_err("no such series");
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        assert_eq!(err.1, "Series not found");
    }

    // ─── set_episode_monitoring ──────────────────────────────

    #[tokio::test]
    async fn set_episode_monitoring_htmx_reports_the_series_totals() {
        // The episode bookmark swaps only itself, so the handler tells the
        // page the series' new count and whether every episode is still
        // monitored through `HX-Trigger`, and the note beside the
        // Monitoring dropdown plus the Monitor-all button follow
        // without a reload. Read back, not recomputed: a recompute
        // would re-apply the mode and undo the toggle.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 601, "Toggle Totals").await;
        crate::models::monitoring::replace_series_states(
            &db,
            series_id,
            &(1..=3)
                .map(|n| crate::models::monitoring::EpisodeMonitorState {
                    episode_number: n,
                    monitored: true,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .expect("seed states");
        let state = build_test_app_state(db.clone(), None);

        let resp = set_episode_monitoring(
            State(state),
            HxRequest(true),
            Form(SetEpisodeMonitoringForm {
                series_id,
                episode_number: 2,
                monitored: false,
            }),
        )
        .await
        .expect("toggle");
        assert_eq!(resp.status(), StatusCode::OK);
        let trigger = resp
            .headers()
            .get("HX-Trigger")
            .expect("HX-Trigger header")
            .to_str()
            .unwrap()
            .to_string();
        let v: serde_json::Value = serde_json::from_str(&trigger).unwrap();
        let ev = &v["ryokan-monitoring-changed"];
        assert_eq!(ev["monitored_count"], 2);
        assert_eq!(ev["total_count"], 3);
        assert_eq!(ev["all_monitored"], false);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("ep-mon-no"),
            "swapped pill shows the new state: {body}"
        );
    }

    #[tokio::test]
    async fn set_episode_monitoring_flips_monitored_flag() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 30, "Show").await;
        let state = build_test_app_state(db, None);
        for monitored in [true, false, true] {
            let form = super::super::SetEpisodeMonitoringForm {
                series_id,
                episode_number: 5,
                monitored,
            };
            let response =
                set_episode_monitoring(State(state.clone()), HxRequest(false), Form(form))
                    .await
                    .expect("set_episode_monitoring");
            let body: serde_json::Value = response_json(response).await;
            assert_eq!(body["monitored"], monitored);
            assert_eq!(body["episode_number"], 5);
        }
    }

    /// HTMX migration (issue #129) — when the request carries
    /// `HX-Request: true`, the handler returns the rendered button
    /// HTML instead of the JSON envelope. The button's class reflects
    /// the NEW state, and the page's click listener sends the opposite
    /// of it, so the next click toggles in the opposite direction. The
    /// button carries no hx-* attributes: htmx set up each of One
    /// Piece's 1,180 bookmarks on its own.
    #[tokio::test]
    async fn set_episode_monitoring_returns_button_html_for_htmx_request() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 31, "Show").await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetEpisodeMonitoringForm {
            series_id,
            episode_number: 7,
            monitored: true,
        };
        let response = set_episode_monitoring(State(state.clone()), HxRequest(true), Form(form))
            .await
            .expect("set_episode_monitoring");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let html = std::str::from_utf8(&body).expect("utf8");
        // Class reflects the NEW state.
        assert!(
            html.contains("ep-mon-yes"),
            "monitored=true response must render the yes-state class; got: {html}"
        );
        assert!(
            !html.contains("ep-mon-no"),
            "monitored=true response must NOT render the no-state class; got: {html}"
        );
        assert!(html.contains(r#"aria-pressed="true""#), "got: {html}");
        assert!(
            !html.contains("hx-"),
            "the listener sends the click; the button carries no hx-* attribute: {html}"
        );
    }

    // ─── set_allow_upgrades ──────────────────────────────────

    #[tokio::test]
    async fn set_allow_upgrades_persists_flag() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 40, "Show").await;
        let state = build_test_app_state(db.clone(), None);

        // Flip off.
        let resp = set_allow_upgrades(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetAllowUpgradesForm {
                series_id,
                allow: false,
            }),
        )
        .await
        .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["allow_upgrades"], false);
        let stored: i64 = sqlx::query_scalar("SELECT allow_upgrades FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(stored, 0, "allow=false must persist as 0");

        // Flip back on.
        let resp = set_allow_upgrades(
            State(state),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetAllowUpgradesForm {
                series_id,
                allow: true,
            }),
        )
        .await
        .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["allow_upgrades"], true);
    }

    // ─── set_allow_pt_upgrades (#28) ─────────────────────

    #[tokio::test]
    async fn set_allow_pt_upgrades_persists_flag_and_defaults_off() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 41, "Show").await;
        let state = build_test_app_state(db.clone(), None);

        // Default state — series.allow_pt_upgrades should be 0
        // even though we haven't called the toggle yet. Pin the
        // default-off invariant so a future migration that
        // changes the column default to 1 has to be deliberate.
        let stored: i64 = sqlx::query_scalar("SELECT allow_pt_upgrades FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(stored, 0, "PT upgrade opt-in must default OFF");

        // Flip on.
        let resp = set_allow_pt_upgrades(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetAllowPtUpgradesForm {
                series_id,
                allow: true,
            }),
        )
        .await
        .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["allow_pt_upgrades"], true);
        let stored: i64 = sqlx::query_scalar("SELECT allow_pt_upgrades FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(stored, 1);

        // Flip off.
        let resp = set_allow_pt_upgrades(
            State(state),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetAllowPtUpgradesForm {
                series_id,
                allow: false,
            }),
        )
        .await
        .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["allow_pt_upgrades"], false);
        let stored: i64 = sqlx::query_scalar("SELECT allow_pt_upgrades FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(stored, 0);
    }

    #[tokio::test]
    async fn set_allow_pt_upgrades_independent_of_allow_upgrades() {
        // The two flags are orthogonal — flipping one shouldn't
        // affect the other. Pin the invariant since both columns
        // live on the same row and a stray UPDATE on the wrong
        // column would silently ride out under simpler tests.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 42, "Show").await;
        let state = build_test_app_state(db.clone(), None);

        // allow_upgrades on, allow_pt_upgrades on.
        set_allow_upgrades(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetAllowUpgradesForm {
                series_id,
                allow: true,
            }),
        )
        .await
        .expect("set_allow_upgrades returns Ok");
        set_allow_pt_upgrades(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetAllowPtUpgradesForm {
                series_id,
                allow: true,
            }),
        )
        .await
        .expect("set_allow_pt_upgrades returns Ok");
        // Now flip allow_upgrades off; allow_pt_upgrades must
        // stay on.
        set_allow_upgrades(
            State(state),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetAllowUpgradesForm {
                series_id,
                allow: false,
            }),
        )
        .await
        .expect("set_allow_upgrades returns Ok");
        let row: (i64, i64) =
            sqlx::query_as("SELECT allow_upgrades, allow_pt_upgrades FROM series WHERE id = ?")
                .bind(series_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(row, (0, 1), "allow_pt_upgrades must persist independently");
    }

    // ─── set_search_overrides ────────────────────────────────

    #[tokio::test]
    async fn set_search_overrides_persists_tokens_and_uploader() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 50, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::SetSearchOverridesForm {
            series_id,
            custom_query_tokens: "  1080p BD  ".to_string(),
            restrict_to_uploader: "TrustedUser".to_string(),

            alternate_titles: String::new(),
            only_groups: None,
            episode_numbering: None,
            upgrades: None,
            allow_upgrades: None,
            allow_pt_upgrades: None,
        };
        let resp =
            set_search_overrides(State(state), axum_htmx::HxRequest(false), axum::Form(form))
                .await
                .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        // Response trims whitespace for display.
        assert_eq!(body["custom_query_tokens"], "1080p BD");
        assert_eq!(body["restrict_to_uploader"], "TrustedUser");
        // DB row should carry the stored values.
        let (tokens, uploader): (String, String) = sqlx::query_as(
            "SELECT custom_query_tokens, restrict_to_uploader FROM series WHERE id = ?",
        )
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(tokens.contains("1080p"));
        assert_eq!(uploader, "TrustedUser");
    }

    /// The Edit dialog's two upgrade boxes are saved with its form. An
    /// unticked box posts nothing, so the `upgrades` marker is what says
    /// they were there: with it a missing box is "off", and without it
    /// (a caller that does not know the boxes) both flags are left alone.
    #[tokio::test]
    async fn set_search_overrides_saves_the_upgrade_boxes_with_the_form() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 54, "Show").await;
        let flags = || async {
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT allow_upgrades, allow_pt_upgrades FROM series WHERE id = ?",
            )
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap()
        };
        let save = |upgrades: bool, allow: bool, allow_pt: bool| {
            let on = |ticked: bool| ticked.then(|| "on".to_string());
            let form = super::super::SetSearchOverridesForm {
                series_id,
                custom_query_tokens: String::new(),
                restrict_to_uploader: String::new(),
                alternate_titles: String::new(),
                only_groups: None,
                episode_numbering: None,
                upgrades: upgrades.then(|| "1".to_string()),
                allow_upgrades: on(allow),
                allow_pt_upgrades: on(allow_pt),
            };
            let state = build_test_app_state(db.clone(), None);
            async move {
                set_search_overrides(State(state), axum_htmx::HxRequest(true), axum::Form(form))
                    .await
                    .expect("the save answers")
            }
        };
        let (before, before_pt) = flags().await;

        // Both ticked.
        save(true, true, true).await;
        assert_eq!(flags().await, (1, 1));

        // One unticked: its field is absent, and that is "off".
        save(true, true, false).await;
        assert_eq!(flags().await, (1, 0));
        save(true, false, false).await;
        assert_eq!(flags().await, (0, 0));

        // No marker: the boxes were not in the form, whatever else was.
        save(true, !(before == 1), !(before_pt == 1)).await;
        let set = flags().await;
        save(false, false, false).await;
        assert_eq!(flags().await, set, "a post without the marker leaves both");
        save(false, true, true).await;
        assert_eq!(flags().await, set, "even one that names the boxes");
    }

    /// #330: "Only grab from groups" saves trimmed with repeats dropped,
    /// reaches the row the search and RSS read, survives a post that
    /// leaves the field out, and clears on blank.
    #[tokio::test]
    async fn set_search_overrides_saves_the_group_filter() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 53, "Show").await;
        let save = |only_groups: Option<&str>| super::super::SetSearchOverridesForm {
            series_id,
            custom_query_tokens: String::new(),
            restrict_to_uploader: String::new(),
            alternate_titles: String::new(),
            only_groups: only_groups.map(str::to_string),
            episode_numbering: None,
            upgrades: None,
            allow_upgrades: None,
            allow_pt_upgrades: None,
        };
        let stored = || async {
            crate::models::series::get_by_id(&db, series_id)
                .await
                .unwrap()
                .unwrap()
                .only_groups
        };
        let state = build_test_app_state(db.clone(), None);
        let resp = set_search_overrides(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(save(Some(" Judas ,, MTBB, judas "))),
        )
        .await
        .expect("non-HTMX call returns Ok");
        assert_eq!(response_json(resp).await["only_groups"], "Judas, MTBB");
        assert_eq!(stored().await, "Judas, MTBB");

        // A post without the field (a tab from before the field existed,
        // a script setting tokens only) leaves the list alone.
        let resp = set_search_overrides(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(save(None)),
        )
        .await
        .expect("non-HTMX call returns Ok");
        assert_eq!(response_json(resp).await["only_groups"], "Judas, MTBB");
        assert_eq!(stored().await, "Judas, MTBB", "absent is not blank");

        set_search_overrides(
            State(state),
            axum_htmx::HxRequest(false),
            axum::Form(save(Some("  "))),
        )
        .await
        .expect("non-HTMX call returns Ok");
        assert_eq!(stored().await, "", "blank clears back to the global filter");
    }

    /// #303: the Episode numbering select saves with the other overrides,
    /// an unknown value saves as automatic, and a form without the field
    /// leaves the stored choice alone.
    #[tokio::test]
    async fn set_search_overrides_saves_the_episode_numbering() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 52, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        crate::services::interactive_search_cache::insert(
            &state.interactive_search_cache,
            crate::services::interactive_search_cache::Key::Episode(series_id, 6),
            Vec::new(),
        );
        let save = |numbering: Option<&str>| super::super::SetSearchOverridesForm {
            series_id,
            custom_query_tokens: String::new(),
            restrict_to_uploader: String::new(),
            alternate_titles: String::new(),
            only_groups: None,
            episode_numbering: numbering.map(str::to_string),
            upgrades: None,
            allow_upgrades: None,
            allow_pt_upgrades: None,
        };
        let stored = || async {
            sqlx::query_scalar::<_, String>("SELECT episode_numbering FROM series WHERE id = ?")
                .bind(series_id)
                .fetch_one(&db)
                .await
                .unwrap()
        };

        let resp = set_search_overrides(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(save(Some("absolute"))),
        )
        .await
        .expect("saved");
        assert_eq!(response_json(resp).await["episode_numbering"], "absolute");
        assert_eq!(stored().await, "absolute");
        // The series' cached interactive results are dropped.
        assert!(
            crate::services::interactive_search_cache::get(
                &state.interactive_search_cache,
                crate::services::interactive_search_cache::Key::Episode(series_id, 6),
            )
            .is_none()
        );

        // An HTMX save re-sends the hint out of band, for the saved choice.
        let resp = set_search_overrides(
            State(state.clone()),
            axum_htmx::HxRequest(true),
            axum::Form(save(Some("anilist"))),
        )
        .await
        .expect("saved");
        let body = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            body.contains(r#"id="series-episode-numbering-hint" hx-swap-oob="true""#),
            "{body}"
        );
        assert_eq!(stored().await, "anilist");
        let _ = set_search_overrides(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(save(Some("absolute"))),
        )
        .await
        .expect("saved");
        let _ = set_search_overrides(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(save(None)),
        )
        .await
        .expect("saved");
        assert_eq!(stored().await, "absolute", "absent field keeps the choice");

        let _ = set_search_overrides(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(save(Some("tvdb"))),
        )
        .await
        .expect("saved");
        assert_eq!(stored().await, "", "unknown saves as automatic");
    }

    #[tokio::test]
    async fn set_search_overrides_clears_on_empty_strings() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 51, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        // Set a value.
        let _ = set_search_overrides(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetSearchOverridesForm {
                series_id,
                custom_query_tokens: "initial".to_string(),
                restrict_to_uploader: "User".to_string(),

                alternate_titles: String::new(),
                only_groups: None,
                episode_numbering: None,
                upgrades: None,
                allow_upgrades: None,
                allow_pt_upgrades: None,
            }),
        )
        .await
        .expect("seed call returns Ok");
        // Clear with empty strings — per the form docstring, empty
        // resets to global defaults.
        let resp = set_search_overrides(
            State(state),
            axum_htmx::HxRequest(false),
            axum::Form(super::super::SetSearchOverridesForm {
                series_id,
                custom_query_tokens: String::new(),
                restrict_to_uploader: String::new(),

                alternate_titles: String::new(),
                only_groups: None,
                episode_numbering: None,
                upgrades: None,
                allow_upgrades: None,
                allow_pt_upgrades: None,
            }),
        )
        .await
        .expect("clear call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["custom_query_tokens"], "");
        assert_eq!(body["restrict_to_uploader"], "");
    }

    /// Issue #166: HxRequest=true returns the rendered save-status
    /// pill, not JSON. The pill contains the "Saved" text so the
    /// inline-swap target replaces in place. Mutation-tested by
    /// hand: temporarily inverting the `ok` branch in the partial
    /// flips the assertion below to fail with a clear "expected
    /// 'Saved'" diagnostic.
    #[tokio::test]
    async fn set_search_overrides_htmx_returns_status_pill_partial() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 52, "Show").await;
        let state = build_test_app_state(db, None);
        let resp = set_search_overrides(
            State(state),
            axum_htmx::HxRequest(true),
            axum::Form(super::super::SetSearchOverridesForm {
                series_id,
                custom_query_tokens: "bd 1080p".to_string(),
                restrict_to_uploader: String::new(),

                alternate_titles: String::new(),
                only_groups: None,
                episode_numbering: None,
                upgrades: None,
                allow_upgrades: None,
                allow_pt_upgrades: None,
            }),
        )
        .await
        .expect("HTMX call returns Ok");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let html = String::from_utf8(bytes.to_vec()).expect("body is utf-8");
        assert!(
            html.contains("save-status-pill-ok"),
            "HxRequest=true must render the success pill class; got:\n{html}"
        );
        assert!(
            html.contains("Saved"),
            "success pill must contain the 'Saved' label; got:\n{html}"
        );
    }

    // ─── set_manual_override ─────────────────────────────────

    fn override_form(series_id: i64, episode_number: i32) -> super::super::SetManualOverrideForm {
        super::super::SetManualOverrideForm {
            series_id,
            episode_number,
            source: "BluRay".to_string(),
            resolution: "1080".to_string(),
            is_remux: false,
            is_bdmv: false,
            web_kind: String::new(),
        }
    }

    async fn tag_state(db: &sqlx::SqlitePool, series_id: i64, episode: i32) -> Option<String> {
        sqlx::query_scalar(
            "SELECT state FROM episode_quality_tags WHERE series_id = ? AND episode_number = ?",
        )
        .bind(series_id)
        .bind(episode)
        .fetch_optional(db)
        .await
        .expect("read tag row")
    }

    /// f24: Override tag, then Apply, on a Missing episode wrote a
    /// `completed` row, so an episode with no file read as downloaded
    /// on the series page, the library card and Wanted.
    #[tokio::test]
    async fn set_manual_override_refuses_an_episode_with_nothing_to_tag() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 64, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let err = set_manual_override(
            State(state),
            axum_htmx::HxRequest(false),
            axum::Form(override_form(series_id, 9)),
        )
        .await
        .expect_err("nothing to tag");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(err.1.contains("Episode 9"), "names the episode: {}", err.1);
        assert_eq!(
            tag_state(&db, series_id, 9).await,
            None,
            "no row is written"
        );
    }

    /// A file the classifier never saw has no row yet and is still
    /// tagged: the file is what the override describes.
    #[tokio::test]
    async fn set_manual_override_tags_a_file_that_has_no_row() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 65, "Show").await;
        let season = tmp.path().join("Show").join("Season 01");
        std::fs::create_dir_all(&season).expect("season folder");
        std::fs::write(season.join("Show - S01E04.mkv"), b"x").expect("episode file");
        let cfg = crate::models::config::Config {
            media_root: tmp.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        crate::models::config::save_config(&db, &cfg)
            .await
            .expect("save config");
        let state = build_test_app_state(db.clone(), None);

        set_manual_override(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::Form(override_form(series_id, 4)),
        )
        .await
        .expect("a file on disk is tagged");
        assert_eq!(
            tag_state(&db, series_id, 4).await.as_deref(),
            Some("completed")
        );

        // Its neighbor has no file.
        let err = set_manual_override(
            State(state),
            axum_htmx::HxRequest(false),
            axum::Form(override_form(series_id, 5)),
        )
        .await
        .expect_err("episode 5 has no file");
        assert_eq!(err.0, StatusCode::CONFLICT);
    }

    /// A download under way has a row, and can be pinned before it lands.
    #[tokio::test]
    async fn set_manual_override_pins_a_row_that_exists_and_keeps_its_state() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 66, "Show").await;
        sqlx::query(
            "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state)
             VALUES (?, 2, 'WEB-1080p', 'grabbed')",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .expect("seed tag");
        let state = build_test_app_state(db.clone(), None);
        set_manual_override(
            State(state),
            axum_htmx::HxRequest(false),
            axum::Form(override_form(series_id, 2)),
        )
        .await
        .expect("a row that exists is pinned");
        assert_eq!(
            tag_state(&db, series_id, 2).await.as_deref(),
            Some("grabbed")
        );
        let pinned: i64 = sqlx::query_scalar(
            "SELECT manual_override FROM episode_quality_tags WHERE series_id = ? AND episode_number = 2",
        )
        .bind(series_id)
        .fetch_one(&db)
        .await
        .expect("read pin");
        assert_eq!(pinned, 1);
    }

    /// The Needs Review page's bulk Apply goes through the same rule,
    /// one item at a time.
    #[tokio::test]
    async fn bulk_manual_override_refuses_only_the_item_with_nothing_to_tag() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 67, "Show").await;
        sqlx::query(
            "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state)
             VALUES (?, 1, 'WEB-1080p', 'completed')",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .expect("seed tag");
        let state = build_test_app_state(db.clone(), None);
        let body = ok_json(
            bulk_manual_override(
                State(state),
                AxumJson(super::super::BulkManualOverrideForm {
                    items: vec![override_form(series_id, 1), override_form(series_id, 7)],
                }),
            )
            .await,
        )
        .await;
        assert_eq!(body["applied"], 1);
        assert_eq!(body["failed"][0]["episode_number"], 7);
        assert_eq!(tag_state(&db, series_id, 7).await, None);
    }

    #[tokio::test]
    async fn set_manual_override_accepts_valid_source_and_resolution() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 60, "Show").await;
        sqlx::query(
            "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state)
             VALUES (?, 3, 'WEB-1080p', 'completed')",
        )
        .bind(series_id)
        .execute(&db)
        .await
        .expect("seed tag");
        let state = build_test_app_state(db, None);
        let form = super::super::SetManualOverrideForm {
            series_id,
            episode_number: 3,
            source: "BluRay".to_string(),
            resolution: "1080".to_string(),
            is_remux: true,
            is_bdmv: false,
            web_kind: String::new(),
        };
        let resp = set_manual_override(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["source"], "BluRay");
        assert_eq!(body["resolution"], "1080p");
        assert_eq!(body["is_remux"], true);
    }

    #[tokio::test]
    async fn set_manual_override_rejects_invalid_source() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 61, "Show").await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetManualOverrideForm {
            series_id,
            episode_number: 3,
            source: "DefinitelyNotASource".to_string(),
            resolution: "1080".to_string(),
            is_remux: false,
            is_bdmv: false,
            web_kind: String::new(),
        };
        let err = set_manual_override(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect_err("invalid source should 400");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(
            err.1.contains("source"),
            "error should name the source field: {}",
            err.1
        );
    }

    #[tokio::test]
    async fn set_manual_override_rejects_invalid_resolution() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 62, "Show").await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetManualOverrideForm {
            series_id,
            episode_number: 3,
            source: "BluRay".to_string(),
            resolution: "99999".to_string(),
            is_remux: false,
            is_bdmv: false,
            web_kind: String::new(),
        };
        let err = set_manual_override(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect_err("invalid resolution should 400");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn set_manual_override_empty_source_clears_and_skips_validation() {
        // Empty `source` is the "clear override" path — it
        // should NOT run through Source::from_str validation.
        // The resolution can be anything, the web_kind can be
        // anything; it all resets.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 63, "Show").await;
        let state = build_test_app_state(db, None);
        let form = super::super::SetManualOverrideForm {
            series_id,
            episode_number: 3,
            source: String::new(),
            resolution: "garbage".to_string(),
            is_remux: false,
            is_bdmv: false,
            web_kind: "garbage".to_string(),
        };
        let resp = set_manual_override(State(state), axum_htmx::HxRequest(false), axum::Form(form))
            .await
            .expect("non-HTMX call returns Ok");
        let body = response_json(resp).await;
        assert_eq!(body["source"], "");
        assert_eq!(body["resolution"], "");
    }

    // ─── remove_series (no-client path) ──────────────────────

    #[tokio::test]
    async fn remove_series_with_delete_files_false_drops_row_without_client() {
        // `delete_files = false` is the API path the Sonarr shim
        // takes: drop the DB tracking row only, leave torrents +
        // media alone. That path doesn't need a download client
        // wired up; a `None` client shouldn't interfere.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 70, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(false),
            add_exclusion: None,
        };
        let result = remove_series(State(state), AxumJson(form)).await;
        assert!(result.is_ok(), "expected Ok, got {result:?}");
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(remaining, 0, "series row must be deleted");
    }

    #[tokio::test]
    async fn remove_series_on_missing_id_is_idempotent() {
        // Deleting a non-existent series is a no-op — the handler
        // short-circuits the "lookup returns None" branch and the
        // DB delete is harmless.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let form = super::super::RemoveSeriesForm {
            id: 99_999,
            delete_files: Some(false),
            add_exclusion: None,
        };
        let result = remove_series(State(state), AxumJson(form)).await;
        assert!(result.is_ok(), "missing id must still return Ok");
    }
}

// ─── library_contains ─────────────────────────────────────────
mod library_contains_route {
    use super::super::*;
    use crate::models::api_key;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get;
    use axum::{Router, middleware};
    use tower::ServiceExt;

    /// A row with both ids, or (`anilist_id` at or below 0) the row the
    /// Add New page makes from a MyAnimeList result.
    async fn seed(db: &sqlx::SqlitePool, anilist_id: i64, mal_id: i64, title: &str) -> i64 {
        let id = seed_series(db, anilist_id, title).await;
        sqlx::query("UPDATE series SET mal_id = ? WHERE id = ?")
            .bind(mal_id)
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        id
    }

    async fn ask(
        state: &AppState,
        anilist_id: Option<i64>,
        mal_id: Option<i64>,
    ) -> Result<LibraryContains, StatusCode> {
        library_contains(
            State(state.clone()),
            Query(LibraryContainsQuery { anilist_id, mal_id }),
        )
        .await
        .map(|Json(answer)| answer)
        .map_err(|(status, _)| status)
    }

    #[tokio::test]
    async fn answers_by_anilist_id_for_a_series_that_is_there_and_one_that_is_not() {
        let db = in_memory_pool().await;
        let id = seed(&db, 154587, 52991, "Sousou no Frieren").await;
        let state = build_test_app_state(db, None);

        let hit = ask(&state, Some(154587), None).await.unwrap();
        assert!(hit.in_library);
        assert_eq!(hit.id, Some(id));
        assert_eq!(hit.anilist_id, Some(154587));
        assert_eq!(hit.mal_id, Some(52991));
        assert_eq!(hit.title.as_deref(), Some("Sousou no Frieren"));

        let miss = ask(&state, Some(21), None).await.unwrap();
        assert!(!miss.in_library);
        assert_eq!(miss.id, None);
        assert_eq!(miss.anilist_id, Some(21), "the id that was asked about");
        assert_eq!(miss.mal_id, None);
        assert_eq!(miss.title, None);
    }

    #[tokio::test]
    async fn answers_by_mal_id_for_an_anilist_series_and_for_a_mal_only_one() {
        let db = in_memory_pool().await;
        let frieren = seed(&db, 154587, 52991, "Sousou no Frieren").await;
        let mal_only = seed(&db, -31886, 31886, "Dropout").await;
        let state = build_test_app_state(db, None);

        let hit = ask(&state, None, Some(52991)).await.unwrap();
        assert_eq!(hit.id, Some(frieren));
        assert_eq!(hit.anilist_id, Some(154587));

        let hit = ask(&state, None, Some(31886)).await.unwrap();
        assert!(hit.in_library);
        assert_eq!(hit.id, Some(mal_only));
        assert_eq!(
            hit.anilist_id, None,
            "the stored -mal_id is Ryokan's own, not an AniList id"
        );
        assert_eq!(hit.mal_id, Some(31886));

        let miss = ask(&state, None, Some(1)).await.unwrap();
        assert!(!miss.in_library);
        assert_eq!(miss.mal_id, Some(1));
        assert_eq!(miss.anilist_id, None);
    }

    /// With both ids the answer is the one an add would act on
    /// (`series::upsert`): the AniList id decides, and the MAL id finds
    /// only the same series held under MyAnimeList alone. Another
    /// AniList entry of that MAL id is a different series (#292).
    #[tokio::test]
    async fn both_ids_answer_what_an_add_would_find() {
        let db = in_memory_pool().await;
        let mal_only = seed(&db, -31886, 31886, "Dropout").await;
        seed(&db, 170101, 61469, "Steel Ball Run 1st STAGE").await;
        let state = build_test_app_state(db, None);

        let promoted = ask(&state, Some(21701), Some(31886)).await.unwrap();
        assert!(promoted.in_library, "an add would promote this row");
        assert_eq!(promoted.id, Some(mal_only));

        let sibling = ask(&state, Some(170102), Some(61469)).await.unwrap();
        assert!(
            !sibling.in_library,
            "the other part of a split MAL entry is not this series"
        );
        assert_eq!(sibling.anilist_id, Some(170102));
        assert_eq!(sibling.mal_id, Some(61469));

        let own = ask(&state, Some(170101), Some(61469)).await.unwrap();
        assert!(own.in_library);
    }

    #[tokio::test]
    async fn an_id_is_needed_and_has_to_be_above_zero() {
        let db = in_memory_pool().await;
        seed(&db, -31886, 31886, "Dropout").await;
        let state = build_test_app_state(db, None);
        assert_eq!(
            ask(&state, None, None).await.unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        for (anilist_id, mal_id) in [
            (Some(0), None),
            (None, Some(0)),
            (Some(154587), Some(-1)),
            // The stored sentinel is not an id anyone may ask by.
            (Some(-31886), None),
        ] {
            assert_eq!(
                ask(&state, anilist_id, mal_id).await.unwrap_err(),
                StatusCode::BAD_REQUEST,
                "{anilist_id:?} {mal_id:?}"
            );
        }
    }

    /// The request a script sends, through the auth layer the route
    /// sits behind: no cookie, the key in the query beside the id.
    /// Both outcomes are a 200 with the answer in the body.
    #[tokio::test]
    async fn a_script_asks_with_its_key_beside_the_id() {
        let db = in_memory_pool().await;
        seed(&db, 154587, 52991, "Sousou no Frieren").await;
        let (_, key) = api_key::create(&db, "script", &["library:read".to_string()])
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        let app = Router::new()
            .route("/api/library/contains", get(library_contains))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                crate::handlers::auth::require_auth,
            ))
            .with_state(state);
        let ask = |query: String| {
            let app = app.clone();
            async move {
                let res = app
                    .oneshot(
                        Request::builder()
                            .uri(format!("/api/library/contains?{query}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = res.status();
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };

        let (status, body) = ask(format!("anilist_id=154587&apikey={key}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["in_library"], true);
        assert_eq!(json["title"], "Sousou no Frieren");
        assert_eq!(json["mal_id"], 52991);

        let (status, body) = ask(format!("apikey={key}&mal_id=52991")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["in_library"], true);
        assert_eq!(json["anilist_id"], 154587);

        let (status, body) = ask(format!("apikey={key}&anilist_id=21")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["in_library"], false);
        assert_eq!(json["id"], serde_json::Value::Null);

        let (status, _) = ask(format!("apikey={key}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "no id to look for");
        let (status, _) = ask(format!("anilist_id=frieren&apikey={key}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

// ─── The two bodies of POST /api/library/add ──────────────────
mod add_body {
    use super::super::*;
    use crate::test_support::{build_test_app_state, count_series, in_memory_pool};

    fn form(body: serde_json::Value) -> AddSeriesForm {
        serde_json::from_value(body).expect("an add body")
    }

    fn details() -> serde_json::Value {
        serde_json::json!({
            "anilist_id": 154587,
            "mal_id": 52991,
            "title": "Sousou no Frieren",
            "title_romaji": "Sousou no Frieren",
            "title_english": "Frieren: Beyond Journey's End",
            "title_native": "葬送のフリーレン",
            "cover_url": "https://example/cover.jpg",
            "format": "TV",
            "status": "FINISHED",
            "episodes": 28,
            "season_year": 2023,
        })
    }

    #[test]
    fn an_id_alone_is_a_lookup() {
        for (body, expected) in [
            (
                serde_json::json!({ "anilist_id": 154587 }),
                (Some(154587), None),
            ),
            (serde_json::json!({ "mal_id": 52991 }), (None, Some(52991))),
            (
                serde_json::json!({ "anilist_id": 154587, "mal_id": 52991, "monitor_mode": "all" }),
                (Some(154587), Some(52991)),
            ),
            // Nothing at all is still "by id"; the lookup refuses it.
            (serde_json::json!({}), (None, None)),
        ] {
            let form = form(body);
            match form.body() {
                Ok(AddBody::ById { anilist_id, mal_id }) => {
                    assert_eq!((anilist_id, mal_id), expected)
                }
                _ => panic!("expected a lookup for {expected:?}"),
            }
        }
    }

    /// What the Add New page sends is stored as sent, the id it uses
    /// for a MyAnimeList result included.
    #[test]
    fn the_full_details_are_used_as_sent() {
        let form = form(details());
        let Ok(AddBody::Details(core)) = form.body() else {
            panic!("expected the details");
        };
        assert_eq!(core.anilist_id, 154587);
        assert_eq!(core.mal_id, Some(52991));
        assert_eq!(core.title, "Sousou no Frieren");
        assert_eq!(core.format, "TV");
        assert_eq!(core.episodes, Some(28));

        let mut mal_card = details();
        mal_card["anilist_id"] = serde_json::json!(-52991);
        let form = self::form(mal_card);
        let Ok(AddBody::Details(core)) = form.body() else {
            panic!("expected the details");
        };
        assert_eq!(core.anilist_id, -52991);
    }

    /// Some of the details is neither body. It used to fail on the
    /// missing field; taken as sent it would store blanks.
    #[test]
    fn some_of_the_details_is_refused() {
        for missing in [
            "title",
            "title_romaji",
            "title_english",
            "title_native",
            "cover_url",
            "format",
            "status",
            "anilist_id",
        ] {
            let mut body = details();
            body.as_object_mut().unwrap().remove(missing);
            assert!(form(body).body().is_err(), "without {missing}");
        }
        let only_a_title = serde_json::json!({ "anilist_id": 154587, "title": "Frieren" });
        assert!(form(only_a_title).body().is_err());
    }

    /// The refusals that need no provider, through the handler: nothing
    /// is written and nothing is fetched.
    #[tokio::test]
    async fn a_body_the_handler_cannot_use_is_a_400_and_adds_nothing() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        for body in [
            serde_json::json!({}),
            serde_json::json!({ "monitor_mode": "all" }),
            serde_json::json!({ "anilist_id": 0 }),
            serde_json::json!({ "anilist_id": -52991 }),
            serde_json::json!({ "mal_id": -1 }),
            serde_json::json!({ "anilist_id": 154587, "title": "Frieren" }),
            serde_json::json!({ "anilist_id": 154587, "monitor_mode": "everything" }),
        ] {
            let shown = body.to_string();
            let Err((status, _)) = add_series(State(state.clone()), Json(form(body))).await else {
                panic!("{shown} was accepted");
            };
            assert_eq!(status, StatusCode::BAD_REQUEST, "{shown}");
        }
        assert_eq!(count_series(&db).await, 0);
    }
}

// ─── remove_series path-safety + cleanup integrity ────────────
//
// Mutation-testing audit (mutants.out.pre-pull) flagged the
// folder-cleanup branch in `remove_series` as the densest
// concentration of undetected mutants in the file (36/42 = 86%
// missed). Every guard in the if-let cascade at lines 366-407 of
// crud/mod.rs survived a hostile mutation, including the
// path-traversal `starts_with(&media_root_canon)` match guard at
// line 373 — a CVE-shape bug if it ever flipped. These tests pin
// the surface end-to-end: traversal refused, happy-path removes,
// missing-folder reports correctly, both empty-string guards
// short-circuit cleanup, and the success counter matches actual
// `delete()` calls. See `mutants.out/PLAN.md` Item 1.
mod remove_series_safety {
    use super::super::*;
    use crate::models::config::{Config, save_config};
    use crate::services::download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
    };
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use async_trait::async_trait;
    use axum::extract::State;
    use axum::response::Json as AxumJson;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    /// Persist a Config row whose `media_root` points at the given
    /// path. Other fields take their `Default` values; the handler
    /// only reads `cfg.media_root` from the row.
    async fn save_media_root(db: &sqlx::SqlitePool, media_root: &str) {
        let cfg = Config {
            media_root: media_root.to_string(),
            ..Default::default()
        };
        save_config(db, &cfg).await.expect("save config");
    }

    /// `seed_series` always sets `folder_name = title`. For the
    /// empty-string guard tests we need the column actually empty
    /// after seeding, so this helper UPDATEs it. Seeding directly
    /// with title="" would also collide with the
    /// `release_title.trim().is_empty()` guards elsewhere.
    async fn override_folder_name(db: &sqlx::SqlitePool, series_id: i64, folder_name: &str) {
        sqlx::query("UPDATE series SET folder_name = ? WHERE id = ?")
            .bind(folder_name)
            .bind(series_id)
            .execute(db)
            .await
            .expect("override folder_name");
    }

    /// Pull `body["folder"]` out of the handler's success JSON.
    fn folder_status(body: &serde_json::Value) -> &str {
        body["folder"].as_str().expect("folder field")
    }

    #[tokio::test]
    async fn refuses_traversal_when_resolved_path_escapes_media_root() {
        // CVE-shape: pin the `series_canon.starts_with(&media_root_canon)`
        // match guard at crud/mod.rs:373. Mutating that guard to `true`
        // would make any canonicalized path pass the under-root check,
        // letting a series with `folder_name = "../escape"` recurse
        // `remove_dir_all` into a directory the operator never
        // intended to delete.
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().join("media");
        let escape = tmp.path().join("escape");
        std::fs::create_dir(&media_root).unwrap();
        std::fs::create_dir(&escape).unwrap();
        // Sentinel file inside the escape target — must survive the
        // call. canonicalize() requires the path to exist, so the
        // target dir must be present.
        let sentinel = escape.join("sentinel.txt");
        std::fs::write(&sentinel, b"do not delete").unwrap();

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1001, "Show").await;
        override_folder_name(&db, series_id, "../escape").await;
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);

        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(folder_status(&resp), "refused");
        assert!(sentinel.exists(), "escape target must survive");
        assert!(escape.exists(), "escape dir must survive");
        assert!(media_root.exists(), "media_root must survive");
    }

    async fn removal_log_lines(db: &sqlx::SqlitePool) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT level, message FROM logs WHERE message LIKE 'Removed from library%' ORDER BY id",
        )
        .fetch_all(db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_removal_that_leaves_the_folder_behind_is_a_warning_in_the_log() {
        // Dogfood a2 #2. The row goes even when the folder could not be
        // deleted, and the only trace was an info line reading like any
        // other removal.
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().join("media");
        std::fs::create_dir(&media_root).unwrap();
        std::fs::create_dir(tmp.path().join("escape")).unwrap();
        std::fs::create_dir(media_root.join("Clean Show")).unwrap();

        let db = in_memory_pool().await;
        let left_behind = seed_series(&db, 1011, "Left Behind").await;
        override_folder_name(&db, left_behind, "../escape").await;
        let clean = seed_series(&db, 1012, "Clean Show").await;
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);

        for id in [left_behind, clean] {
            let form = super::super::RemoveSeriesForm {
                id,
                delete_files: Some(true),
                add_exclusion: None,
            };
            let resp = remove_series(State(state.clone()), AxumJson(form))
                .await
                .expect("handler ok");
            let expected = if id == left_behind {
                "refused"
            } else {
                "removed"
            };
            assert_eq!(folder_status(&resp), expected);
        }

        let lines = removal_log_lines(&db).await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0].0, "warn", "{lines:?}");
        assert!(lines[0].1.contains("left behind: Left Behind"), "{lines:?}");
        assert_eq!(
            lines[1],
            (
                "info".to_string(),
                "Removed from library: Clean Show".to_string()
            )
        );
    }

    #[tokio::test]
    async fn a_dot_folder_name_never_takes_the_library_with_it() {
        // A title of dots and spaces used to sanitize to "." (the media
        // root itself), and removing that series with files recycled or
        // deleted every series' folder.
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().to_path_buf();
        let other = media_root.join("Other Show");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("ep01.mkv"), b"x").unwrap();

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1010, "Dots").await;
        override_folder_name(&db, series_id, ".").await;
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(folder_status(&resp), "refused");
        assert!(
            other.join("ep01.mkv").exists(),
            "another series' file must survive"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_that_resolves_to_the_media_root_is_refused() {
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().join("media");
        std::fs::create_dir(&media_root).unwrap();
        let other = media_root.join("Other Show");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("ep01.mkv"), b"x").unwrap();
        std::os::unix::fs::symlink(&media_root, media_root.join("Show")).unwrap();

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1011, "Show").await;
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(folder_status(&resp), "refused");
        assert!(other.join("ep01.mkv").exists(), "the library must survive");
    }

    #[tokio::test]
    async fn a_folder_another_series_shares_is_kept() {
        // Two rows written before each new series got its own folder
        // can both name `Show`: recycling it with one took the other's
        // episodes.
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().to_path_buf();
        let shared = media_root.join("Show");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("ep01.mkv"), b"x").unwrap();

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1012, "Show").await;
        let remake = seed_series(&db, 1013, "Show (Remake)").await;
        override_folder_name(&db, remake, "show").await;
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);
        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(folder_status(&resp), "shared");
        assert_eq!(resp["folder_detail"], "Show (Remake)");
        assert!(shared.join("ep01.mkv").exists(), "the shared folder stays");
        assert!(
            crate::models::series::get_by_id(&db, series_id)
                .await
                .unwrap()
                .is_none(),
            "the series itself is removed"
        );
    }

    #[tokio::test]
    async fn removes_folder_when_under_media_root() {
        // Happy path. Pins line 373's positive arm + line 374's
        // remove_dir_all. Without this assertion, a mutation flipping
        // the match guard to `false` would silently pass — the test
        // suite already had a "delete returns Ok" test, but no test
        // asserted the directory was actually gone afterwards.
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().to_path_buf();
        let series_dir = media_root.join("Show");
        std::fs::create_dir(&series_dir).unwrap();
        let payload = series_dir.join("ep01.mkv");
        std::fs::write(&payload, b"x").unwrap();

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1002, "Show").await;
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);

        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(folder_status(&resp), "removed");
        assert!(!series_dir.exists(), "series dir must be gone");
        assert!(media_root.exists(), "media_root must survive");
    }

    #[tokio::test]
    async fn reports_missing_when_under_root_path_does_not_exist() {
        // Pins the `Err if err.kind() == NotFound` arm at line 393.
        // A mutation flipping the kind comparison would route the
        // missing-folder case to "error" instead of "missing",
        // confusing the user-facing UI message.
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().to_path_buf();

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1003, "GhostShow").await;
        // GhostShow folder is NOT created on disk.
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);

        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(folder_status(&resp), "missing");
    }

    #[tokio::test]
    async fn skips_folder_cleanup_when_folder_name_is_empty() {
        // Pins line 367's `!tracked.folder_name.trim().is_empty()`
        // guard. Mutating to drop the `!` would enter the cleanup
        // block with folder_name="", which joins as `media_root/""`
        // = media_root itself — `remove_dir_all` would wipe the
        // operator's media library.
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().to_path_buf();
        let sentinel = media_root.join("DO_NOT_DELETE.txt");
        std::fs::write(&sentinel, b"library content").unwrap();

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1004, "Show").await;
        override_folder_name(&db, series_id, "").await;
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);

        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(
            folder_status(&resp),
            "skipped",
            "empty folder_name must short-circuit folder cleanup"
        );
        assert!(sentinel.exists(), "media_root content must survive");
        assert!(media_root.exists(), "media_root must survive");
    }

    #[tokio::test]
    async fn skips_folder_cleanup_when_media_root_is_empty() {
        // Pins line 368's `!cfg.media_root.trim().is_empty()` guard.
        // Mutating to drop the `!` would enter the cleanup block
        // with media_root="" — `Path::new("").join("Show")` is a
        // relative "Show", canonicalized against CWD. Wherever CWD
        // points (the cargo workspace during tests), an unintended
        // deletion would land.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1005, "Show").await;
        save_media_root(&db, "").await;
        let state = build_test_app_state(db.clone(), None);

        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(
            folder_status(&resp),
            "skipped",
            "empty media_root must short-circuit folder cleanup"
        );
    }

    /// Records every `delete()` call so 1b can assert the success
    /// counter equals the number of distinct hashes the handler
    /// asked to remove. Other trait methods return defaults — the
    /// handler doesn't call them on the remove path.
    #[derive(Default)]
    struct RecordingClient {
        deletes: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DownloadClient for RecordingClient {
        async fn test(&self) -> Result<String, String> {
            Ok("mock".into())
        }
        async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
            self.deletes.lock().unwrap().push(hash.to_string());
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            _files: &[usize],
            _wanted: bool,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
        fn protocol(&self) -> &'static str {
            "torrent"
        }
    }

    #[tokio::test]
    async fn torrents_removed_counter_matches_actual_delete_calls() {
        // Pins the `+= 1` increments at lines 332 and 340. A mutation
        // flipping `+=` to `-=` or `*=` would produce a count that
        // diverges from the actual number of `delete()` calls observed
        // by the recording client. The existing remove_series tests
        // assert `result.is_ok()` but never inspect torrents_removed.
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1006, "Show").await;
        // Three grabs, three distinct hashes. None hit the
        // respects_seed_rules early-return (no seed_rule rows exist
        // in the fresh in-memory DB), so every hash takes the
        // dispatch branch at line 339-342.
        for (hash, name, ep) in [
            ("hash-aaa", "show-01.torrent", 1),
            ("hash-bbb", "show-02.torrent", 2),
            ("hash-ccc", "show-03.torrent", 3),
        ] {
            crate::test_support::seed_grabbed_torrent(&db, series_id, hash, name, &[ep]).await;
        }

        // Hold the concrete type so we can inspect `deletes` after the
        // call; clone-coerce to `Arc<dyn DownloadClient>` for the pool
        // entry. Same shape as grab_sweep's recording-client pattern.
        let recorder = Arc::new(RecordingClient::default());
        let client: Arc<dyn DownloadClient> = recorder.clone();
        let state = build_test_app_state(db.clone(), Some(client));

        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");

        assert_eq!(
            resp["torrents_removed"].as_u64(),
            Some(3),
            "counter must match the three grabs"
        );
        // Cross-check against the recording client — counter and
        // observable delete() calls should agree.
        assert_eq!(
            recorder.deletes.lock().unwrap().len(),
            3,
            "client must have received three delete() calls"
        );
    }

    #[tokio::test]
    async fn a_hash_another_series_uses_is_left_in_the_client() {
        // Series A's grab of a batch was cancelled and the batch was
        // re-grabbed under series B. Deleting A with files used to
        // delete the hash with its data, destroying B's download.
        let db = in_memory_pool().await;
        let a = crate::test_support::seed_series(&db, 1101, "Show A").await;
        let b = crate::test_support::seed_series(&db, 1102, "Show B").await;
        crate::test_support::seed_grabbed_torrent(&db, a, "hash-shared", "batch", &[1]).await;
        crate::test_support::seed_grabbed_torrent(&db, a, "hash-own", "a-only", &[2]).await;
        crate::test_support::seed_grabbed_torrent(&db, b, "HASH-SHARED", "batch", &[1]).await;

        let recorder = Arc::new(RecordingClient::default());
        let client: Arc<dyn DownloadClient> = recorder.clone();
        let state = build_test_app_state(db.clone(), Some(client));
        let form = super::super::RemoveSeriesForm {
            id: a,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let _ = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");

        assert_eq!(
            *recorder.deletes.lock().unwrap(),
            vec!["hash-own".to_string()],
            "only the hash no other series uses is deleted"
        );
    }

    #[tokio::test]
    async fn handles_zero_grabbed_torrents_without_dispatching() {
        // Pins line 313's `if !hashes.is_empty()` guard. With no grabs,
        // mutating `delete !` would still leave the for-loop a no-op
        // (iterating an empty Vec) — so this is potentially an
        // equivalent mutant. We pin the observable shape anyway: empty
        // grabs must yield torrents_removed=0 with no errors and folder
        // cleanup still runs (folder_status="missing" since no dir was
        // created). If the targeted mutant doesn't flip after this
        // test, accept it as equivalent and move on.
        let tmp = TempDir::new().expect("tempdir");
        let media_root = tmp.path().to_path_buf();

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1007, "EmptyShow").await;
        save_media_root(&db, media_root.to_str().unwrap()).await;
        let state = build_test_app_state(db.clone(), None);

        let form = super::super::RemoveSeriesForm {
            id: series_id,
            delete_files: Some(true),
            add_exclusion: None,
        };
        let resp = remove_series(State(state), AxumJson(form))
            .await
            .expect("handler ok");
        assert_eq!(resp["torrents_removed"].as_u64(), Some(0));
        assert_eq!(
            resp["torrent_errors"].as_array().map(|a| a.len()),
            Some(0),
            "no grabs means no per-torrent errors"
        );
        // folder cleanup still ran (the dispatch loop guard doesn't
        // gate folder cleanup), so folder_status reflects the
        // missing-folder branch.
        assert_eq!(folder_status(&resp), "missing");
    }
}

/// D1 live integration test: removing a series from the library
/// must also delete every grabbed torrent for that series from
/// the active download client.
///
/// Flow under test:
/// 1. Seed the DB with one series + two grabbed_torrents rows
///    pointing at it.
/// 2. Upload the two synthetic torrents to qBit so the hashes
///    are real + addressable.
/// 3. Call `remove_series(id, delete_files=true)`.
/// 4. Assert every hash is gone from qBit's scoped list and
///    the `grabbed_torrents` rows cascaded away with the series.
///
/// Env-gated (`RYOKAN_QBIT_E2E=1`) so the default `cargo test` run
/// never touches the download client.
#[tokio::test]
#[ignore = "requires live qBit + transmission-create"]
async fn d1_remove_series_cleans_up_torrents_and_rows() {
    if std::env::var("RYOKAN_QBIT_E2E").is_err() {
        eprintln!("skipping (set RYOKAN_QBIT_E2E=1)");
        return;
    }
    let Some((_tmp_a, torrent_a)) = test_helpers::build_named_torrent("d1-series-remove-a") else {
        return;
    };
    let Some((_tmp_b, torrent_b)) = test_helpers::build_named_torrent("d1-series-remove-b") else {
        return;
    };
    let pass = std::env::var("QBIT_PASS").unwrap_or_else(|_| "adminadmin".to_string());
    let base_url = "http://localhost:8080";
    let category = "ryokan-e2e-d1";

    // Two separate categories so upload_torrent_file_qbit's
    // first-returned-hash convention picks up each distinct
    // torrent rather than colliding in the same category.
    let cat_a = format!("{category}-a");
    let cat_b = format!("{category}-b");
    let hash_a =
        test_helpers::upload_torrent_file_qbit(base_url, "admin", &pass, &cat_a, &torrent_a).await;
    let hash_b =
        test_helpers::upload_torrent_file_qbit(base_url, "admin", &pass, &cat_b, &torrent_b).await;

    // Scaffolding: pool + migrations + AppState with a real
    // qBit client on the same category used for seeding, so
    // `remove_series`'s internal scoped-list lookup and delete
    // path hit the same torrents.
    let pool = test_support::in_memory_pool().await;
    let qbit: Arc<dyn DownloadClient> =
        Arc::new(QbitClient::new(base_url, "admin", &pass, category));
    let state = test_support::build_test_app_state(pool.clone(), Some(qbit.clone()));

    // Seed: one series, two grabbed rows. `folder_name` stays
    // empty so the handler's "delete media folder" step no-ops
    // (we're testing torrent cleanup, not filesystem removal).
    let series_id = test_support::seed_series(&pool, 12345, "D1 Test Series").await;
    let _gid_a =
        test_support::seed_grabbed_torrent(&pool, series_id, &hash_a, "d1-test-a.torrent", &[1])
            .await;
    let _gid_b =
        test_support::seed_grabbed_torrent(&pool, series_id, &hash_b, "d1-test-b.torrent", &[2])
            .await;
    assert_eq!(
        test_support::count_grabs_for_series(&pool, series_id).await,
        2,
        "precondition: 2 grabs seeded"
    );
    assert_eq!(
        test_support::count_series(&pool).await,
        1,
        "precondition: 1 series seeded"
    );

    // Exercise: call the handler directly.
    let form: RemoveSeriesForm = serde_json::from_value(serde_json::json!({
        "id": series_id,
        "delete_files": true,
    }))
    .expect("deserialize RemoveSeriesForm");
    let result = remove_series(axum::extract::State(state.clone()), axum::Json(form)).await;
    assert!(
        result.is_ok(),
        "remove_series returned error: {:?}",
        result
            .as_ref()
            .err()
            .map(|(s, b)| (s.as_u16(), b.0.to_string()))
    );

    // Assert: grab rows cascaded, series row gone.
    assert_eq!(
        test_support::count_grabs_for_series(&pool, series_id).await,
        0,
        "D1: grabbed_torrents must cascade on series delete"
    );
    assert_eq!(
        test_support::count_series(&pool).await,
        0,
        "D1: series row must be gone"
    );

    // Assert: torrents deleted from qBit. We check via a
    // scoped-list-agnostic lookup (separate QbitClients, one per
    // upload category) so category filtering doesn't mask a
    // "still exists but uncategorized" state.
    for (scope_cat, hash) in [(cat_a.as_str(), &hash_a), (cat_b.as_str(), &hash_b)] {
        let scoped_client = QbitClient::new(base_url, "admin", &pass, scope_cat);
        let list = scoped_client
            .list_scoped()
            .await
            .expect("list_scoped post-remove");
        assert!(
            !list.iter().any(|t| t.hash.eq_ignore_ascii_case(hash)),
            "D1: torrent {hash} must be deleted from qBit after remove_series"
        );
    }
    eprintln!("D1 integration verified");
}

/// A monitor choice the add cannot apply is refused before the series
/// is written: a misspelled mode used to be read as Future Episodes and
/// pinned, and Sync with no account linked left a new series at `none`
/// with nothing said.
#[tokio::test]
async fn add_refuses_a_monitor_choice_it_cannot_apply_and_writes_nothing() {
    let db = test_support::in_memory_pool().await;
    let state = test_support::build_test_app_state(db.clone(), None);
    for (choice, message) in [
        ("All", "Unknown monitor mode."),
        (
            "sync",
            "Link an AniList or MyAnimeList account before choosing Sync.",
        ),
    ] {
        let form: AddSeriesForm = serde_json::from_value(serde_json::json!({
            "anilist_id": 4242,
            "mal_id": null,
            "title": "Show",
            "title_romaji": "Show",
            "title_english": "Show",
            "title_native": "",
            "cover_url": "",
            "format": "TV",
            "status": "FINISHED",
            "episodes": 12,
            "season_year": 2020,
            "monitor_mode": choice,
        }))
        .unwrap();
        let (status, text) = add_series(axum::extract::State(state.clone()), axum::Json(form))
            .await
            .expect_err("refused");
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{choice}");
        assert_eq!(text, message);
        assert!(
            series::get_by_anilist_id(&db, 4242)
                .await
                .unwrap()
                .is_none(),
            "{choice}: nothing was added"
        );
    }
}

// ─── library_list ─────────────────────────────────────────────
mod library_list_route {
    use super::super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

    async fn list(state: &AppState, search: Option<&str>) -> Vec<LibraryEntry> {
        let query = LibraryListQuery {
            search: search.map(str::to_string),
        };
        library_list(State(state.clone()), Query(query))
            .await
            .expect("the list")
            .0
    }

    async fn set(db: &sqlx::SqlitePool, id: i64, assignments: &'static str) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE series SET {assignments} WHERE id = ?"
        )))
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn lists_each_series_with_its_ids_and_counts() {
        let db = in_memory_pool().await;
        let root = std::env::temp_dir().join(format!("ryokan-list-{}", rand::random::<u64>()));
        crate::models::config::save_config(
            &db,
            &crate::models::config::Config {
                media_root: root.to_string_lossy().into_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let shown = seed_series(&db, 10, "Finished Show").await;
        set(
            &db,
            shown,
            "mal_id = 20, episodes = 3, status = 'FINISHED', monitor_mode = 'all', \
             folder_name = 'Finished Show'",
        )
        .await;
        for ep in 1..=3 {
            crate::models::monitoring::set_episode_monitored(&db, shown, ep, true)
                .await
                .unwrap();
        }
        let folder = root.join("Finished Show");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Finished Show - S01E01.mkv"), b"x").unwrap();
        // Held under MyAnimeList alone: its stored id is Ryokan's own.
        let mal_only = seed_series(&db, -77, "MAL Show").await;
        set(&db, mal_only, "mal_id = 77, monitor_mode = 'none'").await;

        let state = build_test_app_state(db, None);
        let all = list(&state, None).await;
        assert_eq!(all.len(), 2);

        let one = all.iter().find(|s| s.id == shown).unwrap();
        assert_eq!((one.anilist_id, one.mal_id), (Some(10), Some(20)));
        assert!(one.monitored);
        assert_eq!(one.episodes, Some(3));
        assert_eq!(
            (
                one.episodes_aired,
                one.episodes_downloaded,
                one.episodes_missing,
                one.downloading
            ),
            (3, 1, 2, false)
        );

        let other = all.iter().find(|s| s.id == mal_only).unwrap();
        assert_eq!((other.anilist_id, other.mal_id), (None, Some(77)));
        assert!(!other.monitored);

        // The text is looked for in any title, whatever its case.
        let found = list(&state, Some(" finISHED ")).await;
        assert_eq!(found.iter().map(|s| s.id).collect::<Vec<_>>(), [shown]);
        assert!(list(&state, Some("nothing like it")).await.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    /// A script would take an empty list for an empty library.
    #[tokio::test]
    async fn a_failed_read_is_not_an_empty_library() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        db.close().await;
        let (status, _) = library_list(State(state), Query(LibraryListQuery { search: None }))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
