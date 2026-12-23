//! End-to-end watch-list sync: a wiremock AniList GraphQL endpoint (via
//! `RYOKAN_ANILIST_API_BASE`), an encrypted `external_accounts` row, and
//! `tick_once`. Covers token decrypt, list fetch, detail batch, series
//! upsert, `metadata_cache` write and monitor mode in one pass. Wiremock
//! rather than a live test, which would need a maintained AniList token
//! and list.

use ryokan::models::external_accounts::{LinkRequest, PROVIDER_ANILIST};
use ryokan::models::monitoring::MonitorMode;
use ryokan::models::{external_accounts, series};
use ryokan::services::anilist;
use ryokan::services::external_sync;
use ryokan::test_support::{build_test_app_state, in_memory_pool};
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serializes the tests here around the process-wide
/// `RYOKAN_ANILIST_API_BASE`: under plain `cargo test` (nextest gives
/// each test its own process) they would hit each other's mock.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// AL `MediaListCollection` response: one entry, status CURRENT
/// (Watching), AL id 999, no custom lists.
fn media_list_collection_response() -> serde_json::Value {
    json!({
        "data": {
            "MediaListCollection": {
                "lists": [
                    {
                        "isCustomList": false,
                        "entries": [
                            {
                                "mediaId": 999,
                                "status": "CURRENT",
                                "progress": 4,
                                "score": 8.5,
                                "updatedAt": 1_700_000_000_i64,
                                "notes": "",
                                "customLists": {}
                            }
                        ]
                    }
                ],
                "user": {
                    "mediaListOptions": {
                        "scoreFormat": "POINT_10_DECIMAL"
                    }
                }
            }
        }
    })
}

/// AL detail-batch response for `Page.media`, with only the fields
/// `AnimeDetail` requires.
fn page_media_response() -> serde_json::Value {
    json!({
        "data": {
            "Page": {
                "media": [
                    {
                        "id": 999,
                        "idMal": 12345,
                        "title": {
                            "romaji": "Test Series",
                            "english": "Test Series",
                            "native": "テストシリーズ"
                        },
                        "synonyms": [],
                        "coverImage": {
                            "large": "https://example/cover.jpg",
                            "extraLarge": "https://example/cover-xl.jpg"
                        },
                        "bannerImage": "https://example/banner.jpg",
                        "format": "TV",
                        "status": "RELEASING",
                        "episodes": 12,
                        "duration": 24,
                        "season": "SPRING",
                        "seasonYear": 2024,
                        "endDate": { "year": null },
                        "description": "An example series for the e2e test.",
                        "genres": ["Action"],
                        "averageScore": 80,
                        "nextAiringEpisode": null,
                        "streamingEpisodes": [],
                        "relations": { "edges": [] }
                    }
                ]
            }
        }
    })
}

