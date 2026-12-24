use super::*;

use crate::models::external_accounts;
use crate::models::monitoring::MonitorMode;
use crate::models::series;
use crate::models::series_custom_lists;
use crate::services::{anibridge, anilist, jikan, mal};
use std::collections::HashMap;

/// The anibridge cache is process-global: the resolver tests hold this for
/// their whole seed, lookup, clear sequence.
static ANIBRIDGE_CACHE_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn prefs_default() -> ImportPreferences {
    // Watching and Planning on: a fresh install's defaults.
    ImportPreferences {
        import_watching: true,
        import_planning: true,
        import_paused: false,
        import_dropped: false,
        import_completed: false,
        skip_already_watched: false,
    }
}

fn prefs_with_skip_already_watched() -> ImportPreferences {
    ImportPreferences {
        skip_already_watched: true,
        ..prefs_default()
    }
}

#[test]
fn anilist_status_strings_map_to_normalized() {
    assert_eq!(
        NormalizedStatus::from_anilist("CURRENT"),
        NormalizedStatus::Watching
    );
    assert_eq!(
        NormalizedStatus::from_anilist("PLANNING"),
        NormalizedStatus::Planning
    );
    assert_eq!(
        NormalizedStatus::from_anilist("PAUSED"),
        NormalizedStatus::Paused
    );
    assert_eq!(
        NormalizedStatus::from_anilist("DROPPED"),
        NormalizedStatus::Dropped
    );
    assert_eq!(
        NormalizedStatus::from_anilist("COMPLETED"),
        NormalizedStatus::Completed
    );
    assert_eq!(
        NormalizedStatus::from_anilist("REPEATING"),
        NormalizedStatus::Repeating
    );
    // Unknown values read as Planning.
    assert_eq!(
        NormalizedStatus::from_anilist("hypothetical_new_value"),
        NormalizedStatus::Planning
    );
}

#[test]
fn mal_status_strings_map_to_normalized() {
    assert_eq!(
        NormalizedStatus::from_mal("watching"),
        NormalizedStatus::Watching
    );
    assert_eq!(
        NormalizedStatus::from_mal("plan_to_watch"),
        NormalizedStatus::Planning
    );
    assert_eq!(
        NormalizedStatus::from_mal("on_hold"),
        NormalizedStatus::Paused
    );
    assert_eq!(
        NormalizedStatus::from_mal("dropped"),
        NormalizedStatus::Dropped
    );
    assert_eq!(
        NormalizedStatus::from_mal("completed"),
        NormalizedStatus::Completed
    );
    // MAL has no `repeating`; unknown strings read as Planning.
    assert_eq!(
        NormalizedStatus::from_mal("garbage"),
        NormalizedStatus::Planning
    );
}

#[test]
fn monitor_mode_for_status_follows_the_owners_mapping() {
    for status in [
        NormalizedStatus::Watching,
        NormalizedStatus::Repeating,
        NormalizedStatus::Planning,
    ] {
        assert_eq!(
            monitor_mode_for(status, false),
            MonitorMode::All,
            "{status:?}"
        );
    }
    for status in [
        NormalizedStatus::Paused,
        NormalizedStatus::Dropped,
        NormalizedStatus::Completed,
    ] {
        assert_eq!(
            monitor_mode_for(status, false),
            MonitorMode::None,
            "{status:?}"
        );
    }
}

#[test]
fn skip_already_watched_flips_only_watching_to_future() {
    // Of a show being watched elsewhere the user wants new episodes, not the
    // back catalog. Nothing of a planned show has been watched, so Planning
    // stays `all`.
    assert_eq!(
        monitor_mode_for(NormalizedStatus::Watching, true),
        MonitorMode::Future
    );
    assert_eq!(
        monitor_mode_for(NormalizedStatus::Repeating, true),
        MonitorMode::Future
    );
    assert_eq!(
        monitor_mode_for(NormalizedStatus::Planning, true),
        MonitorMode::All
    );
    for status in [
        NormalizedStatus::Paused,
        NormalizedStatus::Dropped,
        NormalizedStatus::Completed,
    ] {
        assert_eq!(
            monitor_mode_for(status, true),
            MonitorMode::None,
            "{status:?}"
        );
    }
}

#[test]
fn import_status_filters_by_per_list_preferences() {
    let prefs = prefs_default();
    assert!(import_status(NormalizedStatus::Watching, &prefs));
    assert!(import_status(NormalizedStatus::Repeating, &prefs));
    assert!(import_status(NormalizedStatus::Planning, &prefs));
    assert!(!import_status(NormalizedStatus::Paused, &prefs));
    assert!(!import_status(NormalizedStatus::Dropped, &prefs));
    assert!(!import_status(NormalizedStatus::Completed, &prefs));

    let mut prefs = prefs;
    prefs.import_watching = false;
    prefs.import_completed = true;
    assert!(!import_status(NormalizedStatus::Watching, &prefs));
    assert!(import_status(NormalizedStatus::Completed, &prefs));
    // Repeating shares Watching's flag.
    assert!(!import_status(NormalizedStatus::Repeating, &prefs));
}

fn al_entry(media_id: i64, status: &str) -> anilist::AniListMediaListEntry {
    anilist::AniListMediaListEntry {
        media_id,
        status: status.to_string(),
        progress: 0,
        score: 0.0,
        updated_at: 0,
        notes: String::new(),
        custom_lists: Vec::new(),
        hidden: false,
    }
}

#[test]
fn entries_from_anilist_passes_all_statuses_through_unfiltered() {
    // Conversion doesn't filter by import preferences: existing series must
    // follow a status change even when that status's import is off.
    let raw = vec![
        al_entry(1, "CURRENT"),
        al_entry(2, "PLANNING"),
        al_entry(3, "DROPPED"),
        al_entry(4, "COMPLETED"),
    ];
    let entries = entries_from_anilist(raw);
    assert_eq!(entries.len(), 4, "no filter at conversion time");
    assert_eq!(entries[0].provider_media_id, 1);
    assert_eq!(
        entries[0].anilist_id, 1,
        "AL provider_media_id == anilist_id"
    );
    assert_eq!(entries[0].status, NormalizedStatus::Watching);
    assert_eq!(entries[2].status, NormalizedStatus::Dropped);
    assert_eq!(entries[3].status, NormalizedStatus::Completed);
}

fn mal_entry(media_id: i64, status: &str) -> mal::MalAnimeListEntry {
    mal::MalAnimeListEntry {
        media_id,
        status: status.to_string(),
        progress: 0,
        score: 0.0,
        updated_at: 0,
    }
}

#[test]
fn entries_from_mal_leaves_anilist_id_at_zero_for_resolution() {
    // MAL entries stay at 0 until resolution, so a skipped resolution shows
    // as a plainly broken id.
    let raw = vec![mal_entry(101, "watching"), mal_entry(102, "plan_to_watch")];
    let entries = entries_from_mal(raw);
    assert_eq!(entries.len(), 2);
    for e in &entries {
        assert_eq!(e.anilist_id, 0, "MAL anilist_id is 0 pre-resolution");
        assert_eq!(e.provider, external_accounts::PROVIDER_MAL);
    }
}

