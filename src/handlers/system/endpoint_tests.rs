// ── Endpoint coverage ──────────────────────────────────────────────
//
// The smaller `/api/*` system handlers, called directly with
// `State<AppState>` (no router).
use super::*;
use crate::test_support::{build_test_app_state, in_memory_pool};

// ── logs_rows ────────────────────────────────────────────────────

#[tokio::test]
async fn the_live_poll_s_rows_are_the_logs_tab_s_own_rows() {
    let db = in_memory_pool().await;
    log::insert(
        &db,
        log::LogLevel::Info,
        log::LogCategory::System,
        "old",
        "",
    )
    .await
    .unwrap();
    let cursor = log::latest_id(&db).await.unwrap();
    log::insert(
        &db,
        log::LogLevel::Warn,
        log::LogCategory::DownloadClient,
        "<b>new</b>",
        "a \"detail\"",
    )
    .await
    .unwrap();
    let newest = log::latest_id(&db).await.unwrap();
    let state = build_test_app_state(db, None);

    let query = |after| {
        axum::extract::Query(LogPollQuery {
            after: Some(after),
            level: None,
            category: None,
            search: None,
            from: None,
            to: None,
        })
    };
    let Html(rows) = logs_rows(axum::extract::State(state.clone()), query(cursor)).await;

    // One row, the newer one, with what the poll cursor and styling read:
    // the id, the level class, the label.
    assert_eq!(rows.matches("<tr").count(), 1, "{rows}");
    assert!(
        rows.contains(&format!(
            r#"<tr class="log-row log-level-warn" data-id="{newest}">"#
        )),
        "{rows}"
    );
    assert!(rows.contains("Download Client"), "{rows}");
    assert!(!rows.contains(">old<"), "{rows}");
    // Escaped by the template, in text and in the tooltip.
    assert!(
        rows.contains("&#60;b&#62;new&#60;/b&#62;") || rows.contains("&lt;b&gt;new&lt;/b&gt;"),
        "{rows}"
    );
    assert!(!rows.contains("<b>new</b>"), "{rows}");
    assert!(!rows.contains(r#"title="a "detail"""#), "{rows}");

    // Nothing newer: nothing to add, and no stray markup.
    let Html(none) = logs_rows(axum::extract::State(state), query(newest)).await;
    assert_eq!(none.trim(), "", "{none}");
}

// ── api_logs_poll ────────────────────────────────────────────────

#[tokio::test]
async fn api_logs_poll_returns_only_entries_strictly_after_cursor() {
    let db = in_memory_pool().await;
    log::insert(
        &db,
        log::LogLevel::Info,
        log::LogCategory::System,
        "first",
        "",
    )
    .await
    .unwrap();
    let cursor = log::latest_id(&db).await.unwrap();
    log::insert(
        &db,
        log::LogLevel::Info,
        log::LogCategory::System,
        "second",
        "",
    )
    .await
    .unwrap();

    let state = build_test_app_state(db, None);
    let resp = api_logs_poll(
        axum::extract::State(state),
        axum::extract::Query(LogPollQuery {
            after: Some(cursor),
            level: None,
            category: None,
            search: None,
            from: None,
            to: None,
        }),
    )
    .await;
    let entries = resp.0;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].message, "second");
}

#[tokio::test]
async fn api_logs_poll_filters_by_level_and_category_at_sql_layer() {
    let db = in_memory_pool().await;
    log::insert(
        &db,
        log::LogLevel::Info,
        log::LogCategory::Search,
        "info-search",
        "",
    )
    .await
    .unwrap();
    log::insert(
        &db,
        log::LogLevel::Warn,
        log::LogCategory::Grab,
        "warn-grab",
        "",
    )
    .await
    .unwrap();
    log::insert(
        &db,
        log::LogLevel::Error,
        log::LogCategory::Grab,
        "error-grab",
        "",
    )
    .await
    .unwrap();

    let state = build_test_app_state(db, None);
    let resp = api_logs_poll(
        axum::extract::State(state),
        axum::extract::Query(LogPollQuery {
            after: Some(0),
            level: Some("warn".to_string()),
            category: Some("grab".to_string()),
            search: None,
            from: None,
            to: None,
        }),
    )
    .await;
    // level=warn → warn+error pass; category=grab keeps both.
    let entries = resp.0;
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e.category == "grab"));
    assert!(
        entries
            .iter()
            .all(|e| matches!(e.level.as_str(), "warn" | "error"))
    );
}