#[tokio::test]
async fn watch_list_sync_imports_series_with_resolved_monitor_mode() {
    let _gate = ENV_LOCK.lock().await;
    // SAFETY: the env var set below is guarded by `ENV_LOCK`, held by
    // every test here.
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;

    // Two POSTs, told apart by body: the watch-list fetch
    // (`MediaListCollection`) and the detail batch (`Page(perPage`).
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("MediaListCollection"))
        .respond_with(ResponseTemplate::new(200).set_body_json(media_list_collection_response()))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Page(perPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page_media_response()))
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);

    // `link()` encrypts the tokens; `provider_user_id` is whose list
    // the sync fetches.
    external_accounts::link(
        &db,
        LinkRequest {
            provider: PROVIDER_ANILIST.to_string(),
            provider_user_id: "42".to_string(),
            username: "e2e_user".to_string(),
            access_token: "fake-al-access-token".to_string(),
            refresh_token: String::new(),
            access_token_expires_at: None,
            score_format: "POINT_10".to_string(),
        },
    )
    .await
    .expect("seed external account");

    let summary = external_sync::tick_once(&state)
        .await
        .expect("tick_once should succeed against the wiremock fixture");
    assert!(
        summary.contains("created 1"),
        "summary should report one created series, got: {summary}"
    );

    let row = series::get_by_anilist_id(&db, 999)
        .await
        .expect("series query")
        .expect("series row should exist after sync");
    assert_eq!(row.anilist_id, 999);
    assert_eq!(row.mal_id, Some(12345));
    assert_eq!(row.title_english, "Test Series");
    assert_eq!(row.format, "TV");
    assert_eq!(row.status, "RELEASING");
    assert_eq!(row.episodes, Some(12));

    // CURRENT with skip_already_watched=false (the seed default) gives
    // monitor_mode "all".
    assert_eq!(
        row.monitor_mode,
        MonitorMode::All.as_str(),
        "Watching status without skip-already-watched must map to All"
    );

    let cached = ryokan::models::metadata_cache::get_by_series_id(&db, row.id)
        .await
        .expect("metadata_cache query")
        .expect("metadata_cache row should exist");
    assert_eq!(cached.detail.id, 999);
    assert_eq!(cached.detail.title_english, "Test Series");

    // Cursor stamped on success, so the next tick skips these entries.
    let acct = external_accounts::get_current(&db)
        .await
        .expect("get_current")
        .expect("linked account should still exist");
    assert!(
        acct.list_last_synced_at.unwrap_or(0) > 0,
        "list_last_synced_at must advance on a successful tick"
    );
    assert!(
        acct.list_full_resync_at.unwrap_or(0) > 0,
        "first sync is a full sync; list_full_resync_at must also advance"
    );
    // Every tick stores the list's score format (the fixture's
    // POINT_10_DECIMAL over the seed's POINT_10), so a change on AniList
    // after linking takes effect.
    assert_eq!(
        acct.score_format, "POINT_10_DECIMAL",
        "sync must refresh score_format from the AL response"
    );

    assert_eq!(row.user_score, Some(8.5));
    let formatted =
        ryokan::services::user_score::format_user_score(row.user_score, &acct.score_format);
    let html = formatted
        .as_ref()
        .expect("badge should render")
        .render_html();
    assert_eq!(html, "8.5");

    // A successful tick clears `last_sync_auth_failed`, or the "Re-link
    // required" banner would stay up for good.
    external_accounts::update_last_sync_auth_failed(&db, acct.id, true)
        .await
        .expect("pre-flip last_sync_auth_failed for the regression guard");
    external_sync::tick_once(&state)
        .await
        .expect("second tick should succeed against the wiremock fixture");
    let acct_after = external_accounts::get_current(&db)
        .await
        .expect("get_current after second tick")
        .expect("linked account should still exist after second tick");
    assert!(
        !acct_after.last_sync_auth_failed,
        "successful tick must clear last_sync_auth_failed"
    );

    // Clear the override for later tests in this process.
    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// An OAuth-shaped HTTP 400 for a revoked or malformed token (rather than