fn make_detail(id: i64, title_english: &str, format: &str, status: &str) -> anilist::AnimeDetail {
    anilist::AnimeDetail {
        is_adult: false,
        id,
        id_mal: None,
        title_romaji: title_english.to_string(),
        title_english: title_english.to_string(),
        title_native: title_english.to_string(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: format.to_string(),
        status: status.to_string(),
        status_display: status.to_string(),
        episodes: Some(12),
        duration: None,
        season: String::new(),
        season_year: None,
        end_year: None,
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: Vec::new(),
        streaming_episodes: Vec::new(),
        relations: Vec::new(),
    }
}

fn entry(provider: &str, anilist_id: i64, status: NormalizedStatus) -> SyncEntry {
    SyncEntry {
        provider: provider.to_string(),
        provider_media_id: anilist_id.unsigned_abs() as i64,
        anilist_id,
        status,
        progress: 0,
        score: 0.0,
        updated_at: 0,
        custom_lists: Vec::new(),
        hidden: false,
    }
}

// ── Delta cursor / full-resync helpers ────────────────────────

#[test]
fn should_full_resync_when_no_cursor_at_all() {
    // Fresh link: the first sync is full.
    assert!(should_full_resync(None, None, 1_700_000_000));
}

#[test]
fn should_full_resync_when_only_full_resync_missing() {
    // Cursor set but no full resync on record: run one.
    assert!(should_full_resync(Some(1_700_000_000), None, 1_700_000_001));
}

#[test]
fn should_full_resync_after_seven_day_window() {
    let now = 2_000_000_000;
    let just_under = now - FULL_RESYNC_INTERVAL_SECS + 1;
    let exactly = now - FULL_RESYNC_INTERVAL_SECS;
    let beyond = now - FULL_RESYNC_INTERVAL_SECS - 1;
    assert!(
        !should_full_resync(Some(just_under), Some(just_under), now),
        "below threshold → delta"
    );
    assert!(
        should_full_resync(Some(exactly), Some(exactly), now),
        "exactly at threshold → full (>= boundary)"
    );
    assert!(
        should_full_resync(Some(beyond), Some(beyond), now),
        "past threshold → full"
    );
}

#[test]
fn drop_entries_before_cursor_passes_all_when_cursor_missing() {
    let mk = |ts| SyncEntry {
        provider: external_accounts::PROVIDER_ANILIST.to_string(),
        provider_media_id: ts,
        anilist_id: ts,
        status: NormalizedStatus::Watching,
        progress: 0,
        score: 0.0,
        updated_at: ts,
        custom_lists: Vec::new(),
        hidden: false,
    };
    let entries = vec![mk(1), mk(2), mk(3)];
    let kept = drop_entries_before_cursor(entries, None, &FailedEntries::default(), 0);
    assert_eq!(kept.len(), 3);
}

/// A failed entry is due at the next pass, then waits as long again as it
/// has been failing. A pass that didn't try it keeps it; one that merged it,
/// or a list it is no longer on, drops it.
#[test]
fn a_failed_entry_backs_off_until_it_merges_or_leaves_the_list() {
    // MAL ids, unmapped: the merge reports the sentinel, the list the id.
    let mk = |mal_id: i64| SyncEntry {
        provider_media_id: mal_id,
        ..entry(
            external_accounts::PROVIDER_MAL,
            -mal_id,
            NormalizedStatus::Planning,
        )
    };
    let failing = |ids: &[i64]| MergeOutcome {
        failed: ids
            .iter()
            .map(|id| (-id, "Jikan rate-limited".to_string()))
            .collect(),
        ..Default::default()
    };
    let listed = std::collections::HashSet::from([1, 2]);
    // Everything on the list is older than the cursor.
    let kept = |failed: &FailedEntries, now: i64| -> Vec<i64> {
        drop_entries_before_cursor(vec![mk(1), mk(2)], Some(i64::MAX), failed, now)
            .iter()
            .map(|e| e.provider_media_id)
            .collect()
    };
    const T0: i64 = 1_700_000_000;

    let mut failed = FailedEntries::default();
    assert_eq!(failed.to_json(), "");
    failed.record_pass(&listed, &[mk(1), mk(2)], &failing(&[1]), T0);
    assert_eq!(kept(&failed, T0), [1]);

    // Failing for 900 s: not due for another 900.
    failed.record_pass(&listed, &[mk(1)], &failing(&[1]), T0 + 900);
    assert_eq!(kept(&failed, T0 + 1799), Vec::<i64>::new());
    // A pass with nothing to merge leaves it waiting.
    failed.record_pass(&listed, &[], &failing(&[]), T0 + 1799);
    assert_eq!(kept(&failed, T0 + 1800), [1]);
    failed.record_pass(&listed, &[mk(1)], &failing(&[1]), T0 + 1800);
    assert_eq!(kept(&failed, T0 + 3599), Vec::<i64>::new());
    assert_eq!(kept(&failed, T0 + 3600), [1]);

    // What the account row stores reads back.
    assert_eq!(FailedEntries::from_json(&failed.to_json()), failed);
    assert_eq!(FailedEntries::from_json(""), FailedEntries::default());

    let mut merged = failed.clone();
    merged.record_pass(&listed, &[mk(1)], &failing(&[]), T0 + 3600);
    assert_eq!(merged, FailedEntries::default());
    let only_two = std::collections::HashSet::from([2]);
    failed.record_pass(&only_two, &[], &failing(&[]), T0 + 3600);
    assert_eq!(failed, FailedEntries::default());
}

#[tokio::test]
async fn tick_once_or_busy_returns_busy_when_lock_held() {
    // A held lock makes the manual trigger fail at once. Works on the
    // current-thread runtime: the holder task runs to its `notified()` await
    // before the `try_lock` here.
    let lock_held = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let lh = lock_held.clone();
    let r = release.clone();
    let holder = tokio::spawn(async move {
        let _guard = EXTERNAL_SYNC_LOCK.lock().await;
        lh.notify_one();
        r.notified().await;
    });
    lock_held.notified().await;

    let db = crate::test_support::in_memory_pool().await;
    let state = crate::test_support::build_test_app_state(db, None);
    let result = tick_once_or_busy(&state).await;
    assert!(matches!(&result, Err(msg) if msg.contains("already running")));

    release.notify_one();
    let _ = holder.await;
}

#[test]
fn drop_entries_before_cursor_keeps_boundary_and_newer_entries() {
    // Inclusive boundary: `updated_at == cursor` survives.
    let mk = |ts| SyncEntry {
        provider: external_accounts::PROVIDER_ANILIST.to_string(),
        provider_media_id: ts,
        anilist_id: ts,
        status: NormalizedStatus::Watching,
        progress: 0,
        score: 0.0,
        updated_at: ts,
        custom_lists: Vec::new(),
        hidden: false,
    };
    let entries = vec![mk(50), mk(99), mk(100), mk(101), mk(200)];
    let kept = drop_entries_before_cursor(entries, Some(100), &FailedEntries::default(), 200);
    assert_eq!(kept.len(), 3, "boundary entry (100) must be kept");
    assert_eq!(kept[0].updated_at, 100);
    assert_eq!(kept[1].updated_at, 101);
    assert_eq!(kept[2].updated_at, 200);
}

#[tokio::test]
async fn merge_creates_new_series_with_resolved_monitor_mode() {
    let db = crate::test_support::in_memory_pool().await;
    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        12345,
        NormalizedStatus::Watching,
    )];
    let mut detail = make_detail(12345, "Example", "TV", "RELEASING");
    detail.cover_url = "https://example/cover.jpg".to_string();
    detail.banner_url = "https://example/banner.jpg".to_string();
    let mut detail_map = HashMap::new();
    detail_map.insert(12345, detail);

    let outcome = merge_into_library(&db, &entries, &detail_map, &prefs_default(), None).await;
    assert_eq!(outcome.created, 1);
    assert_eq!(outcome.monitor_mode_updated, 0);
    assert_eq!(outcome.unchanged, 0);
    assert!(outcome.failed.is_empty());

    let row = series::get_by_anilist_id(&db, 12345)
        .await
        .unwrap()
        .expect("series row should exist");
    assert_eq!(row.monitor_mode, MonitorMode::All.as_str());
    assert_eq!(row.title_english, "Example");

    // The artwork spec carries the URLs the post-merge task caches.
    assert_eq!(outcome.new_artwork.len(), 1);
    assert_eq!(
        outcome.new_artwork[0].cover_url,
        "https://example/cover.jpg"
    );
    assert_eq!(
        outcome.new_artwork[0].banner_url,
        "https://example/banner.jpg"
    );

    // The metadata cache is written during the merge, not left to the sweep.
    let cached = crate::models::metadata_cache::get_by_series_id(&db, row.id)
        .await
        .unwrap()
        .expect("metadata_cache row should exist after merge");
    assert_eq!(cached.detail.id, 12345);
    assert_eq!(cached.detail.title_english, "Example");
    assert!(cached.is_fresh, "freshly-cached row must be is_fresh");
}