// ── api_logs_clear ───────────────────────────────────────────────

#[tokio::test]
async fn api_logs_clear_drops_all_rows_and_logs_a_replacement_marker() {
    let db = in_memory_pool().await;
    log::insert(
        &db,
        log::LogLevel::Info,
        log::LogCategory::System,
        "before",
        "",
    )
    .await
    .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let resp = api_logs_clear(axum::extract::State(state))
        .await
        .expect("ok");
    assert_eq!(resp.0["ok"], true);

    // The "Logs cleared by user" row is written before the unfiltered
    // DELETE, so it goes too.
    let count = log::count(&db).await.unwrap();
    assert_eq!(count, 0);
}

// ── api_logs_client ──────────────────────────────────────────────

#[tokio::test]
async fn api_logs_client_persists_toast_with_mapped_level_and_category() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);

    let resp = api_logs_client(
        axum::extract::State(state),
        axum::extract::Json(ClientLogForm {
            kind: "warn".to_string(),
            category: Some("grab".to_string()),
            title: "Toast title".to_string(),
            body: Some("body text".to_string()),
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let rows = log::query(&db, &log::LogQuery::default()).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].level, "warn");
    assert_eq!(rows[0].category, "grab");
    assert_eq!(rows[0].message, "Toast title");
    assert_eq!(rows[0].detail, "body text");
}

#[tokio::test]
async fn api_logs_client_unknown_category_falls_back_to_system() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let _ = api_logs_client(
        axum::extract::State(state),
        axum::extract::Json(ClientLogForm {
            kind: "info".to_string(),
            category: Some("not-a-category".to_string()),
            title: "x".to_string(),
            body: None,
        }),
    )
    .await;
    let rows = log::query(&db, &log::LogQuery::default()).await.unwrap();
    assert_eq!(rows[0].category, "system");
}