/// AniList's usual GraphQL `errors[]`) counts as an auth rejection and
/// sets the "Re-link required" flag. Read as "AniList unavailable" it
/// would be treated as transient.
#[tokio::test]
async fn watch_list_sync_flips_auth_failed_on_400_invalid_token_response() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(400).set_body_string(
            r#"{"error":"invalid_token","error_description":"The access token is invalid"}"#,
        ))
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    external_accounts::link(
        &db,
        LinkRequest {
            provider: PROVIDER_ANILIST.to_string(),
            provider_user_id: "42".to_string(),
            username: "e2e_user".to_string(),
            access_token: "fake-al-access-token".to_string(),
            refresh_token: String::new(),
            access_token_expires_at: None,
            score_format: "POINT_10".to_string(),
        },
    )
    .await
    .expect("seed external account");

    let err = external_sync::tick_once(&state)
        .await
        .expect_err("400 + invalid_token must surface as Err");
    assert!(
        err.contains("AniList rejected the watch-list token"),
        "error string must carry the auth-rejection prefix so is_auth_rejection() matches; got: {err}"
    );
    assert!(
        err.contains("invalid_token"),
        "error must surface the OAuth error code for operator log; got: {err}"
    );

    let acct = external_accounts::get_current(&db)
        .await
        .expect("get_current")
        .expect("linked account should still exist");
    assert!(
        acct.last_sync_auth_failed,
        "auth-rejection 400 must flip last_sync_auth_failed; without this the Settings badge never fires"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// The re-link notification fires once per failure cycle, not on every
/// rejected tick (`!was_already_failed && write_ok` in
/// `services/external_sync`), or a dead token would ping on every retry.
/// Half 1 starts with the flag set and expects no notification; half 2
/// starts clear and expects exactly one, so a wiring bug that drops every
/// notification can't pass half 1.
#[tokio::test]
async fn watch_list_sync_emits_relink_notification_only_on_false_to_true_transition() {
    let _gate = ENV_LOCK.lock().await;
    use async_trait::async_trait;
    use ryokan::services::notifications::{NotificationEvent, NotificationProvider, SendError};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `NotificationProvider` that records every dispatch. (The crate's
    /// own mock is `cfg(test)`, out of reach here.)
    struct RecordingProvider {
        sent: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl NotificationProvider for RecordingProvider {
        fn id(&self) -> i64 {
            1
        }
        fn name(&self) -> &str {
            "recorder"
        }
        fn kind(&self) -> &'static str {
            "test"
        }
        async fn send(&self, _event: &NotificationEvent) -> Result<(), SendError> {
            self.sent.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    // ---- Half 1: flag pre-flipped → no emit on this tick. ----
    {
        anilist::reset_state_for_tests();
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":"invalid_token","error_description":"The access token is invalid"}"#,
            ))
            .mount(&mock)
            .await;
        unsafe {
            std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        }

        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        external_accounts::link(
            &db,
            LinkRequest {
                provider: PROVIDER_ANILIST.to_string(),
                provider_user_id: "42".to_string(),
                username: "e2e_user".to_string(),
                access_token: "fake-al-access-token".to_string(),
                refresh_token: String::new(),
                access_token_expires_at: None,
                score_format: "POINT_10".to_string(),
            },
        )
        .await
        .expect("seed external account");
        // A second failure in the same cycle.
        let acct_id = external_accounts::get_current(&db)
            .await
            .expect("get_current")
            .expect("linked account")
            .id;
        external_accounts::update_last_sync_auth_failed(&db, acct_id, true)
            .await
            .expect("pre-flip flag");

        // Enable the event, so a default-deny can't make this pass.
        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json) \
             VALUES (1, 'recorder', 'test', 1, '{}')",
        )
        .execute(&db)
        .await
        .expect("seed provider row");
        ryokan::services::notifications::store::seed_default_matrix(&db, 1)
            .await
            .expect("seed matrix");

        let sent = Arc::new(AtomicUsize::new(0));
        let providers: Vec<Arc<dyn NotificationProvider>> =
            vec![Arc::new(RecordingProvider { sent: sent.clone() })];
        *state.notification_providers.write().await = Arc::new(providers);

        let _ = external_sync::tick_once(&state)
            .await
            .expect_err("tick must still surface the auth-rejection Err");

        // Dispatch is spawned; give it a moment to land.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        assert_eq!(
            sent.load(Ordering::SeqCst),
            0,
            "transition gate must suppress the duplicate notification \
             when last_sync_auth_failed was already true entering the tick"
        );

        unsafe {
            std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        }
        anilist::reset_state_for_tests();
    }

    // ---- Half 2: fresh-fail cycle (flag starts false) → exactly one emit. ----
    {
        anilist::reset_state_for_tests();
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":"invalid_token","error_description":"The access token is invalid"}"#,
            ))
            .mount(&mock)
            .await;
        unsafe {
            std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        }

        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        external_accounts::link(
            &db,
            LinkRequest {
                provider: PROVIDER_ANILIST.to_string(),
                provider_user_id: "42".to_string(),
                username: "e2e_user".to_string(),
                access_token: "fake-al-access-token".to_string(),
                refresh_token: String::new(),
                access_token_expires_at: None,
                score_format: "POINT_10".to_string(),
            },
        )
        .await
        .expect("seed external account");
        // Flag left clear: the first rejection of a cycle.

        sqlx::query(
            "INSERT INTO notification_providers (id, name, kind, enabled, config_json) \
             VALUES (1, 'recorder', 'test', 1, '{}')",
        )
        .execute(&db)
        .await
        .expect("seed provider row");
        ryokan::services::notifications::store::seed_default_matrix(&db, 1)
            .await
            .expect("seed matrix");

        let sent = Arc::new(AtomicUsize::new(0));
        let providers: Vec<Arc<dyn NotificationProvider>> =
            vec![Arc::new(RecordingProvider { sent: sent.clone() })];
        *state.notification_providers.write().await = Arc::new(providers);

        let _ = external_sync::tick_once(&state)
            .await
            .expect_err("tick must still surface the auth-rejection Err");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        assert_eq!(
            sent.load(Ordering::SeqCst),
            1,
            "fresh-fail cycle (flag starts false) must emit exactly once \
             — without this assertion the half-1 zero-emit pass could be \
             a false-positive caused by a wiring regression that suppresses \
             every emit"
        );

        let acct = external_accounts::get_current(&db)
            .await
            .expect("get_current")
            .expect("linked account");
        assert!(
            acct.last_sync_auth_failed,
            "the gate that emits also writes the flag — both must hold together"
        );

        unsafe {
            std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        }
        anilist::reset_state_for_tests();
    }
}