#[tokio::test]
async fn merge_updates_existing_series_when_monitor_mode_differs() {
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 12345, "Example").await;
    // The seed leaves monitor_mode empty; start from a known value.
    sqlx::query("UPDATE series SET monitor_mode = ? WHERE id = ?")
        .bind(MonitorMode::Future.as_str())
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();

    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        12345,
        NormalizedStatus::Watching,
    )];
    let outcome = merge_into_library(&db, &entries, &HashMap::new(), &prefs_default(), None).await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.monitor_mode_updated, 1);
    assert_eq!(outcome.unchanged, 0);

    let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode, MonitorMode::All.as_str());
}

#[tokio::test]
async fn merge_leaves_existing_series_alone_when_monitor_mode_matches() {
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 12345, "Example").await;
    sqlx::query("UPDATE series SET monitor_mode = ? WHERE id = ?")
        .bind(MonitorMode::All.as_str())
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();

    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        12345,
        NormalizedStatus::Watching,
    )];
    let outcome = merge_into_library(&db, &entries, &HashMap::new(), &prefs_default(), None).await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.monitor_mode_updated, 0);
    assert_eq!(outcome.unchanged, 1);
}

#[tokio::test]
async fn merge_defers_negated_id_entries_for_jikan_path() {
    let db = crate::test_support::in_memory_pool().await;
    // -7777: an anibridge miss, left for the Jikan pass.
    let entries = vec![entry(
        external_accounts::PROVIDER_MAL,
        -7777,
        NormalizedStatus::Watching,
    )];
    let outcome = merge_into_library(&db, &entries, &HashMap::new(), &prefs_default(), None).await;
    assert_eq!(outcome.deferred_jikan, 1);
    assert_eq!(outcome.created, 0);
    assert!(outcome.failed.is_empty());
}

#[tokio::test]
async fn merge_records_failure_when_detail_missing_for_new_id() {
    let db = crate::test_support::in_memory_pool().await;
    // In entries but not in detail_map: deleted on AniList.
    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        99999,
        NormalizedStatus::Watching,
    )];
    let outcome = merge_into_library(&db, &entries, &HashMap::new(), &prefs_default(), None).await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.failed.len(), 1);
    assert_eq!(outcome.failed[0].0, 99999);
    assert!(outcome.failed[0].1.contains("no AniList detail"));
}

#[tokio::test]
async fn merge_jikan_fallback_creates_series_with_negated_sentinel() {
    let db = crate::test_support::in_memory_pool().await;
    // Seeded MAL detail cache, so no live request. MAL 555 is sentinel -555.
    let detail = make_detail(-555, "Jikan-only Show", "TV", "RELEASING");
    let mut detail = detail;
    detail.id_mal = Some(555);
    jikan::seed_detail_cache_for_tests(555, detail).await;

    let entries = vec![entry(
        external_accounts::PROVIDER_MAL,
        -555,
        NormalizedStatus::Watching,
    )];
    let outcome = merge_jikan_fallback_entries(&db, &entries, &prefs_default(), None).await;
    assert_eq!(outcome.created, 1);
    assert!(outcome.failed.is_empty());

    // The row keeps the sentinel, so every AniList call site skips it.
    let row = series::get_by_anilist_id(&db, -555)
        .await
        .unwrap()
        .expect("series row should exist under negated sentinel");
    assert_eq!(row.anilist_id, -555);
    assert_eq!(row.mal_id, Some(555));
    assert_eq!(row.monitor_mode, MonitorMode::All.as_str());

    jikan::clear_detail_cache_entry_for_tests(555).await;
}

#[tokio::test]
async fn merge_jikan_fallback_skips_positive_ids() {
    // The Jikan pass takes only sentinel ids.
    let db = crate::test_support::in_memory_pool().await;
    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        12345,
        NormalizedStatus::Watching,
    )];
    let outcome = merge_jikan_fallback_entries(&db, &entries, &prefs_default(), None).await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.monitor_mode_updated, 0);
    assert_eq!(outcome.unchanged, 0);
    assert!(outcome.failed.is_empty());
}