#[tokio::test]
async fn api_logs_client_rejects_oversized_title_and_body() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let big_title = "x".repeat(CLIENT_LOG_TITLE_MAX + 1);
    let resp = api_logs_client(
        axum::extract::State(state.clone()),
        axum::extract::Json(ClientLogForm {
            kind: "info".to_string(),
            category: None,
            title: big_title,
            body: None,
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let big_body = "y".repeat(CLIENT_LOG_BODY_MAX + 1);
    let resp = api_logs_client(
        axum::extract::State(state),
        axum::extract::Json(ClientLogForm {
            kind: "info".to_string(),
            category: None,
            title: "ok".to_string(),
            body: Some(big_body),
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    assert_eq!(log::count(&db).await.unwrap(), 0);
}

// ── api_force_cleanup ────────────────────────────────────────────

#[tokio::test]
async fn api_force_cleanup_deletes_aged_logs_and_rss_decisions() {
    let db = in_memory_pool().await;
    log::insert(
        &db,
        log::LogLevel::Info,
        log::LogCategory::System,
        "old",
        "",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE logs SET timestamp = datetime('now', '-60 days')")
        .execute(&db)
        .await
        .unwrap();

    rss::record_decision(
        &db,
        rss::DecisionRecord {
            item_key: "k:60d",
            title: "old item",
            link: "",
            series_id: None,
            series_title: "",
            group_name: "",
            is_batch: false,
            decision: "skipped",
            reason: "",
            source: "",
            source_id: None,
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE rss_seen SET created_at = datetime('now', '-60 days')")
        .execute(&db)
        .await
        .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let resp = api_force_cleanup(axum::extract::State(state))
        .await
        .expect("ok");
    assert_eq!(resp.0["ok"], true);

    assert_eq!(log::count(&db).await.unwrap(), 0);
    assert!(rss::recent_decisions(&db, 10).await.unwrap().is_empty());
}

// ── api_force_library_classify ──────────────────────────────────

#[tokio::test]
async fn api_force_library_classify_returns_zero_report_for_empty_library() {
    // No media root: the scan returns early and the report is all zeros.
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let resp = api_force_library_classify(axum::extract::State(state))
        .await
        .expect("library classify spawn should succeed");
    assert_eq!(resp.0["ok"], true);
    assert_eq!(resp.0["series_scanned"], 0);
    assert_eq!(resp.0["files_scanned"], 0);
    assert_eq!(resp.0["files_classified"], 0);
    assert_eq!(resp.0["files_needing_review"], 0);
}

// ── api_force_upgrade_search ────────────────────────────────────

#[tokio::test]
async fn api_force_upgrade_search_translates_summary_into_response() {
    // The default config has no quality cutoff, so `upgrade::run_once`
    // returns its "No quality cutoff" summary as Ok.
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, media_root, post_processing_mode, cutoff_source, cutoff_resolution) \
         VALUES (1, '/tmp', 'hardlink', '', '')",
    )
    .execute(&db)
    .await
    .unwrap();
    let state = build_test_app_state(db, None);
    let resp = api_force_upgrade_search(axum::extract::State(state))
        .await
        .expect("ok summary");
    assert_eq!(resp.0["ok"], true);
    assert_eq!(resp.0["series_checked"], 0);
    assert_eq!(resp.0["upgrades_grabbed"], 0);
    assert!(
        resp.0["message"]
            .as_str()
            .unwrap()
            .contains("No quality cutoff")
    );
}

// ── api_logs_export ──────────────────────────────────────────────

async fn read_response_body(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    String::from_utf8(bytes.to_vec()).expect("body is utf-8")
}

#[tokio::test]
async fn api_logs_export_returns_tab_separated_with_header_row() {
    let db = in_memory_pool().await;
    log::insert(
        &db,
        log::LogLevel::Warn,
        log::LogCategory::System,
        "test event",
        "with detail",
    )
    .await
    .unwrap();
    let state = build_test_app_state(db, None);

    let resp = api_logs_export(
        axum::extract::State(state),
        axum::extract::Query(LogExportQuery {
            range: "all".to_string(),
        }),
    )
    .await
    .expect("export ok")
    .into_response();

    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let ct = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("tab-separated-values"),
        "Content-Type must be tab-separated-values; got {ct}"
    );
    let cd = resp
        .headers()
        .get(axum::http::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(
        cd.starts_with("attachment; filename=\"ryokan-logs-"),
        "Content-Disposition must trigger a download with a dated filename; got {cd}"
    );
    let body = read_response_body(resp).await;
    assert!(
        body.starts_with("timestamp\tlevel\tcategory\tmessage\tdetail\n"),
        "first line must be the TSV header row; got: {body}"
    );
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2, "expected header + 1 entry; got {lines:?}");
    assert!(
        lines[1].contains("\twarn\tsystem\ttest event\twith detail"),
        "data row should round-trip the inserted entry; got: {}",
        lines[1]
    );
}

#[tokio::test]
async fn api_logs_export_unknown_range_falls_back_to_all() {
    // An unknown `range` exports everything rather than an empty file.
    let db = in_memory_pool().await;
    log::insert(
        &db,
        log::LogLevel::Info,
        log::LogCategory::System,
        "should appear",
        "",
    )
    .await
    .unwrap();
    let state = build_test_app_state(db, None);

    let resp = api_logs_export(
        axum::extract::State(state),
        axum::extract::Query(LogExportQuery {
            range: "yesterdayyy".to_string(),
        }),
    )
    .await
    .expect("export ok")
    .into_response();
    let body = read_response_body(resp).await;
    assert!(
        body.contains("should appear"),
        "unknown range must fall through to `all` rather than returning an empty body; got: {body}"
    );
}

#[tokio::test]
async fn api_logs_export_today_range_excludes_old_entries() {
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO logs (timestamp, level, category, message, detail) \
         VALUES (datetime('now', '-8 days'), 'info', 'system', 'old entry', '')",
    )
    .execute(&db)
    .await
    .unwrap();
    log::insert(
        &db,
        log::LogLevel::Info,
        log::LogCategory::System,
        "fresh entry",
        "",
    )
    .await
    .unwrap();
    let state = build_test_app_state(db, None);

    let resp = api_logs_export(
        axum::extract::State(state),
        axum::extract::Query(LogExportQuery {
            range: "today".to_string(),
        }),
    )
    .await
    .expect("export ok")
    .into_response();
    let body = read_response_body(resp).await;
    assert!(body.contains("fresh entry"));
    assert!(
        !body.contains("old entry"),
        "today range must exclude entries older than midnight UTC; got: {body}"
    );
}

// ── truncate_to_page ────────────────────────────────────────────
//
// The handler fetches one row past the page to know whether an older page
// exists. A flipped comparison would offer an Older link to an empty page.

#[derive(Clone)]
struct Row {
    id: i64,
}

#[test]
fn truncate_to_page_returns_none_at_exact_page_size() {
    // Exactly `page_size` rows: no older page, no cursor.
    let entries: Vec<Row> = (1..=200).map(|id| Row { id }).collect();
    let (kept, older) = truncate_to_page(entries, 200, |r| r.id);
    assert_eq!(kept.len(), 200);
    assert_eq!(
        older, None,
        "200 rows on a page-size of 200 → no older page (no `+1` extra fetched)"
    );
}

#[test]
fn truncate_to_page_returns_some_when_extra_row_present() {
    // `page_size + 1` rows: truncate, and the last kept row's id is the
    // cursor.
    let entries: Vec<Row> = (1..=201).map(|id| Row { id }).collect();
    let (kept, older) = truncate_to_page(entries, 200, |r| r.id);
    assert_eq!(kept.len(), 200);
    assert_eq!(
        older,
        Some(200),
        "201 rows on a page-size of 200 → cursor is the 200th row's id (the new boundary for `id < cursor`)"
    );
}

#[tokio::test]
async fn api_force_external_sync_no_account_returns_friendly_message() {
    // With no account linked the sync would succeed with nothing done and
    // the toast would say "Sync complete." It must be a 400 with the
    // reason: `system.js` picks the failure toast by status (`r.ok`).
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let resp = api_force_external_sync(axum::extract::State(state)).await;
    let (status, body) = resp.expect_err("no-account branch must surface as Err");
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert!(
        body.contains("No external account is linked"),
        "no-account message must surface the precise remediation; got: {body}"
    );
}

#[test]
fn truncate_to_page_returns_none_for_short_page() {
    let (kept, older) = truncate_to_page::<Row, _>(vec![], 200, |r| r.id);
    assert_eq!(kept.len(), 0);
    assert_eq!(older, None);

    let entries: Vec<Row> = (1..=42).map(|id| Row { id }).collect();
    let (kept, older) = truncate_to_page(entries, 200, |r| r.id);
    assert_eq!(kept.len(), 42);
    assert_eq!(older, None);
}

// `mark_finished` is an UPDATE, so the task row must exist first, as
// `touch_definition` makes it at boot.
async fn seed_task_definition(db: &sqlx::SqlitePool, key: &str) {
    scheduled_tasks::touch_definition(db, key, key, "Manual", true)
        .await
        .unwrap();
}

// ── api_force_metadata_refresh ───────────────────────────────────

#[tokio::test]
async fn api_force_metadata_refresh_with_empty_library_reports_zero_zero() {
    // Empty `series` table: the sweep returns (0, 0).
    let db = in_memory_pool().await;
    seed_task_definition(&db, "metadata_refresh").await;
    let state = build_test_app_state(db.clone(), None);
    let resp = api_force_metadata_refresh(axum::extract::State(state))
        .await
        .expect("ok");
    assert_eq!(resp.0["ok"], true);
    let msg = resp.0["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("Refreshed: 0") && msg.contains("Failed: 0"),
        "message must surface both counts; got {msg}"
    );

    // The task row ends `ok`, not stuck at `running`.
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT last_status, last_detail FROM scheduled_task_runs WHERE task_key = 'metadata_refresh'",
    )
    .fetch_optional(&db)
    .await
    .unwrap();
    let (status, detail) = row.expect("scheduled_task_runs row written");
    assert_eq!(status, "ok");
    assert!(detail.contains("0 series refreshed"), "detail: {detail}");
}

// ── api_force_post_processing ────────────────────────────────────

#[tokio::test]
async fn api_force_post_processing_runs_to_completion_with_no_pending_grabs() {
    // Nothing grabbed and no media root: `run_once` returns at once.
    let db = in_memory_pool().await;
    seed_task_definition(&db, "post_processing").await;
    let state = build_test_app_state(db.clone(), None);
    let resp = api_force_post_processing(axum::extract::State(state))
        .await
        .expect("ok");
    assert_eq!(resp.0["ok"], true);
    assert!(
        resp.0["message"]
            .as_str()
            .unwrap_or("")
            .contains("Post-processing run completed")
    );

    let row: Option<String> = sqlx::query_scalar(
        "SELECT last_status FROM scheduled_task_runs WHERE task_key = 'post_processing'",
    )
    .fetch_optional(&db)
    .await
    .unwrap();
    assert_eq!(row.as_deref(), Some("ok"));
}

// ── api_rss_clear_history ────────────────────────────────────────

#[tokio::test]
async fn api_rss_clear_history_deletes_only_grabbed_rows_and_reports_count() {
    // The SQL filter is tested in the model. This pins the response: the
    // real `deleted` count in the message, and a log row.
    let db = in_memory_pool().await;
    rss::record_decision(
        &db,
        rss::DecisionRecord {
            item_key: "k:grabbed",
            title: "grabbed item",
            link: "",
            series_id: None,
            series_title: "",
            group_name: "",
            is_batch: false,
            decision: "grabbed",
            reason: "",
            source: "",
            source_id: None,
        },
    )
    .await
    .unwrap();
    rss::record_decision(
        &db,
        rss::DecisionRecord {
            item_key: "k:skipped",
            title: "skipped item",
            link: "",
            series_id: None,
            series_title: "",
            group_name: "",
            is_batch: false,
            decision: "skipped",
            reason: "",
            source: "",
            source_id: None,
        },
    )
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let resp = api_rss_clear_history(axum::extract::State(state))
        .await
        .expect("ok");
    assert_eq!(resp.0["ok"], true);
    let msg = resp.0["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("Cleared 1"),
        "message must surface the deleted-row count; got {msg}"
    );

    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rss_seen")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(remaining, 1);

    // Audit log captured under the System category.
    let logs = log::query(&db, &log::LogQuery::default()).await.unwrap();
    assert!(
        logs.iter().any(|l| l.message == "RSS grab history cleared"),
        "audit log row must be present"
    );
}

// ── api_rebuild_cached_metadata ──────────────────────────────────

#[tokio::test]
async fn api_rebuild_cached_metadata_with_empty_library_reports_all_zeros() {
    // Empty series table: the rebuild returns (0, 0, 0).
    let db = in_memory_pool().await;
    seed_task_definition(&db, "metadata_rebuild").await;
    let state = build_test_app_state(db.clone(), None);
    let resp = api_rebuild_cached_metadata(axum::extract::State(state))
        .await
        .expect("ok");
    assert_eq!(resp.0["ok"], true);
    assert_eq!(resp.0["rebuilt"], 0);
    assert_eq!(resp.0["skipped"], 0);
    assert_eq!(resp.0["failed"], 0);

    // Its own task key, not `metadata_refresh`.
    let row: Option<String> = sqlx::query_scalar(
        "SELECT last_status FROM scheduled_task_runs WHERE task_key = 'metadata_rebuild'",
    )
    .fetch_optional(&db)
    .await
    .unwrap();
    assert_eq!(row.as_deref(), Some("ok"));
}

// ── api_rss_sync ─────────────────────────────────────────────────

/// The two tests below take the process-wide `RSS_SYNC_LOCK`, which is
/// shared under plain `cargo test`.
static RSS_SYNC_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A Sync now during the scheduled sync must not mark the task started or
/// write `error` over the running sync's row.
#[tokio::test]
async fn api_rss_sync_during_a_running_sync_leaves_its_row_alone() {
    let _serial = RSS_SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    seed_task_definition(&db, "rss_sync").await;
    crate::models::scheduled_tasks::mark_started(&db, "rss_sync", "Automatic RSS sync started")
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    // The sync that is running.
    let _held = crate::services::rss::RSS_SYNC_LOCK.lock().await;

    let (status, body) = api_rss_sync(axum::extract::State(state))
        .await
        .expect_err("a sync is running");
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert!(body.contains("RSS sync is already running"), "{body}");
    let row: (String, String) = sqlx::query_as(
        "SELECT last_status, last_detail FROM scheduled_task_runs WHERE task_key = 'rss_sync'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "running".to_string(),
            "Automatic RSS sync started".to_string()
        )
    );
}

#[tokio::test]
async fn api_rss_sync_with_master_switch_off_returns_friendly_no_op_summary() {
    let _serial = RSS_SYNC_SERIAL.lock().await;
    // RSS master switch off: `sync_once` returns a summary whose `detail`
    // says so, and the handler passes it on as success.
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, rss_master_enabled, post_processing_mode, cutoff_source, cutoff_resolution) \
         VALUES (1, 0, 'hardlink', '', '')",
    )
    .execute(&db)
    .await
    .unwrap();
    seed_task_definition(&db, "rss_sync").await;

    let state = build_test_app_state(db.clone(), None);
    let resp = api_rss_sync(axum::extract::State(state)).await.expect("ok");
    assert_eq!(resp.0["ok"], true);
    let msg = resp.0["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("master switch is off"),
        "message must surface the kill-switch reason; got {msg}"
    );
    let summary = &resp.0["summary"];
    assert_eq!(summary["items_seen"], 0);
    assert_eq!(summary["matched"], 0);
    assert_eq!(summary["grabbed"], 0);

    let row: Option<String> = sqlx::query_scalar(
        "SELECT last_status FROM scheduled_task_runs WHERE task_key = 'rss_sync'",
    )
    .fetch_optional(&db)
    .await
    .unwrap();
    assert_eq!(row.as_deref(), Some("ok"));
}