/// A successful sync after a re-link clears `last_sync_auth_failed`.
/// Without it, the next dead token would look like the same failure
/// cycle and never notify.
#[tokio::test]
async fn watch_list_sync_clears_auth_failed_flag_on_successful_tick() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "MediaListCollection": {
                    "lists": [],
                    "user": {
                        "mediaListOptions": {"scoreFormat": "POINT_10"}
                    }
                }
            }
        })))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    external_accounts::link(
        &db,
        LinkRequest {
            provider: PROVIDER_ANILIST.to_string(),
            provider_user_id: "42".to_string(),
            username: "e2e_user".to_string(),
            access_token: "fake-al-access-token".to_string(),
            refresh_token: String::new(),
            access_token_expires_at: None,
            score_format: "POINT_10".to_string(),
        },
    )
    .await
    .expect("seed external account");
    // Still set from the failed ticks before the re-link.
    let acct_id = external_accounts::get_current(&db)
        .await
        .unwrap()
        .unwrap()
        .id;
    external_accounts::update_last_sync_auth_failed(&db, acct_id, true)
        .await
        .expect("pre-flip flag");

    external_sync::tick_once(&state).await.expect("sync ok");

    let acct = external_accounts::get_current(&db)
        .await
        .expect("get_current")
        .expect("linked account");
    assert!(
        !acct.last_sync_auth_failed,
        "successful tick after a prior auth-rejection must clear last_sync_auth_failed; \
         without the clear, the next dead-token cycle silently re-uses the previous \
         transition gate state and never re-emits the re-link notification"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// One list entry of [`mount_watch_list`]: `(AniList id, updatedAt)`.
type Listed = (i64, i64);

/// A Watching list of `listed`, and a detail batch that answers with the
/// `known` ids only.
async fn mount_watch_list(mock: &MockServer, listed: &[Listed], known: &[i64]) {
    mock.reset().await;
    let entries: Vec<serde_json::Value> = listed
        .iter()
        .map(|(id, updated_at)| {
            json!({
                "mediaId": id,
                "status": "CURRENT",
                "progress": 0,
                "score": 0,
                "updatedAt": updated_at,
                "notes": "",
                "customLists": {}
            })
        })
        .collect();
    let mut list = media_list_collection_response();
    list["data"]["MediaListCollection"]["lists"][0]["entries"] = json!(entries);
    let media: Vec<serde_json::Value> = known
        .iter()
        .map(|id| {
            let mut node = page_media_response()["data"]["Page"]["media"][0].clone();
            node["id"] = json!(id);
            node["idMal"] = json!(null);
            node["title"]["romaji"] = json!(format!("Entry {id}"));
            node["title"]["english"] = json!(format!("Entry {id}"));
            node["coverImage"] = json!({ "large": null, "extraLarge": null });
            node["bannerImage"] = json!(null);
            node
        })
        .collect();
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("MediaListCollection"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list))
        .mount(mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Page(perPage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "Page": { "media": media } } })),
        )
        .mount(mock)
        .await;
}