#[test]
fn merge_pass_combines_outcomes_and_drains_deferred_counter() {
    // Three deferred, three handled (two merged, one failed): none left.
    let al = MergeOutcome {
        created: 5,
        monitor_mode_updated: 2,
        unchanged: 10,
        deferred_jikan: 3,
        failed: Vec::new(),
        skipped_by_preference: 1,
        pinned_manually: 0,
        excluded: 0,
        hidden: 0,
        new_artwork: vec![NewArtworkSpec {
            series_id: 1,
            cover_url: "c1".into(),
            banner_url: "b1".into(),
        }],
    };
    let jikan = MergeOutcome {
        created: 2,
        monitor_mode_updated: 0,
        unchanged: 0,
        deferred_jikan: 0,
        failed: vec![(-9999, "Jikan rate-limited".into())],
        skipped_by_preference: 0,
        pinned_manually: 0,
        excluded: 0,
        hidden: 0,
        new_artwork: vec![
            NewArtworkSpec {
                series_id: 2,
                cover_url: "c2".into(),
                banner_url: "b2".into(),
            },
            NewArtworkSpec {
                series_id: 3,
                cover_url: "c3".into(),
                banner_url: "b3".into(),
            },
        ],
    };
    let combined = al.merge_pass(jikan);
    assert_eq!(combined.created, 7);
    assert_eq!(combined.monitor_mode_updated, 2);
    assert_eq!(combined.unchanged, 10);
    assert_eq!(combined.deferred_jikan, 0);
    assert_eq!(combined.failed.len(), 1);
    assert_eq!(combined.new_artwork.len(), 3);
}

#[test]
fn merge_pass_keeps_remaining_deferred_when_jikan_partial() {
    // Five deferred, two handled: three left.
    let al = MergeOutcome {
        created: 0,
        monitor_mode_updated: 0,
        unchanged: 0,
        deferred_jikan: 5,
        failed: Vec::new(),
        skipped_by_preference: 0,
        pinned_manually: 0,
        excluded: 0,
        hidden: 0,
        new_artwork: Vec::new(),
    };
    let jikan = MergeOutcome {
        created: 2,
        monitor_mode_updated: 0,
        unchanged: 0,
        deferred_jikan: 0,
        failed: Vec::new(),
        skipped_by_preference: 0,
        pinned_manually: 0,
        excluded: 0,
        hidden: 0,
        new_artwork: Vec::new(),
    };
    let combined = al.merge_pass(jikan);
    assert_eq!(combined.deferred_jikan, 3);
}

#[tokio::test]
async fn merge_skip_already_watched_lands_future_for_watching_only() {
    let db = crate::test_support::in_memory_pool().await;
    let entries = vec![
        entry(
            external_accounts::PROVIDER_ANILIST,
            100,
            NormalizedStatus::Watching,
        ),
        entry(
            external_accounts::PROVIDER_ANILIST,
            200,
            NormalizedStatus::Planning,
        ),
    ];
    let mut detail_map = HashMap::new();
    detail_map.insert(100, make_detail(100, "Active", "TV", "RELEASING"));
    detail_map.insert(200, make_detail(200, "PTW", "TV", "FINISHED"));

    let outcome = merge_into_library(
        &db,
        &entries,
        &detail_map,
        &prefs_with_skip_already_watched(),
        None,
    )
    .await;
    assert_eq!(outcome.created, 2);

    let watching = series::get_by_anilist_id(&db, 100).await.unwrap().unwrap();
    let planning = series::get_by_anilist_id(&db, 200).await.unwrap().unwrap();
    assert_eq!(
        watching.monitor_mode,
        MonitorMode::Future.as_str(),
        "skip_already_watched flips Watching → future"
    );
    assert_eq!(
        planning.monitor_mode,
        MonitorMode::All.as_str(),
        "Planning maps to all whatever the skip flag says"
    );
}

/// "Skip already-watched episodes" leaves out what has aired, not what is
/// still to come: a show followed week to week keeps getting its episodes.
#[tokio::test]
async fn a_watching_show_with_the_skip_on_still_gets_its_new_episodes() {
    use crate::models::config;
    let db = crate::test_support::in_memory_pool().await;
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
    let title = "The Detective Is Already Dead Season 2";
    let id = crate::test_support::seed_series(&db, 152677, title).await;
    sqlx::query(
        "UPDATE series SET status = 'RELEASING', format = 'TV', episodes = 13, \
         monitor_mode = 'existing' WHERE id = ?",
    )
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    std::fs::create_dir_all(root.path().join(title)).unwrap();
    std::fs::write(
        root.path().join(title).join(format!("{title} - 01.mkv")),
        b"x",
    )
    .unwrap();
    // Eleven have aired.
    for episode in 1..=13_i64 {
        sqlx::query(
            "INSERT INTO episode_airings (series_id, episode, airing_at) \
             VALUES (?, ?, unixepoch() + ?)",
        )
        .bind(id)
        .bind(episode)
        .bind((episode - 11) * 7 * 86_400 - 86_400)
        .execute(&db)
        .await
        .unwrap();
    }

    let watching = [entry(
        external_accounts::PROVIDER_ANILIST,
        152677,
        NormalizedStatus::Watching,
    )];
    let outcome = merge_into_library(
        &db,
        &watching,
        &HashMap::new(),
        &prefs_with_skip_already_watched(),
        None,
    )
    .await;
    assert_eq!(outcome.monitor_mode_updated, 1);
    assert_eq!(
        crate::models::monitoring::get_monitored_episode_numbers(&db, id)
            .await
            .unwrap(),
        [12, 13]
    );
}