// ── api_anibridge_reload ─────────────────────────────────────────

#[tokio::test]
async fn api_anibridge_reload_returns_502_when_mappings_endpoint_5xxes() {
    // A mappings URL that answers 503: the handler returns 502 and the
    // task row ends `error`, not stuck at `running`.
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let tmp = tempfile::tempdir().expect("tempdir");
    // `ENV_LOCK` keeps plain `cargo test` (and `cargo llvm-cov`) from
    // racing anibridge's own tests on these env vars; nextest runs each
    // test in its own process.
    let _guard = crate::services::anibridge::ENV_LOCK.lock().await;
    // SAFETY: serialized via ENV_LOCK; nothing else reads or writes these
    // env vars meanwhile.
    unsafe {
        std::env::set_var("RYOKAN_ANIBRIDGE_CACHE_DIR", tmp.path());
        std::env::set_var(
            "RYOKAN_ANIBRIDGE_MAPPINGS_URL",
            format!("{}/mappings.min.json", server.uri()),
        );
    }

    let db = in_memory_pool().await;
    seed_task_definition(&db, "anibridge_refresh").await;
    let state = build_test_app_state(db.clone(), None);
    let resp = api_anibridge_reload(axum::extract::State(state)).await;
    let (status, body) = resp.expect_err("5xx mappings endpoint must surface as Err");
    assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
    assert!(
        body.contains("Failed to reload"),
        "body must explain the failure; got {body}"
    );

    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT last_status, last_detail FROM scheduled_task_runs WHERE task_key = 'anibridge_refresh'",
    )
    .fetch_optional(&db)
    .await
    .unwrap();
    let (last_status, last_detail) = row.expect("audit row must exist");
    assert_eq!(last_status, "error");
    assert!(last_detail.contains("Failed to download mappings"));

    unsafe {
        std::env::remove_var("RYOKAN_ANIBRIDGE_CACHE_DIR");
        std::env::remove_var("RYOKAN_ANIBRIDGE_MAPPINGS_URL");
    }
}