/// An entry that failed is tried again by the next delta pass, though the
/// cursor has moved past it. The entries that didn't fail stay behind the
/// cursor: a series removed from the library in between is not added again
/// by the retry.
#[tokio::test]
async fn a_failed_entry_is_retried_by_the_next_delta_pass_and_nothing_else_is() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    external_accounts::link(
        &db,
        LinkRequest {
            provider: PROVIDER_ANILIST.to_string(),
            provider_user_id: "42".to_string(),
            username: "e2e_user".to_string(),
            access_token: "fake-al-access-token".to_string(),
            refresh_token: String::new(),
            access_token_expires_at: None,
            score_format: "POINT_10".to_string(),
        },
    )
    .await
    .expect("seed external account");

    const FAILS: i64 = 999;
    const FINE: i64 = 1000;
    let listed = [(FAILS, 1_700_000_000), (FINE, 1_700_000_500)];
    mount_watch_list(&mock, &listed, &[FINE]).await;
    let first = external_sync::tick_once(&state).await.expect("first pass");
    assert!(
        first.contains("created 1") && first.contains("failed 1"),
        "{first}"
    );
    let stamped = external_accounts::get_current(&db)
        .await
        .unwrap()
        .unwrap()
        .list_last_synced_at;
    assert!(
        stamped.is_some_and(|t| t > 1_700_000_500),
        "Settings shows this as the last sync"
    );

    let fine = series::get_by_anilist_id(&db, FINE).await.unwrap().unwrap();
    series::remove(&db, fine.id).await.expect("remove series");

    mount_watch_list(&mock, &listed, &[FAILS, FINE]).await;
    anilist::reset_state_for_tests();
    let second = external_sync::tick_once(&state).await.expect("second pass");
    let retried = series::get_by_anilist_id(&db, FAILS).await.unwrap();
    let removed = series::get_by_anilist_id(&db, FINE).await.unwrap();
    let third = external_sync::tick_once(&state).await.expect("third pass");
    let unchanged = series::get_by_anilist_id(&db, FAILS).await.unwrap();

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
    assert!(
        retried.is_some(),
        "the entry that failed was not retried; first: {first}; second: {second}"
    );
    assert!(second.contains("[delta]"), "{second}");
    assert!(removed.is_none(), "added a removed series again: {second}");
    assert!(third.contains("kept 0"), "retried once it is in: {third}");
    assert_eq!(
        unchanged.map(|row| row.monitor_mode).as_deref(),
        Some(MonitorMode::All.as_str()),
        "read as taken off the list: {third}"
    );
}