#[tokio::test]
async fn resolve_mal_anilist_ids_uses_anibridge_hit() {
    let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
    // MAL 1234 maps to AniList 9999 in the seeded cache.
    let _guard = ANIBRIDGE_CACHE_GUARD.lock().await;
    anibridge::seed_mal_to_anilist_for_tests(&[(1234, 9999)]).await;

    let entries = vec![SyncEntry {
        provider: external_accounts::PROVIDER_MAL.to_string(),
        provider_media_id: 1234,
        anilist_id: 0,
        status: NormalizedStatus::Watching,
        progress: 0,
        score: 0.0,
        updated_at: 0,
        custom_lists: Vec::new(),
        hidden: false,
    }];
    let resolved = resolve_mal_anilist_ids(entries).await;
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].anilist_id, 9999,
        "anibridge hit should set anilist_id to the real AL id"
    );

    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_mal_list_resolves_to_its_own_series_with_the_real_mappings() {
    let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
    let _guard = ANIBRIDGE_CACHE_GUARD.lock().await;
    anibridge::seed_mappings_for_tests(include_str!(
        "../../../../tests/fixtures/anibridge_records.json"
    ))
    .await;

    // Saint Seiya, Nekomonogatari (Black), Space Dandy, Golden Kamuy's two
    // seasons. The mappings contradict themselves on Space Dandy and on
    // Golden Kamuy's first season, so those go on as MAL entries.
    let list = [1254, 15689, 20057, 36028, 37989]
        .map(|id| mal_entry(id, "watching"))
        .to_vec();
    let resolved = resolve_mal_anilist_ids(entries_from_mal(list)).await;
    let ids: Vec<i64> = resolved.iter().map(|e| e.anilist_id).collect();
    assert_eq!(ids, [1254, 15689, -20057, -36028, 102977]);

    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn resolve_mal_anilist_ids_falls_back_to_negated_sentinel_on_miss() {
    let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
    // Empty cache: every MAL entry gets the `-mal_id` sentinel.
    let _guard = ANIBRIDGE_CACHE_GUARD.lock().await;
    anibridge::seed_mal_to_anilist_for_tests(&[]).await;

    let entries = vec![
        SyncEntry {
            provider: external_accounts::PROVIDER_MAL.to_string(),
            provider_media_id: 7777,
            anilist_id: 0,
            status: NormalizedStatus::Watching,
            progress: 0,
            score: 0.0,
            updated_at: 0,
            custom_lists: Vec::new(),
            hidden: false,
        },
        SyncEntry {
            provider: external_accounts::PROVIDER_MAL.to_string(),
            provider_media_id: 8888,
            anilist_id: 0,
            status: NormalizedStatus::Planning,
            progress: 0,
            score: 0.0,
            updated_at: 0,
            custom_lists: Vec::new(),
            hidden: false,
        },
    ];
    let resolved = resolve_mal_anilist_ids(entries).await;
    assert_eq!(resolved[0].anilist_id, -7777);
    assert_eq!(resolved[1].anilist_id, -8888);

    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn resolve_mal_anilist_ids_passes_through_anilist_entries_unchanged() {
    let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
    // An AniList entry is never resolved, even when its id is also a mapped
    // MAL id.
    let _guard = ANIBRIDGE_CACHE_GUARD.lock().await;
    anibridge::seed_mal_to_anilist_for_tests(&[(1234, 9999)]).await;

    let entries = vec![SyncEntry {
        provider: external_accounts::PROVIDER_ANILIST.to_string(),
        provider_media_id: 1234,
        anilist_id: 1234,
        status: NormalizedStatus::Watching,
        progress: 0,
        score: 0.0,
        updated_at: 0,
        custom_lists: Vec::new(),
        hidden: false,
    }];
    let resolved = resolve_mal_anilist_ids(entries).await;
    assert_eq!(
        resolved[0].anilist_id, 1234,
        "AL pass-through must not be rewritten"
    );

    anibridge::clear_cache_for_tests().await;
}

#[test]
fn entries_from_mal_passes_all_statuses_through_unfiltered() {
    let raw = vec![
        mal_entry(1, "watching"),
        mal_entry(2, "on_hold"),
        mal_entry(3, "dropped"),
        mal_entry(4, "completed"),
        mal_entry(5, "plan_to_watch"),
    ];
    let entries = entries_from_mal(raw);
    assert_eq!(entries.len(), 5, "no filter at conversion time");
}

#[tokio::test]
async fn merge_updates_existing_when_status_filtered_out() {
    // An existing Watching series dropped on AniList, with Dropped imports off,
    // still goes to `none`; otherwise a dropped show keeps grabbing.
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 12345, "Example").await;
    sqlx::query("UPDATE series SET monitor_mode = ? WHERE id = ?")
        .bind(MonitorMode::All.as_str())
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();

    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        12345,
        NormalizedStatus::Dropped,
    )];
    let prefs = prefs_default(); // import_dropped = false
    assert!(!prefs.import_dropped, "test premise: import_dropped off");

    let outcome = merge_into_library(&db, &entries, &HashMap::new(), &prefs, None).await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.monitor_mode_updated, 1);
    assert_eq!(outcome.skipped_by_preference, 0);

    let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    assert_eq!(
        row.monitor_mode,
        MonitorMode::None.as_str(),
        "Dropped status must downgrade existing series to None even with import_dropped=false"
    );
}

/// An `external_accounts` row without going through `link()`'s encryption,
/// for the FK. `provider` is `"anilist"` or `"mal"` (UNIQUE per provider).
async fn seed_account_id(db: &sqlx::SqlitePool, id: i64, provider: &str) {
    sqlx::query(
        "INSERT INTO external_accounts \
         (id, provider, provider_user_id, username, \
          access_token_encrypted, refresh_token_encrypted, linked_at) \
         VALUES (?, ?, ?, ?, X'00', X'00', 0)",
    )
    .bind(id)
    .bind(provider)
    .bind(format!("user-{id}"))
    .bind(format!("user-{id}"))
    .execute(db)
    .await
    .unwrap();
}

async fn force_synced_from(db: &sqlx::SqlitePool, series_id: i64, account_id: i64) {
    sqlx::query("UPDATE series SET synced_from_external_account_id = ? WHERE id = ?")
        .bind(account_id)
        .bind(series_id)
        .execute(db)
        .await
        .unwrap();
}

async fn force_monitor_mode(db: &sqlx::SqlitePool, series_id: i64, mode: MonitorMode) {
    sqlx::query("UPDATE series SET monitor_mode = ? WHERE id = ?")
        .bind(mode.as_str())
        .bind(series_id)
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test]
async fn detect_removals_downgrades_missing_synced_series() {
    // A synced series removed from the list stops being monitored on the next
    // full sync.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    let kept_id = crate::test_support::seed_series(&db, 100, "Kept").await;
    let removed_id = crate::test_support::seed_series(&db, 200, "Removed").await;
    force_synced_from(&db, kept_id, 1).await;
    force_synced_from(&db, removed_id, 1).await;
    force_monitor_mode(&db, kept_id, MonitorMode::All).await;
    force_monitor_mode(&db, removed_id, MonitorMode::All).await;

    let mut fetch_ids = std::collections::HashSet::new();
    fetch_ids.insert(100);
    let report = detect_removals(&db, 1, &fetch_ids, &std::collections::HashSet::new())
        .await
        .unwrap();
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0], removed_id);

    let kept = series::get_by_id(&db, kept_id).await.unwrap().unwrap();
    let removed = series::get_by_id(&db, removed_id).await.unwrap().unwrap();
    assert_eq!(
        kept.monitor_mode,
        MonitorMode::All.as_str(),
        "in-fetch series stays at its existing mode"
    );
    assert_eq!(
        removed.monitor_mode,
        MonitorMode::None.as_str(),
        "removed-from-fetch series downgrades to None"
    );
}

/// A delta pass over a MAL list has none of the entries that didn't change.
/// Only a full one reads a missing entry as taken off the list.
#[tokio::test]
async fn a_mal_delta_pass_takes_nothing_off_the_list() {
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "mal").await;
    let id = crate::test_support::seed_series(&db, 100, "Show").await;
    force_synced_from(&db, id, 1).await;
    force_monitor_mode(&db, id, MonitorMode::All).await;
    let account = external_accounts::ExternalAccount {
        id: 1,
        provider: external_accounts::PROVIDER_MAL.to_string(),
        provider_user_id: "user-1".to_string(),
        username: "user-1".to_string(),
        access_token: String::new(),
        refresh_token: String::new(),
        access_token_expires_at: None,
        score_format: String::new(),
        list_last_synced_at: None,
        list_full_resync_at: None,
        linked_at: 0,
        import_watching: true,
        import_planning: true,
        import_paused: false,
        import_dropped: false,
        import_completed: false,
        skip_already_watched: false,
        last_sync_deferred_count: 0,
        last_sync_auth_failed: false,
        sync_failed_entries: String::new(),
    };
    let state = crate::test_support::build_test_app_state(db.clone(), None);
    let now = 1_700_000_900;

    for (cursor, listed, expected) in [
        (
            Some(1_700_000_000),
            vec![mal_entry(5, "watching")],
            MonitorMode::All,
        ),
        (None, Vec::new(), MonitorMode::None),
    ] {
        let is_full = cursor.is_none();
        merge_mal_list(&state, account.clone(), listed, cursor, is_full, now)
            .await
            .unwrap();
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.monitor_mode, expected.as_str(), "full pass: {is_full}");
    }
}