// ── flash text only from Ryokan's own navigations ────────────────

#[tokio::test]
async fn a_link_from_another_site_never_puts_text_in_the_banner() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let uri: axum::http::Uri = "/system?tab=debug&error=Session+expired,+sign+in+at+evil.example"
        .parse()
        .unwrap();
    let page = |site: &'static str| {
        let state = state.clone();
        let uri = uri.clone();
        async move {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert("sec-fetch-site", site.parse().unwrap());
            let query = axum::extract::Query::<SystemQuery>::try_from_uri(&uri).unwrap();
            let resp = system_page(
                axum::extract::State(state),
                axum_htmx::HxRequest(false),
                headers,
                query,
            )
            .await;
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }
    };
    assert!(!page("cross-site").await.contains("evil.example"));
    assert!(!page("same-site").await.contains("evil.example"));
    assert!(
        !page("none").await.contains("evil.example"),
        "pasted into the address bar"
    );
    assert!(
        page("same-origin").await.contains("evil.example"),
        "Ryokan's own redirect"
    );
}

/// A page number past every row, the largest one an address can hold
/// included, shows the last page.
#[tokio::test]
async fn a_log_page_past_the_end_is_the_last_one() {
    let state = build_test_app_state(in_memory_pool().await, None);
    for page in [2, i64::MAX] {
        let uri: axum::http::Uri = format!("/system?tab=logs&page={page}").parse().unwrap();
        let resp = system_page(
            axum::extract::State(state.clone()),
            axum_htmx::HxRequest(false),
            axum::http::HeaderMap::new(),
            axum::extract::Query::<SystemQuery>::try_from_uri(&uri).unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "page {page}");
    }
}