/// A Plan to Watch entry the AniList mappings don't have yet is added from
/// MAL data. When the MAL provider throttles that, the next delta pass
/// tries the entry again. `tick_once` can't run a MAL list here (its address
/// is fixed), so this drives the steps it takes.
#[tokio::test]
async fn a_mal_entry_the_provider_throttled_is_added_by_the_next_delta_pass() {
    use external_sync::{FailedEntries, NormalizedStatus, SyncEntry};
    let _gate = ENV_LOCK.lock().await;
    ryokan::services::jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).set_body_string("Too Many Requests"))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9");
        std::env::set_var("RYOKAN_KITSU_API_BASE", "http://127.0.0.1:9");
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    const MAL_ID: i64 = 7_930_001;
    let list = || {
        vec![SyncEntry {
            provider: external_accounts::PROVIDER_MAL.to_string(),
            provider_media_id: MAL_ID,
            anilist_id: -MAL_ID,
            status: NormalizedStatus::Planning,
            progress: 0,
            score: 0.0,
            updated_at: 1_700_000_000,
            custom_lists: Vec::new(),
            hidden: false,
        }]
    };
    let listed = std::collections::HashSet::from([MAL_ID]);
    let prefs = external_accounts::ImportPreferences {
        import_watching: true,
        import_planning: true,
        import_paused: false,
        import_dropped: false,
        import_completed: false,
        skip_already_watched: false,
    };
    let db = in_memory_pool().await;
    let first_at = 1_700_000_600;
    let mut failed = FailedEntries::default();
    let first = external_sync::merge_jikan_fallback_entries(&db, &list(), &prefs, None).await;
    failed.record_pass(&listed, &list(), &first, first_at);

    mock.reset().await;
    ryokan::services::jikan::reset_state_for_tests().await;
    Mock::given(method("GET"))
        .and(path(format!("/anime/{MAL_ID}/full")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "mal_id": MAL_ID,
            "title": "Announced Show",
            "type": "TV",
            "status": "Not yet aired",
            "relations": []
        } })))
        .mount(&mock)
        .await;
    let next_at = first_at + 900;
    let kept = external_sync::drop_entries_before_cursor(list(), Some(first_at), &failed, next_at);
    let second = external_sync::merge_jikan_fallback_entries(&db, &kept, &prefs, None).await;
    failed.record_pass(&listed, &kept, &second, next_at);

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
    }
    ryokan::services::jikan::reset_state_for_tests().await;
    assert_eq!((first.created, first.failed.len()), (0, 1), "{first:?}");
    assert_eq!((second.created, second.failed.len()), (1, 0), "{second:?}");
    assert_eq!(failed, FailedEntries::default(), "it is in: nothing left");
}

/// Updated after every pass a test runs, so a delta keeps the entry.
const JUST_EDITED: i64 = 4_000_000_000;

/// The entry of [`media_list_collection_response`] with `status`, filed in
/// the custom list "Airing". With "Hide from status lists" ticked, AniList
/// returns it in that list's bucket alone.
fn list_with_a_custom_list(status: &str, hidden: bool) -> serde_json::Value {
    let entry = json!({
        "mediaId": 999,
        "status": status,
        "progress": 5,
        "score": 8.5,
        "updatedAt": JUST_EDITED,
        "notes": "",
        "customLists": { "Airing": true }
    });
    let mut list = media_list_collection_response();
    list["data"]["MediaListCollection"]["lists"] = json!([
        { "name": "Airing", "isCustomList": true, "entries": [entry] },
        {
            "name": "Watching",
            "isCustomList": false,
            "entries": if hidden { json!([]) } else { json!([entry]) }
        },
    ]);
    list
}

/// Has `mock` serve `list` as the user's list from here on.
async fn serve_list(mock: &MockServer, list: serde_json::Value) {
    mock.reset().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("MediaListCollection"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list))
        .mount(mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Page(perPage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page_media_response()))
        .mount(mock)
        .await;
    anilist::reset_state_for_tests();
}

async fn link_anilist(db: &sqlx::SqlitePool) {
    external_accounts::link(
        db,
        LinkRequest {
            provider: PROVIDER_ANILIST.to_string(),
            provider_user_id: "42".to_string(),
            username: "e2e_user".to_string(),
            access_token: "fake-al-access-token".to_string(),
            refresh_token: String::new(),
            access_token_expires_at: None,
            score_format: "POINT_10".to_string(),
        },
    )
    .await
    .expect("seed external account");
}