#[tokio::test]
async fn detect_removals_leaves_manually_added_series_alone() {
    // A series added by hand (no synced-from account) is never touched.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    let manual_id = crate::test_support::seed_series(&db, 300, "Manual").await;
    let synced_id = crate::test_support::seed_series(&db, 400, "Synced").await;
    force_synced_from(&db, synced_id, 1).await;
    force_monitor_mode(&db, manual_id, MonitorMode::All).await;
    force_monitor_mode(&db, synced_id, MonitorMode::All).await;

    let fetch_ids = std::collections::HashSet::new();
    let report = detect_removals(&db, 1, &fetch_ids, &std::collections::HashSet::new())
        .await
        .unwrap();

    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0], synced_id);

    let manual = series::get_by_id(&db, manual_id).await.unwrap().unwrap();
    assert_eq!(
        manual.monitor_mode,
        MonitorMode::All.as_str(),
        "manually-added series MUST NOT be touched by removal detection"
    );
}

#[tokio::test]
async fn detect_removals_skips_already_none_series() {
    // Already `none`: no write, not counted.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    let already_none = crate::test_support::seed_series(&db, 500, "Already None").await;
    force_synced_from(&db, already_none, 1).await;
    force_monitor_mode(&db, already_none, MonitorMode::None).await;

    let fetch_ids = std::collections::HashSet::new();
    let report = detect_removals(&db, 1, &fetch_ids, &std::collections::HashSet::new())
        .await
        .unwrap();
    assert_eq!(
        report.removed.len(),
        0,
        "already-None series stays out of the report"
    );
}

#[tokio::test]
async fn detect_removals_scopes_to_account_id() {
    // Removal for one account leaves the other account's series alone.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    seed_account_id(&db, 2, "mal").await;
    let acct1_series = crate::test_support::seed_series(&db, 600, "Acct1 series").await;
    let acct2_series = crate::test_support::seed_series(&db, 700, "Acct2 series").await;
    force_synced_from(&db, acct1_series, 1).await;
    force_synced_from(&db, acct2_series, 2).await;
    force_monitor_mode(&db, acct1_series, MonitorMode::All).await;
    force_monitor_mode(&db, acct2_series, MonitorMode::All).await;

    let fetch_ids = std::collections::HashSet::new();
    let report = detect_removals(&db, 1, &fetch_ids, &std::collections::HashSet::new())
        .await
        .unwrap();
    assert_eq!(report.removed, vec![acct1_series]);

    let acct2 = series::get_by_id(&db, acct2_series).await.unwrap().unwrap();
    assert_eq!(acct2.monitor_mode, MonitorMode::All.as_str());
}

#[tokio::test]
async fn merge_writes_user_score_on_existing_series() {
    // The score is written on every merge, status change or not.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    let series_id = crate::test_support::seed_series(&db, 12345, "Scored").await;

    let entries = vec![SyncEntry {
        provider: external_accounts::PROVIDER_ANILIST.to_string(),
        provider_media_id: 12345,
        anilist_id: 12345,
        status: NormalizedStatus::Watching,
        progress: 4,
        score: 8.5,
        updated_at: 0,
        custom_lists: Vec::new(),
        hidden: false,
    }];
    let outcome =
        merge_into_library(&db, &entries, &HashMap::new(), &prefs_default(), Some(1)).await;
    assert!(outcome.failed.is_empty());

    let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    assert_eq!(
        row.user_score,
        Some(8.5),
        "merge must write entry.score to user_score"
    );
}

#[tokio::test]
async fn merge_writes_custom_list_memberships_for_anilist() {
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    let series_id = crate::test_support::seed_series(&db, 12345, "Listed").await;

    let entries = vec![SyncEntry {
        provider: external_accounts::PROVIDER_ANILIST.to_string(),
        provider_media_id: 12345,
        anilist_id: 12345,
        status: NormalizedStatus::Watching,
        progress: 0,
        score: 0.0,
        updated_at: 0,
        custom_lists: vec!["Hidden Gems".into(), "Top 10".into()],
        hidden: false,
    }];
    let _ = merge_into_library(&db, &entries, &HashMap::new(), &prefs_default(), Some(1)).await;

    let memberships = series_custom_lists::list_for_series(&db, series_id)
        .await
        .unwrap();
    assert_eq!(memberships.len(), 2);
    assert!(memberships.iter().any(|m| m.list_name == "Hidden Gems"));
    assert!(memberships.iter().any(|m| m.list_name == "Top 10"));
    for m in &memberships {
        assert_eq!(m.provider, external_accounts::PROVIDER_ANILIST);
    }
}

#[tokio::test]
async fn merge_replaces_stale_custom_list_membership() {
    // A list the user took the series out of must lose it.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    let series_id = crate::test_support::seed_series(&db, 12345, "Moved").await;

    let entries_v1 = vec![SyncEntry {
        provider: external_accounts::PROVIDER_ANILIST.to_string(),
        provider_media_id: 12345,
        anilist_id: 12345,
        status: NormalizedStatus::Watching,
        progress: 0,
        score: 0.0,
        updated_at: 0,
        custom_lists: vec!["Hidden Gems".into()],
        hidden: false,
    }];
    let _ = merge_into_library(&db, &entries_v1, &HashMap::new(), &prefs_default(), Some(1)).await;

    let entries_v2 = vec![SyncEntry {
        custom_lists: vec!["Top 10".into()],
        hidden: false,
        ..entries_v1[0].clone()
    }];
    let _ = merge_into_library(&db, &entries_v2, &HashMap::new(), &prefs_default(), Some(1)).await;

    let memberships = series_custom_lists::list_for_series(&db, series_id)
        .await
        .unwrap();
    assert_eq!(memberships.len(), 1);
    assert_eq!(memberships[0].list_name, "Top 10");
}

