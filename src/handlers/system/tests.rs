use super::*;

// ── admit_log_event ──────────────────────────────────────────────

fn t0() -> Instant {
    Instant::now()
}

#[test]
fn admit_log_event_admits_under_cap() {
    let mut hits = VecDeque::new();
    let now = t0();
    let window = Duration::from_secs(60);
    let max = 3;
    assert!(admit_log_event(&mut hits, now, window, max));
    assert!(admit_log_event(&mut hits, now, window, max));
    assert!(admit_log_event(&mut hits, now, window, max));
    assert_eq!(hits.len(), 3);
}

#[test]
fn admit_log_event_rejects_at_cap() {
    let mut hits = VecDeque::new();
    let now = t0();
    let window = Duration::from_secs(60);
    let max = 2;
    assert!(admit_log_event(&mut hits, now, window, max));
    assert!(admit_log_event(&mut hits, now, window, max));
    assert!(!admit_log_event(&mut hits, now, window, max));
    // A rejected event is not recorded, or a sustained burst would keep
    // the window full forever.
    assert_eq!(hits.len(), 2);
}

#[test]
fn admit_log_event_drops_expired_timestamps_before_check() {
    let mut hits = VecDeque::new();
    let window = Duration::from_secs(60);
    let max = 2;

    let earlier = t0();
    hits.push_back(earlier);
    hits.push_back(earlier);

    let now = earlier + Duration::from_secs(61);
    assert!(admit_log_event(&mut hits, now, window, max));
    assert_eq!(hits.len(), 1);
}

#[test]
fn admit_log_event_keeps_in_window_timestamps() {
    let mut hits = VecDeque::new();
    let window = Duration::from_secs(60);
    let max = 2;
    let earlier = t0();
    hits.push_back(earlier);

    // The seeded hit still counts half a window later.
    let now = earlier + Duration::from_secs(30);
    assert!(admit_log_event(&mut hits, now, window, max));
    assert!(!admit_log_event(&mut hits, now, window, max));
}

#[test]
fn admit_log_event_zero_max_rejects_everything() {
    // A cap of 0 admits nothing; it is not "no limit".
    let mut hits = VecDeque::new();
    assert!(!admit_log_event(
        &mut hits,
        t0(),
        Duration::from_secs(60),
        0
    ));
    assert!(hits.is_empty());
}

// ── normalize_system_tab ─────────────────────────────────────────

#[test]
fn normalize_system_tab_recognized_values_pass_through() {
    for tab in ["health", "logs", "debug", "rss", "tasks", "review"] {
        assert_eq!(normalize_system_tab(Some(tab.to_string())), tab);
    }
}

#[test]
fn normalize_system_tab_unknown_or_missing_falls_back_to_health() {
    assert_eq!(normalize_system_tab(None), "health");
    assert_eq!(normalize_system_tab(Some("".to_string())), "health");
    assert_eq!(normalize_system_tab(Some("garbage".to_string())), "health");
}

// ── debug_settings_submit ────────────────────────────────────────

#[tokio::test]
async fn a_failed_settings_read_saves_no_debug_settings() {
    // A failed read must not fall back to defaults and save them over
    // the whole config row.
    let db = crate::test_support::in_memory_pool().await;
    let cfg = config::Config {
        media_root: "/media/anime".into(),
        ..config::Config::default()
    };
    config::save_config(&db, &cfg).await.unwrap();
    sqlx::query("UPDATE config SET rss_interval_minutes = 'unreadable'")
        .execute(&db)
        .await
        .unwrap();
    let state = crate::test_support::build_test_app_state(db.clone(), None);
    let Html(page) = debug_settings_submit(
        State(state),
        Form(DebugSettingsForm {
            force_mal_fallback: Some("on".into()),
            force_kitsu_fallback: None,
        }),
    )
    .await;
    assert!(page.contains("nothing was saved"), "{page}");
    let (media_root, mal): (String, bool) =
        sqlx::query_as("SELECT media_root, force_mal_fallback FROM config")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(media_root, "/media/anime");
    assert!(!mal);
}