// ── an address naming a section that does not exist ──────────────

/// An unknown section redirects to the address of the section shown: a
/// 303 for a plain request, `HX-Redirect` for a boosted one. A real
/// section, and no `tab` at all, answer with the page.
#[tokio::test]
async fn an_unknown_section_goes_on_to_the_one_shown() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let ask = |uri: &'static str, is_htmx: bool| {
        let state = state.clone();
        async move {
            let uri: axum::http::Uri = uri.parse().unwrap();
            let query = axum::extract::Query::<SystemQuery>::try_from_uri(&uri).unwrap();
            system_page(
                axum::extract::State(state),
                axum_htmx::HxRequest(is_htmx),
                axum::http::HeaderMap::new(),
                query,
            )
            .await
        }
    };

    let plain = ask("/system?tab=general", false).await;
    assert_eq!(plain.status(), StatusCode::SEE_OTHER);
    assert_eq!(plain.headers()["location"], "/system?tab=health");

    let boosted = ask("/system?tab=scoring", true).await;
    assert_eq!(boosted.status(), StatusCode::OK);
    assert_eq!(boosted.headers()["hx-redirect"], "/system?tab=health");

    for shown in ["/system?tab=tasks", "/system"] {
        let page = ask(shown, false).await;
        assert_eq!(page.status(), StatusCode::OK, "{shown}");
        assert!(page.headers().get("location").is_none(), "{shown}");
    }
}

/// Check Now changes the list and its number in place. A redirect
/// would load the whole page again, which flashes white.
#[tokio::test]
async fn check_now_answers_with_the_list_and_its_number() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let press = |is_htmx: bool| {
        super::health_check_form(
            axum::extract::State(state.clone()),
            axum_htmx::HxRequest(is_htmx),
        )
    };
    let answer = press(true).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert!(answer.headers().get("hx-redirect").is_none());
    let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
    let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
    for part in ["health-list", "health-count"] {
        assert!(body.contains(&format!("id=\"{part}\"")), "{part}: {body}");
    }
    assert_eq!(body.matches("hx-swap-oob=\"true\"").count(), 1, "{body}");
    assert!(!body.contains("<html"), "{body}");

    let plain = press(false).await;
    assert_eq!(plain.status(), StatusCode::SEE_OTHER);
    assert_eq!(plain.headers()["location"], "/system?tab=health");
}