#[tokio::test]
async fn merge_jikan_path_does_not_write_custom_lists() {
    // A MAL merge never writes custom lists, so it can't clear AniList's.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "mal").await;
    // An AniList membership left from an earlier AniList link.
    let series_id = crate::test_support::seed_series(&db, -777, "Jikan series").await;
    sqlx::query(
        "INSERT INTO series_custom_lists (series_id, provider, list_name) VALUES (?, ?, ?)",
    )
    .bind(series_id)
    .bind("anilist")
    .bind("Old AL List")
    .execute(&db)
    .await
    .unwrap();

    crate::services::jikan::seed_detail_cache_for_tests(
        777,
        make_detail(-777, "Jikan series", "TV", "FINISHED"),
    )
    .await;

    let entries = vec![SyncEntry {
        provider: external_accounts::PROVIDER_MAL.to_string(),
        provider_media_id: 777,
        anilist_id: -777,
        status: NormalizedStatus::Watching,
        progress: 0,
        score: 0.0,
        updated_at: 0,
        custom_lists: Vec::new(),
        hidden: false,
    }];
    let _ = merge_jikan_fallback_entries(&db, &entries, &prefs_default(), Some(1)).await;

    let memberships = series_custom_lists::list_for_series(&db, series_id)
        .await
        .unwrap();
    assert_eq!(memberships.len(), 1);
    assert_eq!(memberships[0].list_name, "Old AL List");
    assert_eq!(memberships[0].provider, "anilist");

    crate::services::jikan::clear_detail_cache_entry_for_tests(777).await;
}

#[tokio::test]
async fn merge_normalizes_zero_score_to_null() {
    // 0.0 (unrated) is stored as NULL.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    let series_id = crate::test_support::seed_series(&db, 12345, "Unrated").await;
    // Rated last sync, unrated now.
    sqlx::query("UPDATE series SET user_score = 7.0 WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();

    let entries = vec![SyncEntry {
        provider: external_accounts::PROVIDER_ANILIST.to_string(),
        provider_media_id: 12345,
        anilist_id: 12345,
        status: NormalizedStatus::Watching,
        progress: 0,
        score: 0.0,
        updated_at: 0,
        custom_lists: Vec::new(),
        hidden: false,
    }];
    let _ = merge_into_library(&db, &entries, &HashMap::new(), &prefs_default(), Some(1)).await;

    let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    assert_eq!(
        row.user_score, None,
        "score=0.0 must normalize to NULL on write"
    );
}

#[tokio::test]
async fn merge_skips_existing_when_manual_override_set() {
    // A mode pinned in the UI survives a status change on the list.
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 12345, "Pinned").await;
    sqlx::query(
        "UPDATE series SET monitor_mode = ?, monitor_mode_manual_override = 1 WHERE id = ?",
    )
    .bind(MonitorMode::All.as_str())
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();

    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        12345,
        NormalizedStatus::Dropped,
    )];
    let outcome = merge_into_library(&db, &entries, &HashMap::new(), &prefs_default(), None).await;
    assert_eq!(outcome.pinned_manually, 1);
    assert_eq!(outcome.monitor_mode_updated, 0);

    let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    assert_eq!(
        row.monitor_mode,
        MonitorMode::All.as_str(),
        "manual override must survive a Watching → Dropped transition on AL"
    );
}

#[tokio::test]
async fn detect_removals_skips_manual_override_pinned_series() {
    // A pinned series is also safe from removal detection.
    let db = crate::test_support::in_memory_pool().await;
    seed_account_id(&db, 1, "anilist").await;
    let pinned_id = crate::test_support::seed_series(&db, 800, "Pinned").await;
    force_synced_from(&db, pinned_id, 1).await;
    force_monitor_mode(&db, pinned_id, MonitorMode::All).await;
    sqlx::query("UPDATE series SET monitor_mode_manual_override = 1 WHERE id = ?")
        .bind(pinned_id)
        .execute(&db)
        .await
        .unwrap();

    let fetch_ids = std::collections::HashSet::new();
    let report = detect_removals(&db, 1, &fetch_ids, &std::collections::HashSet::new())
        .await
        .unwrap();
    assert!(
        report.removed.is_empty(),
        "manual-override series must NOT be downgraded by removal detection"
    );

    let row = series::get_by_id(&db, pinned_id).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode, MonitorMode::All.as_str());
}

#[test]
fn is_auth_rejection_matches_known_dead_token_strings() {
    // Each prefix the sync emits for a dead token; the Settings banner keys
    // off them.
    assert!(is_auth_rejection(
        "AniList rejected the watch-list token (status 401); user may need to re-link"
    ));
    // OAuth-shaped 400s carry the same prefix.
    assert!(is_auth_rejection(
        "AniList rejected the watch-list token (status 400, invalid_token); user may need to re-link"
    ));
    assert!(is_auth_rejection(
        "AniList rejected the watch-list token (status 400, invalid_grant); user may need to re-link"
    ));
    assert!(is_auth_rejection(
        "MAL access token expired and no refresh token stored — re-link required"
    ));
    assert!(is_auth_rejection(
        "MAL refresh failed (re-link required): some upstream detail"
    ));
    assert!(is_auth_rejection(
        "MAL rejected the token immediately after refresh — re-link required"
    ));
}

#[test]
fn is_auth_rejection_does_not_match_transient_errors() {
    // Transient failures don't raise the banner.
    assert!(!is_auth_rejection(
        "AniList rate-limited: too many requests"
    ));
    assert!(!is_auth_rejection(
        "AniList unavailable (status 503): service unavailable"
    ));
    assert!(!is_auth_rejection("AniList HTTP error: connection reset"));
    assert!(!is_auth_rejection(
        "AniList batch request failed: connection timed out"
    ));
    assert!(!is_auth_rejection("MAL fetch failed: 500 Internal Server"));
}

#[test]
fn force_full_sync_overrides_should_full_resync_decision() {
    // Within the weekly window a sync is a delta, but the force flag (manual
    // "Sync now") makes it full.
    let now = 2_000_000_000;
    let two_days_ago = now - 2 * 24 * 60 * 60;
    assert!(!should_full_resync(
        Some(two_days_ago),
        Some(two_days_ago),
        now
    ));
    // `tick_once_inner` uses `force || should_full_resync(...)`.
    let force = true;
    let is_full_sync = force || should_full_resync(Some(two_days_ago), Some(two_days_ago), now);
    assert!(is_full_sync, "force flag must override the delta window");
}

#[tokio::test]
async fn merge_skips_new_entry_when_import_pref_off() {
    // A new Dropped entry with Dropped imports off creates nothing and counts
    // as skipped_by_preference.
    let db = crate::test_support::in_memory_pool().await;
    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        99999,
        NormalizedStatus::Dropped,
    )];
    let mut detail_map = HashMap::new();
    detail_map.insert(
        99999,
        make_detail(99999, "Should Not Land", "TV", "FINISHED"),
    );

    let prefs = prefs_default();
    let outcome = merge_into_library(&db, &entries, &detail_map, &prefs, None).await;
    assert_eq!(outcome.created, 0);
    assert_eq!(outcome.skipped_by_preference, 1);
    assert!(
        series::get_by_anilist_id(&db, 99999)
            .await
            .unwrap()
            .is_none(),
        "import_dropped=false must keep new Dropped entries out of the library"
    );
}