/// The monitor mode of the series of AniList id 999, `None` when it isn't
/// in the library.
async fn mode_of_999(db: &sqlx::SqlitePool) -> Option<String> {
    series::get_by_anilist_id(db, 999)
        .await
        .unwrap()
        .map(|row| row.monitor_mode)
}

/// A series in the library whose entry the user hides from the status lists
/// follows the entry as before. Only taking it off the list is a removal.
#[tokio::test]
async fn hiding_an_entry_from_the_status_lists_is_not_a_removal() {
    let _gate = ENV_LOCK.lock().await;
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    link_anilist(&db).await;
    let all = Some(MonitorMode::All.as_str().to_string());
    let none = Some(MonitorMode::None.as_str().to_string());

    serve_list(&mock, media_list_collection_response()).await;
    external_sync::tick_once(&state).await.expect("first sync");
    let added = mode_of_999(&db).await;

    // "Sync now", a full pass: the one that looks for removals.
    serve_list(&mock, list_with_a_custom_list("CURRENT", true)).await;
    let hidden = external_sync::tick_once_or_busy(&state).await.unwrap();
    let while_hidden = mode_of_999(&db).await;

    serve_list(&mock, list_with_a_custom_list("DROPPED", true)).await;
    let dropped = external_sync::tick_once(&state).await.unwrap();
    let after_drop = mode_of_999(&db).await;

    serve_list(&mock, list_with_a_custom_list("CURRENT", true)).await;
    external_sync::tick_once(&state).await.unwrap();
    let watched_again = mode_of_999(&db).await;

    let mut gone = list_with_a_custom_list("CURRENT", true);
    gone["data"]["MediaListCollection"]["lists"][0]["entries"] = json!([]);
    serve_list(&mock, gone).await;
    let removed = external_sync::tick_once_or_busy(&state).await.unwrap();
    let after_removal = mode_of_999(&db).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
    assert_eq!(added, all);
    assert_eq!(while_hidden, all, "{hidden}");
    assert!(hidden.contains("removed-from-list 0"), "{hidden}");
    assert!(hidden.contains("hidden 0"), "none was left out: {hidden}");
    assert!(dropped.contains("[delta]"), "{dropped}");
    assert_eq!(after_drop, none, "{dropped}");
    assert_eq!(watched_again, all);
    assert_eq!(after_removal, none, "{removed}");
}

/// An entry hidden from the status lists never adds its series, whatever
/// starts the pass. Shown again, it is added like a new one.
#[tokio::test]
async fn an_entry_hidden_from_the_status_lists_adds_nothing_until_it_is_shown() {
    let _gate = ENV_LOCK.lock().await;
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    link_anilist(&db).await;

    serve_list(&mock, list_with_a_custom_list("CURRENT", true)).await;
    let first = external_sync::tick_once(&state).await.expect("first sync");
    let delta = external_sync::tick_once(&state).await.expect("delta");
    let full = external_sync::tick_once_or_busy(&state)
        .await
        .expect("sync now");
    external_sync::sync_after_choice(&state).await;
    let while_hidden = mode_of_999(&db).await;
    let logged: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE message LIKE '%1 hidden from the status lists%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();

    serve_list(&mock, list_with_a_custom_list("CURRENT", false)).await;
    let shown = external_sync::tick_once(&state).await.expect("delta");
    let once_shown = mode_of_999(&db).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
    for (pass, kind) in [
        (&first, "[full-resync]"),
        (&delta, "[delta]"),
        (&full, "[full-resync]"),
    ] {
        assert!(pass.contains(kind), "{pass}");
        assert!(pass.contains("created 0"), "{pass}");
        assert!(pass.contains("hidden 1"), "{pass}");
    }
    assert_eq!(while_hidden, None);
    assert_eq!(logged, 4, "one line a pass says how many were left out");
    assert!(shown.contains("[delta]"), "{shown}");
    assert_eq!(
        once_shown,
        Some(MonitorMode::All.as_str().to_string()),
        "{shown}"
    );
}