#[tokio::test]
async fn merge_skips_an_excluded_entry_and_counts_it() {
    let db = crate::test_support::in_memory_pool().await;
    crate::models::sync_exclusions::add(&db, 12345, None, "Example")
        .await
        .unwrap();
    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        12345,
        NormalizedStatus::Watching,
    )];
    let mut detail_map = HashMap::new();
    detail_map.insert(12345, make_detail(12345, "Example", "TV", "RELEASING"));
    let outcome = merge_into_library(&db, &entries, &detail_map, &prefs_default(), None).await;
    assert_eq!(outcome.excluded, 1);
    assert_eq!(outcome.created, 0);
    assert!(outcome.failed.is_empty());
    assert!(
        series::get_by_anilist_id(&db, 12345)
            .await
            .unwrap()
            .is_none(),
        "an excluded entry is never added"
    );
    // A MAL-only entry keys by its MAL id.
    crate::models::sync_exclusions::add(&db, -777, Some(777), "MAL only")
        .await
        .unwrap();
    let mal_entries = vec![entry(
        external_accounts::PROVIDER_MAL,
        -777,
        NormalizedStatus::Watching,
    )];
    let outcome = merge_jikan_fallback_entries(&db, &mal_entries, &prefs_default(), None).await;
    assert_eq!(outcome.excluded, 1);
    assert_eq!(outcome.created, 0);
}

#[tokio::test]
async fn merge_honors_a_mal_only_exclusion_for_an_anilist_entry() {
    // Removed while it was a MAL-fallback row, so only the MAL id was
    // recorded; the AniList list names the same show by both ids
    // (the detail carries `idMal`) and the exclusion has to hold.
    let db = crate::test_support::in_memory_pool().await;
    crate::models::sync_exclusions::add(&db, -777, Some(777), "MAL only")
        .await
        .unwrap();
    let entries = vec![entry(
        external_accounts::PROVIDER_ANILIST,
        4242,
        NormalizedStatus::Watching,
    )];
    let mut detail_map = HashMap::new();
    let mut detail = make_detail(4242, "MAL only", "TV", "RELEASING");
    detail.id_mal = Some(777);
    detail_map.insert(4242, detail);
    let outcome = merge_into_library(&db, &entries, &detail_map, &prefs_default(), None).await;
    assert_eq!(outcome.excluded, 1);
    assert_eq!(outcome.created, 0);
    assert!(
        series::get_by_anilist_id(&db, 4242)
            .await
            .unwrap()
            .is_none()
    );
}

/// Steel Ball Run's two AniList entries on MAL 61469, both in the library,
/// synced from account 1 and monitoring everything.
async fn seed_split_mal_entry(db: &sqlx::SqlitePool) -> (i64, i64) {
    seed_account_id(db, 1, external_accounts::PROVIDER_MAL).await;
    let first = crate::test_support::seed_series(db, 190327, "1st STAGE").await;
    let second = crate::test_support::seed_series(db, 210482, "2nd - 3rd STAGE").await;
    for id in [first, second] {
        sqlx::query("UPDATE series SET mal_id = 61469 WHERE id = ?")
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        force_synced_from(db, id, 1).await;
        force_monitor_mode(db, id, MonitorMode::All).await;
    }
    (first, second)
}

#[tokio::test]
async fn a_mal_list_entry_reaches_every_row_of_a_split_mal_entry() {
    // anibridge maps MAL 61469 to 1st STAGE only. Dropping the show on
    // MAL drops both stages, and creates nothing beside them.
    let db = crate::test_support::in_memory_pool().await;
    let (first, second) = seed_split_mal_entry(&db).await;
    let mut dropped = entry(
        external_accounts::PROVIDER_MAL,
        190327,
        NormalizedStatus::Dropped,
    );
    dropped.provider_media_id = 61469;
    let outcome = merge_into_library(
        &db,
        std::slice::from_ref(&dropped),
        &HashMap::new(),
        &prefs_default(),
        Some(1),
    )
    .await;
    assert_eq!(outcome.monitor_mode_updated, 1, "{outcome:?}");
    assert_eq!(outcome.created, 0);
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    let target = monitor_mode_for(NormalizedStatus::Dropped, false);
    for id in [first, second] {
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.monitor_mode, target.as_str(), "{}", row.title);
    }

    // The same entry from an AniList list names 1st STAGE alone.
    let db = crate::test_support::in_memory_pool().await;
    let (first, second) = seed_split_mal_entry(&db).await;
    let al = entry(
        external_accounts::PROVIDER_ANILIST,
        190327,
        NormalizedStatus::Dropped,
    );
    merge_into_library(&db, &[al], &HashMap::new(), &prefs_default(), Some(1)).await;
    let first = series::get_by_id(&db, first).await.unwrap().unwrap();
    let second = series::get_by_id(&db, second).await.unwrap().unwrap();
    assert_eq!(first.monitor_mode, target.as_str());
    assert_eq!(second.monitor_mode, MonitorMode::All.as_str());
}

#[tokio::test]
async fn an_unmapped_mal_list_entry_reaches_every_row_of_its_mal_entry() {
    // No anibridge mapping: the entry takes the Jikan path with the
    // negated sentinel, and still finds both stages by MAL id.
    let db = crate::test_support::in_memory_pool().await;
    let (first, second) = seed_split_mal_entry(&db).await;
    let dropped = entry(
        external_accounts::PROVIDER_MAL,
        -61469,
        NormalizedStatus::Dropped,
    );
    let outcome = merge_jikan_fallback_entries(&db, &[dropped], &prefs_default(), Some(1)).await;
    assert_eq!(outcome.monitor_mode_updated, 1, "{outcome:?}");
    assert_eq!(outcome.created, 0);
    let target = monitor_mode_for(NormalizedStatus::Dropped, false);
    for id in [first, second] {
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.monitor_mode, target.as_str(), "{}", row.title);
    }
}

#[tokio::test]
async fn detect_removals_keeps_every_row_of_a_listed_mal_entry() {
    // A full MAL resync lists 61469 under 1st STAGE's AniList id; the
    // 2nd - 3rd STAGE row is still on the list through its MAL id.
    let db = crate::test_support::in_memory_pool().await;
    let (_, second) = seed_split_mal_entry(&db).await;
    let fetch_ids = std::collections::HashSet::from([190327]);
    let report = detect_removals(
        &db,
        1,
        &fetch_ids,
        &std::collections::HashSet::from([61469]),
    )
    .await
    .unwrap();
    assert!(report.removed.is_empty(), "{report:?}");

    // Off the MAL list, both go.
    let report = detect_removals(
        &db,
        1,
        &std::collections::HashSet::new(),
        &std::collections::HashSet::new(),
    )
    .await
    .unwrap();
    assert_eq!(report.removed.len(), 2);
    assert!(report.removed.contains(&second));
}
