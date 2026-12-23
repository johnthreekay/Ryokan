use super::*;
use crate::models::series;

/// Routes round-trip with their `episode_offset`.
#[tokio::test]
async fn grab_series_route_round_trip_preserves_episode_offset() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (parent_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 21320,
            mal_id: None,
            title: "Owarimonogatari",
            title_romaji: "Owarimonogatari",
            title_english: "Owarimonogatari",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(13),
            season_year: Some(2015),
            end_year: Some(2015),
        },
    )
    .await
    .expect("parent upsert");

    let (sibling_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 21860,
            mal_id: None,
            title: "Owarimonogatari Second Season",
            title_romaji: "Owarimonogatari Second Season",
            title_english: "Owarimonogatari Second Season",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(7),
            season_year: Some(2017),
            end_year: Some(2017),
        },
    )
    .await
    .expect("sibling upsert");

    let grab_id = record_grab(
        &db,
        "roundtriphash0000000000000000000000000000",
        "[Group] Monogatari S07 (Owarimonogatari) [BD 1080p]",
        parent_id,
        &[],
        true,
    )
    .await
    .expect("record_grab")
    .expect("grab inserted");

    let routes = vec![
        // Parent route: no offset.
        GrabSeriesRoute {
            grab_id,
            series_id: parent_id,
            file_indices: vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            episode_numbers: (1..=13).collect(),
            matched_subtitle: String::new(),
            episode_offset: 0,
        },
        // Sibling route: absolute-numbered, offset = parent cap.
        GrabSeriesRoute {
            grab_id,
            series_id: sibling_id,
            file_indices: vec![13, 14, 15, 16, 17, 18, 19],
            episode_numbers: (14..=20).collect(),
            matched_subtitle: "episode-range fallback (14..=20)".to_string(),
            episode_offset: 13,
        },
    ];

    record_grab_series_routes(&db, &routes)
        .await
        .expect("record routes");

    let read_back = get_series_routes(&db, grab_id)
        .await
        .expect("get_series_routes");
    assert_eq!(read_back.len(), 2);

    let parent_route = read_back
        .iter()
        .find(|r| r.series_id == parent_id)
        .expect("parent route");
    assert_eq!(parent_route.episode_offset, 0);

    let sibling_route = read_back
        .iter()
        .find(|r| r.series_id == sibling_id)
        .expect("sibling route");
    assert_eq!(sibling_route.episode_offset, 13);
    assert_eq!(
        sibling_route.matched_subtitle,
        "episode-range fallback (14..=20)"
    );
    assert_eq!(sibling_route.file_indices.len(), 7);
}

/// `find_imported_for_episode` reads the real `is_batch`: a batch read as
/// a single episode would have its whole pack deleted on an upgrade.
#[tokio::test]
async fn find_imported_for_episode_preserves_is_batch() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 21202,
            mal_id: None,
            title: "Show",
            title_romaji: "Show",
            title_english: "Show",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(24),
            season_year: Some(2015),
            end_year: Some(2015),
        },
    )
    .await
    .expect("series upsert");

    let batch_eps: Vec<i32> = (1..=24).collect();
    let batch_grab_id = record_grab(
        &db,
        "batchhash00000000000000000000000000000000",
        "[Group] Show 01-24 [BD 1080p]",
        series_id,
        &batch_eps,
        true,
    )
    .await
    .expect("record batch grab")
    .expect("batch grab inserted");
    mark_imported(&db, batch_grab_id)
        .await
        .expect("mark batch imported");

    let single_grab_id = record_grab(
        &db,
        "singlehash0000000000000000000000000000000",
        "[Group] Show - 07 [WEB-DL 1080p]",
        series_id,
        &[7],
        false,
    )
    .await
    .expect("record single grab")
    .expect("single grab inserted");
    mark_imported(&db, single_grab_id)
        .await
        .expect("mark single imported");

    // Episode 5 is only covered by the batch grab.
    let ep5 = find_imported_for_episode(&db, series_id, 5)
        .await
        .expect("find ep5");
    assert_eq!(ep5.len(), 1, "expected one grab covering episode 5");
    assert!(
        ep5[0].is_batch,
        "batch grab for episode 5 must report is_batch=true"
    );

    // Episode 7 is covered by both; each reports its own is_batch.
    let ep7 = find_imported_for_episode(&db, series_id, 7)
        .await
        .expect("find ep7");
    assert_eq!(ep7.len(), 2, "expected both grabs covering episode 7");
    let single = ep7
        .iter()
        .find(|g| g.id == single_grab_id)
        .expect("single grab present");
    assert!(!single.is_batch, "single-episode grab is_batch=false");
    let batch = ep7
        .iter()
        .find(|g| g.id == batch_grab_id)
        .expect("batch grab present");
    assert!(batch.is_batch, "batch grab is_batch=true");
}

/// `record_grab`'s dedup and reactivation, and the empty-hash bypass.
#[tokio::test]
async fn record_grab_dedups_and_reactivates_same_hash() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 12345,
            mal_id: None,
            title: "Show",
            title_romaji: "Show",
            title_english: "Show",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2020),
            end_year: Some(2020),
        },
    )
    .await
    .expect("series upsert");

    let id1 = record_grab(&db, "racehash", "release a", series_id, &[1], false)
        .await
        .expect("first record_grab")
        .expect("first must insert");

    // Against a pending row: Ok(None), the row untouched.
    let id2 = record_grab(&db, "racehash", "release b", series_id, &[2], false)
        .await
        .expect("second record_grab");
    assert!(
        id2.is_none(),
        "pending-row dedup must not reactivate: {:?}",
        id2
    );

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents WHERE hash = 'racehash'")
            .fetch_one(&db)
            .await
            .expect("count");
    assert_eq!(count, 1);

    let row: (String, String, String) = sqlx::query_as(
        "SELECT torrent_name, episode_numbers, state FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id1)
    .fetch_one(&db)
    .await
    .expect("fetch row");
    assert_eq!(row.0, "release a", "pending row's fields must be untouched");
    assert_eq!(
        row.1, "[1]",
        "pending row's episode_numbers must be untouched"
    );
    assert_eq!(row.2, "pending", "pending row stays pending");

    // Against an imported row: back to pending, imported_at cleared.
    mark_imported(&db, id1).await.expect("mark imported");
    let imported_at_before: Option<String> =
        sqlx::query_scalar("SELECT imported_at FROM grabbed_torrents WHERE id = ?")
            .bind(id1)
            .fetch_one(&db)
            .await
            .expect("imported_at before");
    assert!(
        imported_at_before.is_some(),
        "mark_imported stamps imported_at"
    );

    let id3 = record_grab(&db, "racehash", "release c", series_id, &[1], false)
        .await
        .expect("third record_grab")
        .expect("re-grab of imported hash must yield an id");
    assert_eq!(id3, id1, "reactivation preserves the row id");

    let (state_after, imported_at_after): (String, Option<String>) =
        sqlx::query_as("SELECT state, imported_at FROM grabbed_torrents WHERE id = ?")
            .bind(id1)
            .fetch_one(&db)
            .await
            .expect("state after");
    assert_eq!(state_after, "pending", "imported→pending flip on re-grab");
    assert!(
        imported_at_after.is_none(),
        "imported_at must be cleared on reactivation"
    );

    // A failed row is outside the index: a re-grab is a new row, and
    // the blocklist entry stays.
    mark_failed(&db, id1).await.expect("mark failed");
    let id4 = record_grab(&db, "racehash", "release d", series_id, &[1], false)
        .await
        .expect("fourth record_grab")
        .expect("re-record after failed must insert");
    assert_ne!(id4, id1, "post-failed re-grab inserts a new row");

    // Empty hashes are never deduped.
    let id5 = record_grab(&db, "", "no hash a", series_id, &[1], false)
        .await
        .expect("empty-hash a");
    let id6 = record_grab(&db, "", "no hash b", series_id, &[1], false)
        .await
        .expect("empty-hash b");
    assert!(id5.is_some() && id6.is_some(), "empty-hash never dedups");
    assert_ne!(id5, id6, "empty-hash inserts are distinct rows");
}

/// `find_pending_for_episode` returns only `pending` rows, direct and
/// routed.
#[tokio::test]
async fn find_pending_filters_by_state_and_series() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 99999,
            mal_id: None,
            title: "Show",
            title_romaji: "Show",
            title_english: "Show",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2024),
            end_year: Some(2024),
        },
    )
    .await
    .expect("series upsert");

    // Pending grab for ep 5: found.
    let pending_id = record_grab(
        &db,
        "pending0000000000000000000000000000000001",
        "[Group] Show - 05",
        series_id,
        &[5],
        false,
    )
    .await
    .expect("pending grab")
    .expect("id");

    // Imported grab for ep 6: not found.
    let imported_id = record_grab(
        &db,
        "imported000000000000000000000000000000002",
        "[Group] Show - 06",
        series_id,
        &[6],
        false,
    )
    .await
    .expect("imported grab")
    .expect("id");
    mark_imported(&db, imported_id)
        .await
        .expect("mark imported");

    let hits_ep5 = find_pending_for_episode(&db, series_id, 5)
        .await
        .expect("query");
    assert_eq!(
        hits_ep5.len(),
        1,
        "should find the one pending grab for ep 5"
    );
    assert_eq!(hits_ep5[0].id, pending_id);
    assert_eq!(hits_ep5[0].state, "pending");

    let hits_ep6 = find_pending_for_episode(&db, series_id, 6)
        .await
        .expect("query");
    assert!(
        hits_ep6.is_empty(),
        "imported grabs must not leak into pending lookup"
    );

    // Once removed, no longer found.
    mark_removed(&db, pending_id).await.expect("mark removed");
    let hits_after_remove = find_pending_for_episode(&db, series_id, 5)
        .await
        .expect("query");
    assert!(
        hits_after_remove.is_empty(),
        "removed grabs must not reappear in pending lookup"
    );
}

#[tokio::test]
async fn mark_replaced_flips_state_and_stamps_back_pointer() {
    use sqlx::Row;
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("memory db");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 424242,
            mal_id: None,
            title: "Show",
            title_romaji: "Show",
            title_english: "Show",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2024),
            end_year: Some(2024),
        },
    )
    .await
    .expect("series upsert");

    let old_id = record_grab(
        &db,
        "old00000000000000000000000000000000000001",
        "[OldGroup] Show - 01",
        series_id,
        &[1],
        false,
    )
    .await
    .expect("old")
    .expect("id");
    mark_imported(&db, old_id).await.expect("mark imported");

    let new_id = record_grab(
        &db,
        "new00000000000000000000000000000000000001",
        "[BetterGroup] Show - Batch [BD]",
        series_id,
        &[1, 2, 3],
        true,
    )
    .await
    .expect("new")
    .expect("id");

    mark_replaced(&db, old_id, new_id)
        .await
        .expect("mark replaced");

    let row = sqlx::query("SELECT state, replaced_by_grab_id FROM grabbed_torrents WHERE id = ?")
        .bind(old_id)
        .fetch_one(&db)
        .await
        .expect("lookup");
    let state: String = row.get("state");
    let replaced_by: Option<i64> = row.get("replaced_by_grab_id");
    assert_eq!(state, "replaced");
    assert_eq!(replaced_by, Some(new_id));

    // The replacing grab shows the count.
    let history = get_all_with_series(&db, 10, "english")
        .await
        .expect("history");
    let new_row = history
        .iter()
        .find(|r| r.id == new_id)
        .expect("new grab present");
    assert_eq!(new_row.replaces_count, 1);
    let old_row = history
        .iter()
        .find(|r| r.id == old_id)
        .expect("old grab present");
    assert_eq!(old_row.state, "replaced");
    assert_eq!(old_row.replaced_by_grab_id, Some(new_id));
    assert_eq!(
        old_row.replaced_by_torrent_name,
        "[BetterGroup] Show - Batch [BD]"
    );
}

// ── Indexer attribution and respect_seed_rules ────

async fn pr_c_seed_a_grab(db: &SqlitePool) -> (i64, String) {
    let (series_id, _) = series::upsert(
        db,
        series::SeriesCore {
            anilist_id: 1,
            mal_id: None,
            title: "Show",
            title_romaji: "Show",
            title_english: "Show",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2024),
            end_year: Some(2024),
        },
    )
    .await
    .expect("series upsert");
    let hash = "abc123def456".to_string();
    let id = record_grab(db, &hash, "[Group] Show - 01.mkv", series_id, &[1], false)
        .await
        .expect("record")
        .expect("inserted");
    (id, hash)
}

#[tokio::test]
async fn set_indexer_attribution_writes_indexer_id_and_flag() {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::models::migrate(&db).await.unwrap();
    let (grab_id, _) = pr_c_seed_a_grab(&db).await;

    set_indexer_attribution(&db, grab_id, Some(42), true, false)
        .await
        .expect("attribution");

    let row: (Option<i64>, i64) =
        sqlx::query_as("SELECT indexer_id, respect_seed_rules FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(row.0, Some(42));
    assert_eq!(row.1, 1);
}

#[tokio::test]
async fn set_indexer_attribution_with_none_clears_indexer_id() {
    // Nyaa (None): indexer_id NULL, flag clear.
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::models::migrate(&db).await.unwrap();
    let (grab_id, _) = pr_c_seed_a_grab(&db).await;

    set_indexer_attribution(&db, grab_id, None, false, false)
        .await
        .expect("attribution");

    let row: (Option<i64>, i64) =
        sqlx::query_as("SELECT indexer_id, respect_seed_rules FROM grabbed_torrents WHERE id = ?")
            .bind(grab_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(row.0, None);
    assert_eq!(row.1, 0);
}

#[tokio::test]
async fn respects_seed_rules_returns_true_when_flag_set() {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::models::migrate(&db).await.unwrap();
    let (grab_id, hash) = pr_c_seed_a_grab(&db).await;

    // Default: flag clear.
    assert!(!respects_seed_rules(&db, &hash).await);

    // After stamping: flag set.
    set_indexer_attribution(&db, grab_id, Some(7), true, false)
        .await
        .expect("attribution");
    assert!(respects_seed_rules(&db, &hash).await);
}

#[tokio::test]
async fn respects_seed_rules_false_for_empty_hash_or_missing_row() {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::models::migrate(&db).await.unwrap();
    // Empty hash short-circuits without a query.
    assert!(!respects_seed_rules(&db, "").await);
    // Hash that doesn't exist.
    assert!(!respects_seed_rules(&db, "no-such-hash").await);
}

// ── download_client_id round-trip ────────
//
// Post-processing asks each grab's own client; a read that dropped the
// column would send pinned grabs to the default client and mark them
// stale.

#[tokio::test]
async fn set_download_client_round_trips_through_get_all_pending() {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::models::migrate(&db).await.unwrap();
    let (grab_id, _) = pr_c_seed_a_grab(&db).await;

    let pending = get_all_pending(&db).await.expect("pending");
    let row = pending.iter().find(|g| g.id == grab_id).expect("present");
    assert_eq!(row.download_client_id, None);

    set_download_client(&db, grab_id, Some(42))
        .await
        .expect("stamp");
    let pending = get_all_pending(&db).await.expect("pending");
    let row = pending.iter().find(|g| g.id == grab_id).expect("present");
    assert_eq!(row.download_client_id, Some(42));

    set_download_client(&db, grab_id, None)
        .await
        .expect("clear");
    let pending = get_all_pending(&db).await.expect("pending");
    let row = pending.iter().find(|g| g.id == grab_id).expect("present");
    assert_eq!(row.download_client_id, None);
}

/// `find_pending_for_episode` reads `download_client_id`: without it,
/// Cancel on a SAB grab asks the torrent client and the SAB job runs on.
#[tokio::test]
async fn find_pending_for_episode_round_trips_download_client_id() {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::models::migrate(&db).await.unwrap();
    let (grab_id, _) = pr_c_seed_a_grab(&db).await;
    set_download_client(&db, grab_id, Some(99))
        .await
        .expect("stamp");

    let series_id: i64 = sqlx::query_scalar("SELECT series_id FROM grabbed_torrents WHERE id = ?")
        .bind(grab_id)
        .fetch_one(&db)
        .await
        .unwrap();
    let pending = find_pending_for_episode(&db, series_id, 1)
        .await
        .expect("pending");
    let row = pending.iter().find(|g| g.id == grab_id).expect("present");
    assert_eq!(row.download_client_id, Some(99));
}

/// The same for `find_imported_for_episode`, which the file delete uses.
#[tokio::test]
async fn find_imported_for_episode_round_trips_download_client_id() {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::models::migrate(&db).await.unwrap();
    let (grab_id, _) = pr_c_seed_a_grab(&db).await;
    set_download_client(&db, grab_id, Some(123))
        .await
        .expect("stamp");
    mark_imported(&db, grab_id).await.expect("imported");

    let series_id: i64 = sqlx::query_scalar("SELECT series_id FROM grabbed_torrents WHERE id = ?")
        .bind(grab_id)
        .fetch_one(&db)
        .await
        .unwrap();
    let imported = find_imported_for_episode(&db, series_id, 1)
        .await
        .expect("imported");
    let row = imported.iter().find(|g| g.id == grab_id).expect("present");
    assert_eq!(row.download_client_id, Some(123));
}

// ── Misgrab guardrails ───────────────────────────────────────────────

async fn misgrab_pool() -> SqlitePool {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");
    db
}

async fn misgrab_series(db: &SqlitePool, anilist_id: i64, title: &str) -> i64 {
    let (id, _) = series::upsert(
        db,
        series::SeriesCore {
            anilist_id,
            mal_id: None,
            title,
            title_romaji: title,
            title_english: "",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2024),
            end_year: None,
        },
    )
    .await
    .expect("series upsert");
    id
}

#[tokio::test]
async fn misgrab_columns_exist_after_migrate() {
    let db = misgrab_pool().await;
    for col in [
        "verification",
        "verified_at",
        "verification_detail",
        "failure_reason",
        "misgrab_action",
        "reviewed_at",
        "source_url",
    ] {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('grabbed_torrents') WHERE name = ?",
        )
        .bind(col)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(n, 1, "column {col} missing");
    }
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('config') WHERE name = 'misgrab_auto_remove'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(n, 1);
    let cfg = crate::models::config::get_config(&db).await.unwrap();
    assert!(cfg.is_none_or(|c| c.misgrab_auto_remove), "default is on");
}

#[tokio::test]
async fn stamp_verification_only_writes_when_null() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let id = record_grab(&db, "aaaa", "[G] Show - 01", sid, &[1], false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(get_verification(&db, id).await, None);
    assert!(
        stamp_verification(&db, id, "misgrab", "{\"files\":[\"x.mkv\"]}")
            .await
            .unwrap()
    );
    assert!(
        !stamp_verification(&db, id, "verified", "{}").await.unwrap(),
        "second stamp is a no-op"
    );
    assert_eq!(get_verification(&db, id).await.as_deref(), Some("misgrab"));
    let row = get_by_id(&db, id).await.unwrap().expect("row");
    assert_eq!(row.verification.as_deref(), Some("misgrab"));
    assert!(row.misgrab_action.is_none());
}

#[tokio::test]
async fn is_blocklisted_release_matches_hash_or_series_title() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let other = misgrab_series(&db, 2, "Other").await;
    let id = record_grab(&db, "bbbb", "[G] Show - 02", sid, &[2], false)
        .await
        .unwrap()
        .unwrap();
    assert!(!is_blocklisted_release(&db, sid, "bbbb", "[G] Show - 02", None).await);
    assert_eq!(
        mark_failed_by_hash_with_reason(&db, "bbbb", "misgrab")
            .await
            .unwrap(),
        1
    );
    assert!(
        is_blocklisted_release(&db, sid, "bbbb", "anything", None).await,
        "a misgrab's hash blocks its own series"
    );
    assert!(
        !is_blocklisted_release(&db, other, "bbbb", "anything", None).await,
        "a misgrab means 'not this series', so the release stays open to the others"
    );
    assert!(
        is_blocklisted_release(&db, sid, "", "[G] Show - 02", None).await,
        "title blocks per series"
    );
    assert!(
        !is_blocklisted_release(&db, other, "", "[G] Show - 02", None).await,
        "title does not block another series"
    );
    let reason: String =
        sqlx::query_scalar("SELECT failure_reason FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(reason, "misgrab");
    let snap = blocklist_snapshot(&db, 1).await;
    assert!(
        snap.rejects("BBBB", "unrelated title", None),
        "hash match is case-insensitive"
    );
    assert!(
        snap.rejects("", "[g] show - 02", None),
        "title match is case-insensitive"
    );
    assert!(
        !blocklist_snapshot(&db, 2)
            .await
            .rejects("", "[G] Show - 02", None)
    );
    assert!(
        !blocklist_snapshot(&db, 2).await.rejects("bbbb", "x", None),
        "a misgrab's hash is not blocked for another series"
    );
    assert!(is_blocklisted_for(&db, "bbbb", Some(sid)).await.unwrap());
    assert!(!is_blocklisted_for(&db, "bbbb", Some(other)).await.unwrap());
    assert!(!is_blocklisted(&db, "bbbb").await.unwrap());

    // Any other failure blocks the hash for every series.
    record_grab(&db, "dddd", "[G] Show - 03", sid, &[3], false)
        .await
        .unwrap()
        .unwrap();
    mark_failed_by_hash_with_reason(&db, "dddd", "client_error")
        .await
        .unwrap();
    assert!(is_blocklisted_release(&db, other, "dddd", "anything", None).await);
    assert!(blocklist_snapshot(&db, 2).await.rejects("dddd", "x", None));
    assert!(is_blocklisted(&db, "dddd").await.unwrap());
}

#[tokio::test]
async fn states_for_hashes_reports_what_the_search_page_marks() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    record_grab(&db, "aaaa", "[G] Show - 01", sid, &[1], false)
        .await
        .unwrap()
        .unwrap();
    record_grab(&db, "bbbb", "[G] Show - 02", sid, &[2], false)
        .await
        .unwrap()
        .unwrap();
    mark_failed_by_hash_with_reason(&db, "bbbb", "client_error")
        .await
        .unwrap();

    // Asked in any case, answered in lower case; a hash never grabbed
    // and an empty one are simply not there.
    let asked = [
        "AAAA".to_string(),
        "bbbb".to_string(),
        "cccc".to_string(),
        String::new(),
    ];
    let states = states_for_hashes(&db, &asked).await;
    assert_eq!(states.get("aaaa").map(String::as_str), Some("pending"));
    assert_eq!(states.get("bbbb").map(String::as_str), Some("failed"));
    assert_eq!(states.len(), 2);

    // A grab the user removed leaves nothing to say about the release.
    sqlx::query("UPDATE grabbed_torrents SET state = 'removed' WHERE hash = 'aaaa'")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        !states_for_hashes(&db, &["aaaa".to_string()])
            .await
            .contains_key("aaaa")
    );
    assert!(states_for_hashes(&db, &[]).await.is_empty());

    // But a later removed grab doesn't lift an older row's block, since
    // `is_blocklisted` still refuses the release.
    sqlx::query(
        "INSERT INTO grabbed_torrents (hash, torrent_name, series_id, episode_numbers, state, is_batch)
         VALUES ('bbbb', '[G] Show - 02', ?, '[2]', 'removed', 0)",
    )
    .bind(sid)
    .execute(&db)
    .await
    .unwrap();
    assert!(is_blocklisted(&db, "bbbb").await.unwrap());
    assert_eq!(
        states_for_hashes(&db, &["bbbb".to_string()])
            .await
            .get("bbbb")
            .map(String::as_str),
        Some("failed")
    );
}

#[tokio::test]
async fn whitelist_by_hash_marks_all_rows_for_hash() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let old = record_grab(&db, "cccc", "[G] Show - 03", sid, &[3], false)
        .await
        .unwrap()
        .unwrap();
    stamp_verification(&db, old, "misgrab", "{}").await.unwrap();
    mark_failed_by_hash_with_reason(&db, "cccc", "misgrab")
        .await
        .unwrap();
    // A restored grab is a new pending row with the same hash.
    let fresh = record_grab(&db, "cccc", "[G] Show - 03", sid, &[3], false)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(old, fresh);
    assert!(!is_whitelisted_hash(&db, "cccc", sid).await);
    assert_eq!(whitelist_by_hash(&db, "cccc", Some(sid)).await.unwrap(), 2);
    assert!(is_whitelisted_hash(&db, "cccc", sid).await);
    assert_eq!(
        get_verification(&db, fresh).await.as_deref(),
        Some("whitelisted")
    );
    assert!(
        list_misgrabs(&db, "romaji").await.unwrap().is_empty(),
        "reviewed_at hides it"
    );
}

#[tokio::test]
async fn unblocking_a_hash_for_one_series_keeps_another_series_misgrab_block() {
    // A misgrab for X ("not X") and a failure for Z. Unblocking it for
    // Z must keep X's verdict, or X's searches would grab it again.
    let db = misgrab_pool().await;
    let x = misgrab_series(&db, 1, "Show X").await;
    let z = misgrab_series(&db, 2, "Show Z").await;
    let x_grab = record_grab(&db, "eeee", "[G] Show Z - 01", x, &[1], false)
        .await
        .unwrap()
        .unwrap();
    stamp_verification(&db, x_grab, "misgrab", "{}")
        .await
        .unwrap();
    mark_failed_by_hash_with_reason(&db, "eeee", "misgrab")
        .await
        .unwrap();
    let z_failed = record_grab(&db, "eeee", "[G] Show Z - 01", z, &[1], false)
        .await
        .unwrap()
        .unwrap();
    mark_failed_with_reason(&db, z_failed, "client_error")
        .await
        .unwrap();
    let z_fresh = record_grab(&db, "eeee", "[G] Show Z - 01", z, &[1], false)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        unblock_by_hash(&db, "eeee", z_fresh, Some(z))
            .await
            .unwrap(),
        1
    );
    assert_eq!(whitelist_by_hash(&db, "eeee", Some(z)).await.unwrap(), 2);

    assert!(!is_blocklisted_for(&db, "eeee", Some(z)).await.unwrap());
    assert!(is_blocklisted_for(&db, "eeee", Some(x)).await.unwrap());
    assert!(blocklist_snapshot(&db, 1).await.rejects("eeee", "x", None));
    assert_eq!(
        get_verification(&db, x_grab).await.as_deref(),
        Some("misgrab")
    );
    assert_eq!(
        list_misgrabs(&db, "romaji").await.unwrap().len(),
        1,
        "X's verdict stays on the Misgrabs tab"
    );

    // Restore of X's own misgrab (scoped to X) clears X's block.
    assert_eq!(
        unblock_by_hash(&db, "eeee", z_fresh, Some(x))
            .await
            .unwrap(),
        1
    );
    assert!(!is_blocklisted_for(&db, "eeee", Some(x)).await.unwrap());
}

#[tokio::test]
async fn list_misgrabs_hides_reviewed_rows_and_parses_files_sample() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 21521, "Kowaremono").await;
    let id = record_grab(&db, "dddd", "[Group] Grisaia", sid, &[1], false)
        .await
        .unwrap()
        .unwrap();
    let detail = VerificationDetail {
        files: vec![
            "Grisaia - 01.mkv".to_string(),
            "Grisaia - 02.mkv".to_string(),
        ],
        file_count: 2,
        matched: None,
        reason: "no file matched".to_string(),
        notes: vec!["season mismatch".to_string()],
    };
    stamp_verification(&db, id, "misgrab", &serde_json::to_string(&detail).unwrap())
        .await
        .unwrap();
    set_misgrab_action(&db, id, "removed").await.unwrap();
    let rows = list_misgrabs(&db, "romaji").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].series_title, "Kowaremono");
    assert_eq!(rows[0].anilist_id, 21521);
    assert_eq!(rows[0].files_sample, detail.files);
    assert_eq!(rows[0].notes, vec!["season mismatch".to_string()]);
    assert_eq!(rows[0].status_label(), "Removed and blocklisted");
    assert_eq!(
        list_unhandled_misgrabs(&db).await.unwrap().len(),
        0,
        "action recorded"
    );
    mark_misgrab_reviewed(&db, id).await.unwrap();
    assert!(list_misgrabs(&db, "romaji").await.unwrap().is_empty());
}

#[tokio::test]
async fn get_all_pending_excludes_misgrab_rows_and_unverified_listing_respects_age() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let a = record_grab(&db, "eeee", "[G] Show - 04", sid, &[4], false)
        .await
        .unwrap()
        .unwrap();
    let b = record_grab(&db, "ffff", "[G] Show - 05", sid, &[5], false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(list_unverified_pending(&db, 0).await.unwrap().len(), 2);
    assert!(
        list_unverified_pending(&db, 3600).await.unwrap().is_empty(),
        "too young"
    );
    stamp_verification(&db, a, "misgrab", "{}").await.unwrap();
    let pending = get_all_pending(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, b);
    assert_eq!(list_unhandled_misgrabs(&db).await.unwrap().len(), 1);
    assert_eq!(list_unverified_pending(&db, 0).await.unwrap().len(), 1);
    assert_eq!(count_recent_misgrabs(&db, sid, 24).await, 1);
    set_source_url(&db, b, "magnet:?xt=urn:btih:ffff")
        .await
        .unwrap();
    assert_eq!(
        get_by_id(&db, b).await.unwrap().unwrap().source_url,
        "magnet:?xt=urn:btih:ffff"
    );
}

// ── Import robustness ────────────────────────────────────────────────

#[tokio::test]
async fn a_download_may_have_been_whole_once_its_expected_end_is_past() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let id = record_grab(&db, "whole", "[G] Show - 01", sid, &[1], false)
        .await
        .unwrap()
        .unwrap();
    let now = crate::services::datetime::now_unix();
    assert!(may_have_been_whole(&db, id, now).await, "never listed");

    set_whole_by(&db, id, Some(40)).await.unwrap();
    assert!(!may_have_been_whole(&db, id, now).await);
    assert!(may_have_been_whole(&db, id, now + 60).await);

    // Stopped since: nothing comes in.
    set_whole_by(&db, id, None).await.unwrap();
    assert!(!may_have_been_whole(&db, id, now + 60).await);

    set_whole_by(&db, id, Some(0)).await.unwrap();
    assert!(may_have_been_whole(&db, id, now + 5).await);

    mark_imported(&db, id).await.unwrap();
    record_grab(&db, "whole", "[G] Show - 01", sid, &[1], false)
        .await
        .unwrap();
    let kept: Option<i64> =
        sqlx::query_scalar("SELECT whole_by FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(kept, None, "a grab made again starts over");
}

#[tokio::test]
async fn completed_seen_stamp_is_first_writer_wins_and_reactivation_clears_it() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let id = record_grab(&db, "stall", "[G] Show - 01", sid, &[1], false)
        .await
        .unwrap()
        .unwrap();
    assert!(
        completed_seen_at(&db, id).await.is_none(),
        "unstamped at grab time"
    );

    stamp_completed_seen(&db, id).await.unwrap();
    let first = completed_seen_at(&db, id).await.expect("stamped");
    // Backdate, then stamp again: the original sighting must survive so
    // the stall timer measures the whole window, not the latest tick.
    sqlx::query(
        "UPDATE grabbed_torrents SET completed_seen_at = '2020-01-01 00:00:00' WHERE id = ?",
    )
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    stamp_completed_seen(&db, id).await.unwrap();
    assert_eq!(
        completed_seen_at(&db, id).await.as_deref(),
        Some("2020-01-01 00:00:00")
    );
    assert_ne!(first, "2020-01-01 00:00:00");

    // Re-grabbing an imported hash reactivates the row; the old stamp
    // would otherwise fail the re-import on its first complete tick.
    mark_imported(&db, id).await.unwrap();
    let again = record_grab(&db, "stall", "[G] Show - 01", sid, &[1], false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again, id, "reactivation reuses the row");
    assert!(
        completed_seen_at(&db, id).await.is_none(),
        "reactivation clears completed_seen_at"
    );
}

/// The new download starts with its label, whatever became of the old one's.
#[tokio::test]
async fn a_grab_again_forgets_that_the_label_was_taken_off() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let grab = || record_grab(&db, "label", "[G] Show - 01", sid, &[1], false);
    let id = grab().await.unwrap().unwrap();
    label_taken_off(&db, id).await.unwrap();
    mark_imported(&db, id).await.unwrap();
    assert_eq!(grab().await.unwrap(), Some(id));

    sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-1 hour')")
        .execute(&db)
        .await
        .unwrap();
    let row = get_by_id(&db, id).await.unwrap().unwrap();
    assert!(label_age_secs(&db, &row).await >= 3600);
}

/// Seconds are left to pass between a write and the look at it.
#[tokio::test]
async fn an_older_list_does_not_undo_what_is_known_of_a_label() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let id = record_grab(&db, "label", "[G] Show - 01", sid, &[1], false)
        .await
        .unwrap()
        .unwrap();
    let row = get_by_id(&db, id).await.unwrap().unwrap();
    let after = async |secs_ago| {
        label_seen(&db, id, secs_ago).await.unwrap();
        label_age_secs(&db, &row).await
    };

    assert!((100..110).contains(&after(100).await));
    assert!((60..70).contains(&after(60).await), "news");
    assert!((60..70).contains(&after(45).await), "hardly any");
    assert!((60..70).contains(&after(200).await), "an older list");

    label_taken_off(&db, id).await.unwrap();
    assert_eq!(after(200).await, 0, "from before it was taken off");
    assert!((5..15).contains(&after(5).await), "put back");
}

#[tokio::test]
async fn mark_failed_with_reason_sets_state_and_reason() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let id = record_grab(&db, "stall2", "[G] Show - 02", sid, &[2], false)
        .await
        .unwrap()
        .unwrap();
    mark_failed_with_reason(&db, id, "import_stalled")
        .await
        .unwrap();
    let (state, reason): (String, String) =
        sqlx::query_as("SELECT state, failure_reason FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(state, "failed");
    assert_eq!(reason, "import_stalled");
    assert!(is_blocklisted(&db, "stall2").await.unwrap());
    assert!(get_all_pending(&db).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_grab_cancelled_during_the_import_stays_removed() {
    // A copy-mode import runs for minutes; the user cancels meanwhile.
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 77, "Show").await;
    let id = crate::test_support::seed_grabbed_torrent(
        &db,
        series_id,
        "aabbccddeeff00112233445566778899aabbccdd",
        "pack",
        &[1],
    )
    .await;
    mark_removed(&db, id).await.unwrap();
    mark_imported(&db, id).await.unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(state, "removed");
}

#[tokio::test]
async fn only_another_series_live_grab_keeps_a_hash_in_use() {
    // Series B once grabbed this release as a misgrab. That dead row
    // must not count as B using the hash.
    let db = crate::test_support::in_memory_pool().await;
    let a = crate::test_support::seed_series(&db, 1201, "Show A").await;
    let b = crate::test_support::seed_series(&db, 1202, "Show B").await;
    let hash = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
    let b_grab = crate::test_support::seed_grabbed_torrent(&db, b, hash, "rel", &[1]).await;
    mark_failed_with_reason(&db, b_grab, "misgrab")
        .await
        .unwrap();
    let a_grab = crate::test_support::seed_grabbed_torrent(&db, a, hash, "rel", &[1]).await;
    assert!(!hash_in_use_elsewhere(&db, hash, a, a_grab).await);
    for dead in ["removed", "replaced"] {
        sqlx::query("UPDATE grabbed_torrents SET state = ? WHERE id = ?")
            .bind(dead)
            .bind(b_grab)
            .execute(&db)
            .await
            .unwrap();
        assert!(!hash_in_use_elsewhere(&db, hash, a, a_grab).await, "{dead}");
    }

    // The other way round, B's live grab keeps it, whatever state A's
    // own row is in and however the hash is cased.
    mark_failed(&db, a_grab).await.unwrap();
    sqlx::query("UPDATE grabbed_torrents SET state = 'imported' WHERE id = ?")
        .bind(b_grab)
        .execute(&db)
        .await
        .unwrap();
    assert!(hash_in_use_elsewhere(&db, &hash.to_uppercase(), a, a_grab).await);
}

// ── a grab row written ahead of the client call ──

async fn ahead_fixture() -> (SqlitePool, i64) {
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 1, "Show").await;
    (db, series_id)
}

fn ahead_spec<'a>(hash: &'a str, series_id: i64) -> GrabAhead<'a> {
    GrabAhead {
        usenet_post: None,
        hash,
        torrent_name: "[G] Show - 03",
        series_id,
        is_batch: false,
        download_client_id: Some(7),
        source_url: "magnet:?xt=urn:btih:abc",
        automatic: false,
        indexer_id: None,
    }
}

async fn rows(db: &SqlitePool) -> Vec<(i64, String, String, String)> {
    sqlx::query_as("SELECT id, hash, state, episode_numbers FROM grabbed_torrents ORDER BY id")
        .fetch_all(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_row_exists_before_the_client_is_asked_and_names_its_client() {
    // What a death between the row and the client's answer leaves: a
    // pending grab the reconcile can find in the right client.
    let (db, series_id) = ahead_fixture().await;
    let ahead = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    let id = ahead.id().expect("a row was written");

    let grab = get_by_id(&db, id).await.unwrap().unwrap();
    assert_eq!(grab.state, "pending");
    assert_eq!(grab.hash, "abc");
    assert_eq!(grab.series_id, series_id);
    assert_eq!(grab.download_client_id, Some(7));
    assert_eq!(grab.source_url, "magnet:?xt=urn:btih:abc");
    assert!(grab.episode_numbers.is_empty(), "filled in once sent");
    assert_eq!(get_all_pending(&db).await.unwrap().len(), 1);
    // Neither sent nor refused: the row stays for the reconcile.
    drop(ahead);
    assert_eq!(rows(&db).await.len(), 1);
}

#[tokio::test]
async fn sent_finishes_the_same_row() {
    let (db, series_id) = ahead_fixture().await;
    let ahead = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    let id = ahead.id().unwrap();

    let recorded = ahead
        .sent("ABC", "[G] Show - 03 (v2)", series_id, &[3], false)
        .await
        .unwrap();

    assert_eq!(recorded, Some(id), "one row, not a second one");
    assert_eq!(
        rows(&db).await,
        vec![(
            id,
            "ABC".to_string(),
            "pending".to_string(),
            "[3]".to_string()
        )]
    );
    let grab = get_by_id(&db, id).await.unwrap().unwrap();
    assert_eq!(grab.torrent_name, "[G] Show - 03 (v2)");
    assert_eq!(grab.download_client_id, Some(7), "the stamp survives");
}

#[tokio::test]
async fn refused_leaves_no_trace() {
    let (db, series_id) = ahead_fixture().await;
    AheadGrab::write(&db, ahead_spec("abc", series_id))
        .await
        .refused()
        .await;
    assert!(rows(&db).await.is_empty());
}

#[tokio::test]
async fn a_usenet_release_gets_no_row_ahead_and_is_recorded_once_sent() {
    // No info hash: the id is the client's to give, so a row written
    // now could not be matched to the download.
    let (db, series_id) = ahead_fixture().await;
    let ahead = AheadGrab::write(&db, ahead_spec("", series_id)).await;
    assert_eq!(ahead.id(), None);
    assert!(rows(&db).await.is_empty());

    let recorded = ahead
        .sent("SABnzbd_nzo_1", "Show.E03", series_id, &[3], false)
        .await
        .unwrap();
    let all = rows(&db).await;
    assert_eq!(all.len(), 1);
    assert_eq!(recorded, Some(all[0].0));
    assert_eq!(all[0].1, "SABnzbd_nzo_1");
}

#[tokio::test]
async fn a_live_row_for_the_hash_is_left_to_record_grab() {
    let (db, series_id) = ahead_fixture().await;

    // Pending: another flow owns it. Nothing is written, a refusal
    // deletes nothing, and `sent` reports the dedup as before.
    let owner = record_grab(&db, "abc", "[G] Show - 03", series_id, &[3], false)
        .await
        .unwrap()
        .unwrap();
    let ahead = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    assert_eq!(ahead.id(), None);
    ahead.refused().await;
    assert_eq!(rows(&db).await.len(), 1, "the owner's row is untouched");
    let again = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    assert_eq!(
        again
            .sent("abc", "[G] Show - 03", series_id, &[3], false)
            .await
            .unwrap(),
        None,
        "already in flight"
    );

    // Imported: a re-grab. The row is only reactivated once the client
    // has taken the release, so a refusal cannot un-import it.
    sqlx::query("UPDATE grabbed_torrents SET state = 'imported' WHERE id = ?")
        .bind(owner)
        .execute(&db)
        .await
        .unwrap();
    let regrab = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    assert_eq!(regrab.id(), None);
    regrab.refused().await;
    assert_eq!(rows(&db).await[0].2, "imported");
    let regrab = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    let reactivated = regrab
        .sent("abc", "[G] Show - 03", series_id, &[3], false)
        .await
        .unwrap();
    assert_eq!(reactivated, Some(owner));
    assert_eq!(rows(&db).await[0].2, "pending");
}

/// The client took over a minute to answer, and an import pass listed it
/// just before it did. Its list has no such download, and the row is old
/// enough to be judged by it.
#[tokio::test]
async fn a_list_older_than_the_clients_answer_does_not_end_the_grab() {
    let (db, series_id) = ahead_fixture().await;
    let ahead = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    let id = ahead.id().unwrap();
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-90 seconds')")
        .execute(&db)
        .await
        .unwrap();
    let as_listed = get_by_id(&db, id).await.unwrap().unwrap();
    assert!(!end_if_gone(&db, &as_listed).await.unwrap(), "being asked");

    let recorded = ahead
        .sent("abc", "[G] Show - 03", series_id, &[3], false)
        .await
        .unwrap();
    assert_eq!(recorded, Some(id));

    assert!(!end_if_gone(&db, &as_listed).await.unwrap(), "just taken");
    let grab = get_by_id(&db, id).await.unwrap().unwrap();
    assert_eq!(grab.state, "pending");
    // Its minute starts with the answer, and then it is judged as ever.
    let age = crate::services::datetime::sqlite_age_secs(&grab.grabbed_at).unwrap();
    assert!(age < 60, "{age}");
    assert!(end_if_gone(&db, &grab).await.unwrap());
    assert_eq!(rows(&db).await[0].2, "removed");
}

#[tokio::test]
async fn a_row_that_was_ended_meanwhile_does_not_lose_the_grab() {
    // A person cancelled the grab while the client was asked. The release
    // is in the client all the same, so it is recorded.
    let (db, series_id) = ahead_fixture().await;
    let ahead = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    let first = ahead.id().unwrap();
    mark_removed(&db, first).await.unwrap();

    let recorded = ahead
        .sent("abc", "[G] Show - 03", series_id, &[3], false)
        .await
        .unwrap()
        .expect("recorded afresh");
    assert_ne!(recorded, first);
    let grab = get_by_id(&db, recorded).await.unwrap().unwrap();
    assert_eq!(grab.state, "pending");
    assert_eq!(grab.episode_numbers, vec![3]);
}

#[test]
fn episodes_are_labels_one_a_run() {
    let labels = |eps: &[i32]| episode_run_labels(eps);
    assert_eq!(labels(&[]), Vec::<String>::new());
    assert_eq!(labels(&[5]), vec!["E05"]);
    // A pack is one label, whatever its length.
    assert_eq!(
        labels(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
        vec!["E01-E12"]
    );
    assert_eq!(labels(&[5, 6]), vec!["E05-E06"]);
    // Episodes picked apart are a label each, runs among them folded.
    assert_eq!(
        labels(&[1, 2, 3, 7, 9, 10]),
        vec!["E01-E03", "E07", "E09-E10"]
    );
    // Out of order and listed twice read the same.
    assert_eq!(labels(&[3, 1, 2, 2, 7]), vec!["E01-E03", "E07"]);
    // Three digits keep all three.
    assert_eq!(labels(&[1150, 1151]), vec!["E1150-E1151"]);
    // Past six labels the last counts the episodes left out, a run
    // counted by its length.
    assert_eq!(
        labels(&[1, 3, 5, 7, 9, 11, 13, 20, 21, 22]),
        vec!["E01", "E03", "E05", "E07", "E09", "E11", "+4 more"]
    );
    // Exactly six fit.
    assert_eq!(labels(&[1, 3, 5, 7, 9, 11]).len(), 6);
}

// ── Who chose the release ─────────────────────────────────────────────

/// A row is a person's pick until an automatic grab path says
/// otherwise, and a re-grab of an imported hash starts over: the flag
/// belongs to the grab, not to the hash.
#[tokio::test]
async fn automatic_is_off_until_marked_and_cleared_by_a_regrab() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");
    let (id, hash) = pr_c_seed_a_grab(&db).await;
    assert!(!is_automatic(&db, id).await, "unmarked reads as by hand");
    assert!(!is_automatic(&db, id + 1000).await, "so does a missing row");

    mark_automatic(&db, id).await.unwrap();
    assert!(is_automatic(&db, id).await);

    mark_imported(&db, id).await.unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT series_id FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
    let regrabbed = record_grab(&db, &hash, "[Group] Show - 01.mkv", series_id, &[1], false)
        .await
        .unwrap();
    assert_eq!(regrabbed, Some(id), "the imported row is reactivated");
    assert!(!is_automatic(&db, id).await);
}

/// An automatic grab's row carries the mark from the moment it exists,
/// however it is written (ahead, after the client answered, or
/// reactivated). A person's grab never gets it.
#[tokio::test]
async fn an_automatic_grabs_row_says_so_however_it_is_written() {
    fn automatic<'a>(hash: &'a str, series_id: i64) -> GrabAhead<'a> {
        GrabAhead {
            usenet_post: None,
            automatic: true,
            ..ahead_spec(hash, series_id)
        }
    }
    let (db, series_id) = ahead_fixture().await;

    // Written ahead: marked before the client is asked, and after.
    let ahead = AheadGrab::write(&db, automatic("abc", series_id)).await;
    let id = ahead.id().unwrap();
    assert!(is_automatic(&db, id).await, "on the row written ahead");
    let sent = ahead.sent("abc", "[G] Show - 03", series_id, &[3], false);
    assert_eq!(sent.await.unwrap(), Some(id));
    assert!(is_automatic(&db, id).await, "kept once the client answered");

    // No hash to write ahead by: marked when it is recorded.
    let ahead = AheadGrab::write(&db, automatic("", series_id)).await;
    assert_eq!(ahead.id(), None);
    let usenet = ahead
        .sent("SABnzbd_nzo_1", "Show.E04", series_id, &[4], false)
        .await
        .unwrap()
        .unwrap();
    assert!(is_automatic(&db, usenet).await);

    // A re-grab of an imported release: the reactivated row is marked.
    mark_imported(&db, id).await.unwrap();
    let ahead = AheadGrab::write(&db, automatic("abc", series_id)).await;
    assert_eq!(ahead.id(), None, "the imported row stands in the way");
    let sent = ahead.sent("abc", "[G] Show - 03", series_id, &[3], false);
    assert_eq!(sent.await.unwrap(), Some(id));
    assert!(is_automatic(&db, id).await);

    // The same three for a release a person picked.
    mark_imported(&db, id).await.unwrap();
    let ahead = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    let sent = ahead.sent("abc", "[G] Show - 03", series_id, &[3], false);
    assert_eq!(sent.await.unwrap(), Some(id));
    assert!(
        !is_automatic(&db, id).await,
        "a re-grab by hand starts over"
    );
    let by_hand = AheadGrab::write(&db, ahead_spec("def", series_id)).await;
    assert!(!is_automatic(&db, by_hand.id().unwrap()).await);
    by_hand.refused().await;
}

/// The auto search buttons: neither an automatic grab nor a person's pick,
/// however the row is written.
#[tokio::test]
async fn a_grab_a_persons_search_found_says_so_however_it_is_written() {
    let (db, series_id) = ahead_fixture().await;
    let write = async |hash| {
        let ahead = AheadGrab::write(&db, ahead_spec(hash, series_id)).await;
        ahead.found_by_search().await
    };
    let assert_found = async |id| {
        assert!(!is_automatic(&db, id).await);
        assert!(!is_picked_by_person(&db, id).await);
    };

    let ahead = write("abc").await;
    let id = ahead.id().unwrap();
    assert_found(id).await;
    let sent = ahead.sent("abc", "[G] Show - 03", series_id, &[3], false);
    assert_eq!(sent.await.unwrap(), Some(id));
    assert_found(id).await;

    let ahead = write("").await;
    let sent = ahead.sent("SABnzbd_nzo_1", "Show.E04", series_id, &[4], false);
    assert_found(sent.await.unwrap().unwrap()).await;

    // Taken again after its import, first by a search and then by hand.
    mark_imported(&db, id).await.unwrap();
    let sent = write("abc").await;
    let sent = sent.sent("abc", "[G] Show - 03", series_id, &[3], false);
    assert_eq!(sent.await.unwrap(), Some(id));
    assert_found(id).await;
    mark_imported(&db, id).await.unwrap();
    let ahead = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    let sent = ahead.sent("abc", "[G] Show - 03", series_id, &[3], false);
    assert_eq!(sent.await.unwrap(), Some(id));
    assert!(is_picked_by_person(&db, id).await);
}

/// The button that looks for a pack with the missing episodes: a grab of its
/// own kind, whose files are judged, however the row is written. The
/// settings that judge them go with it.
#[tokio::test]
async fn a_grab_the_batch_search_found_says_so_however_it_is_written() {
    let (db, series_id) = ahead_fixture().await;
    crate::models::config::save_config(&db, &crate::models::config::Config::default())
        .await
        .unwrap();
    let write = async |hash| {
        let ahead = AheadGrab::write(&db, ahead_spec(hash, series_id)).await;
        ahead.found_by_batch_search().await
    };
    let assert_found = async |id| {
        assert!(is_found_by_batch_search(&db, id).await);
        assert!(!is_automatic(&db, id).await);
        assert!(!is_picked_by_person(&db, id).await);
        let settings: Option<String> =
            sqlx::query_scalar("SELECT upgrade_settings FROM grabbed_torrents WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(settings.is_some());
    };

    let ahead = write("abc").await;
    let id = ahead.id().unwrap();
    assert_found(id).await;
    let sent = ahead.sent("abc", "[G] Show - 01-03", series_id, &[1, 2, 3], true);
    assert_eq!(sent.await.unwrap(), Some(id));
    assert_found(id).await;

    let ahead = write("").await;
    let sent = ahead.sent("SABnzbd_nzo_1", "Show.S01", series_id, &[4], true);
    assert_found(sent.await.unwrap().unwrap()).await;

    // The button of one episode is not it, and neither is a pick.
    let one = AheadGrab::write(&db, ahead_spec("def", series_id)).await;
    let one = one.found_by_search().await;
    assert!(!is_found_by_batch_search(&db, one.id().unwrap()).await);
    let picked = AheadGrab::write(&db, ahead_spec("ghi", series_id)).await;
    assert!(!is_found_by_batch_search(&db, picked.id().unwrap()).await);
}

/// An automatic grab's row keeps the upgrade settings it was chosen
/// under, however it is written, and a re-grab takes the ones in force
/// then. A row without them (a person's pick, an older row) reads as
/// unchanged.
#[tokio::test]
async fn an_automatic_grab_remembers_the_upgrade_settings_it_was_chosen_under() {
    let (db, series_id) = ahead_fixture().await;
    sqlx::query("INSERT OR IGNORE INTO config (id) VALUES (1)")
        .execute(&db)
        .await
        .unwrap();
    let automatic = |hash: &'static str| GrabAhead {
        automatic: true,
        ..ahead_spec(hash, series_id)
    };
    let set = async |sql: &'static str| {
        sqlx::query(sql).execute(&db).await.unwrap();
    };
    let ahead = AheadGrab::write(&db, automatic("abc")).await;
    let id = ahead.id().unwrap();
    let sent = ahead.sent("abc", "[G] Show - 03", series_id, &[3], false);
    assert_eq!(sent.await.unwrap(), Some(id));
    let ahead = AheadGrab::write(&db, automatic("")).await;
    let sent = ahead.sent("SABnzbd_nzo_1", "Show.E04", series_id, &[4], false);
    let usenet = sent.await.unwrap().unwrap();
    let ahead = AheadGrab::write(&db, ahead_spec("def", series_id)).await;
    let by_hand = ahead.id().unwrap();
    assert!(!upgrade_settings_changed(&db, id).await);
    assert!(!upgrade_settings_changed(&db, usenet).await);

    // Settings that decide no upgrade don't count.
    set("UPDATE config SET title_language = 'native', preferred_resolution = '720'").await;
    assert!(!upgrade_settings_changed(&db, id).await);

    // Changed and changed back is not changed.
    set("UPDATE config SET custom_format_upgrade_increment = 50").await;
    assert!(upgrade_settings_changed(&db, id).await);
    assert!(upgrade_settings_changed(&db, usenet).await);
    assert!(!upgrade_settings_changed(&db, by_hand).await);
    set("UPDATE config SET custom_format_upgrade_increment = 1").await;
    assert!(!upgrade_settings_changed(&db, id).await);

    let origin = crate::models::custom_formats::ORIGIN_MANUAL;
    let format = crate::models::custom_formats::insert(&db, "F", None, "{}", 10, origin)
        .await
        .unwrap();
    assert!(upgrade_settings_changed(&db, id).await, "a new format");

    // Grabbed again: judged by the settings of that moment.
    mark_imported(&db, id).await.unwrap();
    let ahead = AheadGrab::write(&db, automatic("abc")).await;
    let sent = ahead.sent("abc", "[G] Show - 03", series_id, &[3], false);
    assert_eq!(sent.await.unwrap(), Some(id));
    assert!(!upgrade_settings_changed(&db, id).await);
    sqlx::query("UPDATE custom_format_scores SET score = 20 WHERE custom_format_id = ?")
        .bind(format)
        .execute(&db)
        .await
        .unwrap();
    assert!(upgrade_settings_changed(&db, id).await, "its new score");
}

/// A search that read the settings before the user changed them says so,
/// for a row written ahead and for one recorded after the client answered.
#[tokio::test]
async fn a_grab_chosen_under_earlier_settings_reads_as_changed() {
    use crate::services::source::{UpgradePolicy, UpgradeSettings};

    let (db, series_id) = ahead_fixture().await;
    sqlx::query("INSERT OR IGNORE INTO config (id) VALUES (1)")
        .execute(&db)
        .await
        .unwrap();
    // One pinned episode and one that is not.
    for (episode, pinned) in [(1, false), (2, true)] {
        sqlx::query(
            "INSERT INTO episode_quality_tags (series_id, episode_number, manual_override) \
             VALUES (?, ?, ?)",
        )
        .bind(series_id)
        .bind(episode)
        .bind(pinned)
        .execute(&db)
        .await
        .unwrap();
    }
    let chosen_under = async || {
        let config = crate::models::config::get_config(&db)
            .await
            .unwrap()
            .unwrap();
        let tags = crate::models::episode_tags::get_for_series(&db, series_id)
            .await
            .unwrap();
        UpgradeSettings::read(&db, &UpgradePolicy::from_config(&config))
            .await
            .for_series(true, tags.values())
    };
    let grab = async |hash: &'static str, sent_as: &str, settings: Option<String>| {
        let spec = GrabAhead {
            automatic: true,
            ..ahead_spec(hash, series_id)
        };
        AheadGrab::write_chosen_under(&db, spec, settings)
            .await
            .sent(sent_as, "[G] Show - 03", series_id, &[3], false)
            .await
            .unwrap()
            .unwrap()
    };

    let settings = chosen_under().await;
    assert!(settings.is_some());
    let torrent = grab("abc", "abc", settings.clone()).await;
    let usenet = grab("", "SABnzbd_nzo_1", settings.clone()).await;
    assert!(!upgrade_settings_changed(&db, torrent).await);
    assert!(!upgrade_settings_changed(&db, usenet).await);

    sqlx::query("UPDATE config SET custom_format_upgrade_increment = 50")
        .execute(&db)
        .await
        .unwrap();
    let torrent = grab("def", "def", settings.clone()).await;
    let usenet = grab("", "SABnzbd_nzo_2", settings).await;
    let since = grab("123", "123", chosen_under().await).await;
    assert!(upgrade_settings_changed(&db, torrent).await);
    assert!(upgrade_settings_changed(&db, usenet).await);
    assert!(!upgrade_settings_changed(&db, since).await);
}

// ── State writes made from an old read ────────────────────────────────

async fn state_of(db: &SqlitePool, id: i64) -> (String, String) {
    sqlx::query_as("SELECT state, failure_reason FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_guarded_writes_change_a_pending_grab_only() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");
    let (id, _) = pr_c_seed_a_grab(&db).await;

    // Imported since the caller read it as pending: neither write lands.
    mark_imported(&db, id).await.unwrap();
    assert!(!mark_removed_if_pending(&db, id).await.unwrap());
    assert!(
        !mark_failed_if_pending(&db, id, "client_error")
            .await
            .unwrap()
    );
    assert_eq!(state_of(&db, id).await, ("imported".into(), String::new()));

    // Cancelled since: a failure does not put it on the blocklist.
    mark_removed(&db, id).await.unwrap();
    assert!(!mark_failed_if_pending(&db, id, "").await.unwrap());
    assert_eq!(state_of(&db, id).await.0, "removed");

    // Still pending: both work as the unguarded ones do.
    sqlx::query("UPDATE grabbed_torrents SET state = 'pending' WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        mark_failed_if_pending(&db, id, "client_error")
            .await
            .unwrap()
    );
    assert_eq!(
        state_of(&db, id).await,
        ("failed".into(), "client_error".into())
    );
    sqlx::query("UPDATE grabbed_torrents SET state = 'pending' WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    assert!(mark_removed_if_pending(&db, id).await.unwrap());
    assert_eq!(state_of(&db, id).await.0, "removed");
}

// ── Ending a grab and filing it ───────────────────────────────────────

/// A person ending a grab (Cancel download, Mark failed) and the import
/// placing its files go through one gate: the grab is ended, or it is
/// filed, never both.
#[tokio::test]
async fn a_grab_is_ended_or_filed_never_both() {
    async fn grab(db: &SqlitePool, series_id: i64, hash: &str) -> i64 {
        record_grab(db, hash, "[G] Show - 01", series_id, &[1], false)
            .await
            .unwrap()
            .unwrap()
    }
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 1, "Show").await;

    // The import has begun filing it: an ending is refused, and says why.
    let filed = grab(&db, series_id, "filed").await;
    let filing = begin_filing(&db, filed)
        .await
        .expect("pending, so the import's");
    for ending in [Ending::Removed, Ending::Failed] {
        assert_eq!(
            end_unless_filing(&db, filed, ending).await.unwrap(),
            Ended::BeingImported
        );
    }
    assert_eq!(state_of(&db, filed).await.0, "pending");
    // Another grab is not held by it.
    let other = grab(&db, series_id, "other").await;
    assert_eq!(
        end_unless_filing(&db, other, Ending::Failed).await.unwrap(),
        Ended::Yes
    );
    assert_eq!(state_of(&db, other).await.0, "failed");
    // The outcome is written under the hold, in one statement.
    assert!(mark_imported_as(&db, filed, "partial").await.unwrap());
    drop(filing);
    assert_eq!(
        end_unless_filing(&db, filed, Ending::Removed)
            .await
            .unwrap(),
        Ended::NotPending
    );
    assert_eq!(state_of(&db, filed).await.0, "imported");
    assert_eq!(import_mode(&db, filed).await.as_deref(), Some("partial"));

    // Ended first: the import finds the grab is not its to file, and
    // an outcome written anyway does not bring it back.
    let ended = grab(&db, series_id, "ended").await;
    assert_eq!(
        end_unless_filing(&db, ended, Ending::Removed)
            .await
            .unwrap(),
        Ended::Yes
    );
    assert!(begin_filing(&db, ended).await.is_none());
    assert!(!mark_imported_as(&db, ended, "hardlink").await.unwrap());
    assert_eq!(state_of(&db, ended).await.0, "removed");
    assert_eq!(import_mode(&db, ended).await, None);
}

/// The gate is a grab's in one database. Two databases in one process
/// (the tests under plain `cargo test`) have grabs of the same id.
#[tokio::test]
async fn a_gate_holds_one_databases_grab() {
    let mut ids = Vec::new();
    let mut dbs = Vec::new();
    for _ in 0..2 {
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show").await;
        let id = record_grab(&db, "same", "[G] Show - 01", series_id, &[1], false)
            .await
            .unwrap()
            .unwrap();
        ids.push(id);
        dbs.push(db);
    }
    assert_eq!(ids[0], ids[1]);

    let _filing = begin_filing(&dbs[0], ids[0]).await.unwrap();

    assert_eq!(
        end_unless_filing(&dbs[1], ids[1], Ending::Removed)
            .await
            .unwrap(),
        Ended::Yes
    );
    assert_eq!(
        end_unless_filing(&dbs[0].clone(), ids[0], Ending::Removed)
            .await
            .unwrap(),
        Ended::BeingImported,
        "a clone of the pool is the same database"
    );
}

// ── a grab and the removal of its series ──

/// A series under an id no other test's database uses, so the gate
/// (process-wide, by id) is this test's alone under plain `cargo test`.
async fn gated_series(db: &SqlitePool, id: i64) -> i64 {
    sqlx::query(
        "INSERT INTO series (id, anilist_id, title, title_romaji, folder_name) \
         VALUES (?, ?, 'Gated', 'Gated', 'Gated')",
    )
    .bind(id)
    .bind(id)
    .execute(db)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn a_grab_for_a_series_that_is_gone_is_not_written_and_says_so() {
    // A search that outlived the removal of its series: the release
    // must not be sent, since nothing could record it.
    let db = crate::test_support::in_memory_pool().await;
    let series_id = gated_series(&db, 918_001).await;
    let there = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;
    assert!(!there.series_gone());
    there.refused().await;

    series::remove(&db, series_id).await.unwrap();

    for hash in ["abc", ""] {
        let ahead = AheadGrab::write(&db, ahead_spec(hash, series_id)).await;
        assert!(ahead.series_gone(), "hash {hash:?}");
        assert_eq!(ahead.id(), None);
    }
    assert!(rows(&db).await.is_empty());
}

#[tokio::test]
async fn a_series_is_not_removed_while_a_grab_for_it_is_being_sent() {
    // The removal waits for the client's answer, so the grab it then
    // takes with the series is one whose download is in the client.
    let db = crate::test_support::in_memory_pool().await;
    let series_id = gated_series(&db, 918_002).await;
    let ahead = AheadGrab::write(&db, ahead_spec("abc", series_id)).await;

    let removal = {
        let db = db.clone();
        tokio::spawn(async move { series::remove_listing_live_grabs(&db, series_id).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!removal.is_finished(), "removed under a grab in flight");

    let id = ahead
        .sent("abc", "[G] Show - 03", series_id, &[3], false)
        .await
        .unwrap()
        .expect("recorded");
    let departed = removal.await.unwrap().unwrap();
    assert_eq!(departed.len(), 1);
    assert_eq!((departed[0].id, departed[0].hash.as_str()), (id, "abc"));
    assert_eq!(departed[0].download_client_id, Some(7));
    assert!(rows(&db).await.is_empty());
}

#[tokio::test]
async fn only_a_live_grab_is_handed_to_a_sibling() {
    // A failed pack is the removed series' blocklist entry, not a
    // download the sibling is waiting for.
    let db = crate::test_support::in_memory_pool().await;
    let parent = crate::test_support::seed_series(&db, 31, "Parent").await;
    let sibling = crate::test_support::seed_series(&db, 32, "Sibling").await;
    let mut ids = Vec::new();
    for (hash, state) in [("live", "imported"), ("dead", "failed")] {
        let id = record_grab(&db, hash, "[G] Pack", parent, &[1, 2], true)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET state = ? WHERE id = ?")
            .bind(state)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        record_grab_series_routes(
            &db,
            &[GrabSeriesRoute {
                grab_id: id,
                series_id: sibling,
                file_indices: vec![2],
                episode_numbers: vec![7],
                matched_subtitle: String::new(),
                episode_offset: 0,
            }],
        )
        .await
        .unwrap();
        ids.push(id);
    }

    assert_eq!(
        hand_shared_grabs_to_siblings(&db, parent, None)
            .await
            .unwrap(),
        1
    );

    let live = get_by_id(&db, ids[0]).await.unwrap().unwrap();
    assert_eq!((live.series_id, live.state.as_str()), (sibling, "imported"));
    assert_eq!(live.episode_numbers, vec![7]);
    assert!(imports_routed_files_only(&db, ids[0]).await);
    let dead = get_by_id(&db, ids[1]).await.unwrap().unwrap();
    assert_eq!(dead.series_id, parent);
    assert!(!imports_routed_files_only(&db, ids[1]).await);
}

#[tokio::test]
async fn a_pack_that_fed_a_removed_series_keeps_to_its_other_routes() {
    // The other direction of the hand-over: the pack's own series
    // stays and a sibling it also files episodes for is removed. The
    // sibling's route goes with it, and the files it named must not
    // fall back to the pack's own series.
    let db = crate::test_support::in_memory_pool().await;
    let parent = crate::test_support::seed_series(&db, 41, "Parent").await;
    let sibling = crate::test_support::seed_series(&db, 42, "Sibling").await;
    let pack = record_grab(&db, "pack", "[G] Pack", parent, &[1], true)
        .await
        .unwrap()
        .unwrap();
    let plain = record_grab(&db, "plain", "[G] Parent - 05", parent, &[5], false)
        .await
        .unwrap()
        .unwrap();
    let route = |series_id, file: usize| GrabSeriesRoute {
        grab_id: pack,
        series_id,
        file_indices: vec![file],
        episode_numbers: vec![1],
        matched_subtitle: String::new(),
        episode_offset: 0,
    };
    record_grab_series_routes(&db, &[route(parent, 0), route(sibling, 1)])
        .await
        .unwrap();
    assert!(!imports_routed_files_only(&db, pack).await);

    series::remove(&db, sibling).await.unwrap();

    let routes = get_series_routes(&db, pack).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(
        (routes[0].series_id, &routes[0].file_indices),
        (parent, &vec![0])
    );
    assert!(imports_routed_files_only(&db, pack).await);
    assert!(!imports_routed_files_only(&db, plain).await);
    let row = get_by_id(&db, pack).await.unwrap().unwrap();
    assert_eq!((row.series_id, row.state.as_str()), (parent, "pending"));
}

// ── a hash grabbed again ──

#[tokio::test]
async fn a_regrab_for_another_series_starts_with_no_verdict_and_no_routes() {
    // An imported release grabbed again for another series reactivates
    // the same row. It must drop the first series' verdict, or the
    // import never judges the files for the second, and drop the old
    // pack routes.
    let db = crate::test_support::in_memory_pool().await;
    let first = crate::test_support::seed_series(&db, 41, "First").await;
    let second = crate::test_support::seed_series(&db, 42, "Second").await;
    let id = record_grab(&db, "regrab", "[G] First - 04", first, &[4], true)
        .await
        .unwrap()
        .unwrap();
    stamp_verification(&db, id, "verified", r#"{"reason":"file names \"First\""}"#)
        .await
        .unwrap();
    record_grab_series_routes(
        &db,
        &[GrabSeriesRoute {
            grab_id: id,
            series_id: first,
            file_indices: vec![0],
            episode_numbers: vec![4],
            matched_subtitle: String::new(),
            episode_offset: 0,
        }],
    )
    .await
    .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET routed_files_only = 1 WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    mark_imported(&db, id).await.unwrap();

    let again = record_grab(&db, "regrab", "[G] First - 04", second, &[4], false)
        .await
        .unwrap();

    assert_eq!(again, Some(id), "the imported row is reactivated");
    assert_eq!(get_verification(&db, id).await, None, "judged afresh");
    assert_eq!(get_verification_detail(&db, id).await.reason, "");
    assert!(get_series_routes(&db, id).await.unwrap().is_empty());
    assert!(!imports_routed_files_only(&db, id).await);
}

#[tokio::test]
async fn a_whitelist_is_for_the_series_it_was_given_for() {
    // Restore says "this release is series A's". A later grab of it for
    // series B must still be judged.
    let db = crate::test_support::in_memory_pool().await;
    let a = crate::test_support::seed_series(&db, 51, "A").await;
    let b = crate::test_support::seed_series(&db, 52, "B").await;
    let of_a = record_grab(&db, "wl", "[G] Pack", a, &[1], false)
        .await
        .unwrap()
        .unwrap();
    mark_failed_by_hash_with_reason(&db, "wl", "misgrab")
        .await
        .unwrap();
    // B's earlier grab of the release, long over.
    let of_b = record_grab(&db, "wl", "[G] Pack", b, &[1], false)
        .await
        .unwrap()
        .unwrap();
    mark_removed(&db, of_b).await.unwrap();

    whitelist_by_hash(&db, "wl", Some(a)).await.unwrap();

    assert_eq!(
        get_verification(&db, of_a).await.as_deref(),
        Some("whitelisted")
    );
    assert_eq!(get_verification(&db, of_b).await, None);
    assert!(is_whitelisted_hash(&db, "wl", a).await);
    assert!(!is_whitelisted_hash(&db, "wl", b).await);
}

#[tokio::test]
async fn a_series_removal_asks_only_for_downloads_that_can_still_be_there() {
    // A grab cancelled long ago, one an upgrade replaced, and one the
    // client cleanup already took out must not be sent for deletion: a
    // client may fault on an unknown hash, or hold a torrent the user
    // re-added by hand under it.
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 61, "Show").await;
    for (hash, state) in [
        ("live", "pending"),
        ("landed", "imported"),
        ("blocked", "failed"),
        ("cancelled", "removed"),
        ("upgraded", "replaced"),
        ("swept", "imported"),
    ] {
        let id = record_grab(&db, hash, "[G] Show", series_id, &[1], false)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET state = ? WHERE id = ?")
            .bind(state)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        if hash == "swept" {
            stamp_client_removed(&db, id).await.unwrap();
        }
    }
    let mut hashes: Vec<String> = get_all_for_series(&db, series_id)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, hash, _)| hash)
        .collect();
    hashes.sort();
    assert_eq!(hashes, vec!["blocked", "landed", "live"]);
}

/// A pack RSS is already downloading, picked by hand from another
/// episode's list, becomes the person's grab (no longer automatic).
#[tokio::test]
async fn a_grab_joined_by_hand_is_no_longer_automatic() {
    let db = crate::test_support::in_memory_pool().await;
    let series = crate::test_support::seed_series(&db, 1, "Show").await;
    let id = record_grab(&db, "joined", "[N] Show - 01-02 (480p)", series, &[2], true)
        .await
        .unwrap()
        .unwrap();
    mark_automatic(&db, id).await.unwrap();

    let joined = join_pending_grab(&db, "joined", series, &[1], ChosenBy::Person)
        .await
        .unwrap();

    assert_eq!(joined, Some(id));
    assert!(!is_automatic(&db, id).await);
    // A row that names no episode claims every file already, and is
    // joined all the same.
    let bare = record_grab(&db, "bare", "[N] Show", series, &[], true)
        .await
        .unwrap()
        .unwrap();
    mark_automatic(&db, bare).await.unwrap();
    assert_eq!(
        join_pending_grab(&db, "bare", series, &[1], ChosenBy::Person)
            .await
            .unwrap(),
        Some(bare)
    );
    assert!(!is_automatic(&db, bare).await);
    // One Ryokan joins by itself stays its own.
    mark_automatic(&db, bare).await.unwrap();
    join_pending_grab(&db, "bare", series, &[2], ChosenBy::Ryokan)
        .await
        .unwrap();
    assert!(is_automatic(&db, bare).await);
    // One that a person's search finds is theirs to land over a file, and
    // still no release they looked at. One they did look at stays that.
    join_pending_grab(&db, "bare", series, &[2], ChosenBy::Search)
        .await
        .unwrap();
    assert!(!is_automatic(&db, bare).await);
    assert!(!is_picked_by_person(&db, bare).await);
    join_pending_grab(&db, "bare", series, &[2], ChosenBy::Person)
        .await
        .unwrap();
    join_pending_grab(&db, "bare", series, &[2], ChosenBy::Search)
        .await
        .unwrap();
    assert!(is_picked_by_person(&db, bare).await);
}

/// The batch search that comes upon a pack already downloading takes over
/// one Ryokan grabbed by itself. It takes nothing from what a person asked
/// for before.
#[tokio::test]
async fn a_batch_search_joins_a_grab_without_taking_back_what_was_asked_for() {
    let db = crate::test_support::in_memory_pool().await;
    let series = crate::test_support::seed_series(&db, 1, "Show").await;
    let id = record_grab(&db, "pack", "[N] Show - 01-02", series, &[2], true)
        .await
        .unwrap()
        .unwrap();
    mark_automatic(&db, id).await.unwrap();

    join_pending_grab(&db, "pack", series, &[1], ChosenBy::BatchSearch)
        .await
        .unwrap();
    assert!(is_found_by_batch_search(&db, id).await);

    for asked in [ChosenBy::Search, ChosenBy::Person] {
        join_pending_grab(&db, "pack", series, &[1], asked)
            .await
            .unwrap();
        join_pending_grab(&db, "pack", series, &[1], ChosenBy::BatchSearch)
            .await
            .unwrap();
        assert!(!is_found_by_batch_search(&db, id).await, "{asked:?}");
        assert!(!is_automatic(&db, id).await, "{asked:?}");
    }
}

/// A join the busy database refused is no "nothing to join": the pick would
/// end with its episodes on no grab. Sent again, it is the whole join.
#[tokio::test]
async fn a_join_the_database_refused_is_an_error() {
    for refused in ["automatic", "episode_numbers"] {
        let db = crate::test_support::in_memory_pool().await;
        let series = crate::test_support::seed_series(&db, 1, "Show").await;
        let id = record_grab(&db, "joined", "[N] Show - 01-02 (480p)", series, &[2], true)
            .await
            .unwrap()
            .unwrap();
        mark_automatic(&db, id).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER busy BEFORE UPDATE OF {refused} ON grabbed_torrents \
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END"
        )))
        .execute(&db)
        .await
        .unwrap();
        let join = |hash: &'static str| {
            let db = db.clone();
            async move { join_pending_grab(&db, hash, series, &[1], ChosenBy::Person).await }
        };

        let error = join("joined").await.expect_err(refused);
        assert!(error.to_string().contains("database is locked"), "{error}");
        assert_eq!(join("other").await.unwrap(), None, "no grab has the hash");

        sqlx::query("DROP TRIGGER busy").execute(&db).await.unwrap();
        assert_eq!(join("joined").await.unwrap(), Some(id), "{refused}");
        let grab = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(grab.episode_numbers, [1, 2], "{refused}");
        assert!(!is_automatic(&db, id).await, "{refused}");
    }
}

/// A grab that has it all already is joined without a write, which a locked
/// database would refuse.
#[tokio::test]
async fn a_join_with_nothing_to_write_is_not_refused() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = crate::test_support::lockable_pool(dir.path()).await;
    let series = crate::test_support::seed_series(&db, 1, "Show").await;
    for (hash, episodes) in [("picked", &[1, 2][..]), ("ahead", &[]), ("found", &[1, 2])] {
        record_grab(&db, hash, "[N] Show (480p)", series, episodes, true)
            .await
            .unwrap()
            .unwrap();
    }
    let join = |hash: &'static str, episode: i32, chosen: ChosenBy| {
        let db = db.clone();
        async move { join_pending_grab(&db, hash, series, &[episode], chosen).await }
    };
    let found = join("found", 1, ChosenBy::Person).await.unwrap().unwrap();
    mark_automatic(&db, found).await.unwrap();
    join("found", 1, ChosenBy::Search).await.unwrap();

    let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    for (hash, episode, chosen, joins) in [
        ("picked", 2, ChosenBy::Person, true),
        ("picked", 2, ChosenBy::Search, true),
        ("ahead", 2, ChosenBy::Person, true),
        ("found", 2, ChosenBy::Search, true),
        ("found", 2, ChosenBy::BatchSearch, true),
        ("found", 2, ChosenBy::Ryokan, true),
        // The person's pick is news to the grab, and so is the episode.
        ("found", 2, ChosenBy::Person, false),
        ("picked", 3, ChosenBy::Person, false),
    ] {
        let joined = join(hash, episode, chosen).await;
        assert_eq!(
            matches!(joined, Ok(Some(_))),
            joins,
            "{hash} {episode} {chosen:?}: {joined:?}"
        );
        assert_eq!(joined.is_err(), !joins, "{hash} {episode} {chosen:?}");
    }
    writer.rollback().await.unwrap();
}

/// A release the client never got from the indexer is off the blocklist,
/// except while its replacement is searched for. A restart ends that too.
#[tokio::test]
async fn a_release_that_was_never_fetched_is_blocked_only_during_the_re_search() {
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
    let other_series = crate::test_support::seed_series(&db, 2, "Other Show").await;
    let release = "[Group] Show Title - 05 (1080p)";
    let bad_release = "[Bad] Show Title - 05 (1080p)";
    let mut refused = Vec::new();
    for sid in [series_id, other_series] {
        let id = record_grab(&db, &format!("nzo-{sid}"), release, sid, &[5], false)
            .await
            .unwrap()
            .unwrap();
        assert!(mark_not_fetched_if_pending(&db, id).await.unwrap());
        assert!(!mark_not_fetched_if_pending(&db, id).await.unwrap());
        refused.push(id);
    }
    let bad = record_grab(&db, "nzo-bad", bad_release, series_id, &[5], false)
        .await
        .unwrap()
        .unwrap();
    mark_failed_if_pending(&db, bad, "client_error")
        .await
        .unwrap();
    let blocked = async || {
        let snapshot = blocklist_snapshot(&db, 1).await;
        let mut titles: Vec<String> = snapshot.titles.into_keys().collect();
        titles.sort();
        titles
    };
    let only_bad = vec![bad_release.to_lowercase()];
    let both = vec![bad_release.to_lowercase(), release.to_lowercase()];

    // Searching for another grab's replacement: a fresh refusal is passed
    // over too.
    assert_eq!(blocked().await, only_bad);
    block_not_fetched(&db, series_id, bad, 24).await.unwrap();
    assert_eq!(blocked().await, both);
    assert!(!is_blocklisted_release(&db, other_series, "", release, None).await);
    unblock_not_fetched(&db, Some(series_id)).await.unwrap();
    assert_eq!(blocked().await, only_bad);

    block_not_fetched(&db, series_id, refused[0], 24)
        .await
        .unwrap();
    crate::models::migrate(&db).await.unwrap();
    assert_eq!(blocked().await, only_bad);

    // Refused yesterday: worth another try, but not in the search for its
    // own replacement. The client can wait a day before it gives up.
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-25 hours')")
        .execute(&db)
        .await
        .unwrap();
    block_not_fetched(&db, series_id, bad, 24).await.unwrap();
    assert_eq!(blocked().await, only_bad);
    block_not_fetched(&db, series_id, refused[0], 24)
        .await
        .unwrap();
    assert_eq!(blocked().await, both);
}

/// SABnzbd's job failed because the articles were taken down, or its
/// folder was never found. The torrent of the release is another download
/// in another client, whose hash was never tried.
#[tokio::test]
async fn a_failed_usenet_job_does_not_blocklist_the_torrent_of_its_title() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let title = "[SubsPlease] Sousou no Frieren S2 - 06 (1080p) [31F231BC].mkv";
    let job = "f3bbfe44-6204-43d5-a678-16d8dc5faa1b";
    let torrent = "9c55bde28d84cded9d46963efa9187b0331b5935";
    let id = record_grab(&db, job, title, sid, &[6], false)
        .await
        .unwrap()
        .unwrap();
    let blocked = async |usenet: Option<&UsenetPost>| {
        let hash = if usenet.is_some() { "" } else { torrent };
        let by_sweep = is_blocklisted_release(&db, sid, hash, title, usenet).await;
        let by_search = blocklist_snapshot(&db, 1)
            .await
            .rejects(hash, title, usenet);
        assert_eq!(by_sweep, by_search);
        by_sweep
    };
    for (reason, torrent_blocked) in [
        ("client_error", false),
        ("import_stalled", false),
        // Its files are another show's, or no upgrade, or a person refused
        // it: true of the release however it is downloaded.
        ("misgrab", true),
        ("not_an_upgrade", true),
        ("", true),
    ] {
        mark_failed_with_reason(&db, id, reason).await.unwrap();
        assert_eq!(blocked(None).await, torrent_blocked, "{reason}");
        // Nothing is known of either post: the failed one again.
        assert!(blocked(Some(&UsenetPost::default())).await, "{reason}");
    }
}

/// A torrent that errored in its client says nothing about the usenet post.
#[tokio::test]
async fn a_failed_torrent_does_not_blocklist_the_usenet_post_of_its_title() {
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let title = "[G] Show - 06 (1080p)";
    let id = record_grab(&db, &"a1".repeat(20), title, sid, &[6], false)
        .await
        .unwrap()
        .unwrap();
    mark_failed_with_reason(&db, id, "client_error")
        .await
        .unwrap();
    let post = UsenetPost::default();
    assert!(!is_blocklisted_release(&db, sid, "", title, Some(&post)).await);
    // The same release under another hash stays blocked, as it was.
    assert!(is_blocklisted_release(&db, sid, &"b2".repeat(20), title, None).await);
}

/// What the row of a failed usenet grab keeps out, by what is known of its
/// post and of the one on offer.
#[tokio::test]
async fn a_failed_usenet_grab_keeps_out_its_own_post() {
    const POSTED: i64 = 1_766_000_000;
    const SIZE: i64 = 1_468_006_400;
    let post = |indexer: i64, guid: &str, posted_at: i64, size_bytes: i64| UsenetPost {
        indexer_id: Some(indexer),
        guid: guid.to_string(),
        posted_at,
        size_bytes,
    };
    let failed = post(1, "p1", POSTED, SIZE);
    let day = 24 * 3600;
    // (what is offered, blocked after `client_error`, during the re-search
    // of a post whose NZB the indexer did not hand over)
    let cases = [
        (post(1, "p1", POSTED, SIZE), true, true),
        // An indexer whose dates move between two answers.
        (post(1, "p1", POSTED + 600, SIZE), true, true),
        // The repost, at the same indexer and at another.
        (post(1, "p2", POSTED + day, SIZE), false, true),
        (post(2, "x2", POSTED + day, SIZE), false, false),
        // The failed post as another indexer lists it.
        (post(2, "x1", POSTED + 60, SIZE + 1_000_000), true, false),
        // Posted along with it, but another size.
        (post(2, "x3", POSTED + 60, SIZE * 2), false, false),
        // No dates: one indexer's guids still tell two posts apart.
        (post(1, "p2", 0, 0), false, true),
        (post(2, "x2", 0, 0), true, false),
        (UsenetPost::default(), true, true),
    ];
    let db = misgrab_pool().await;
    let sid = misgrab_series(&db, 1, "Show").await;
    let title = "[G] Show - 03 (1080p)";
    let id = AheadGrab::write(
        &db,
        GrabAhead {
            hash: "",
            torrent_name: title,
            series_id: sid,
            is_batch: false,
            download_client_id: None,
            source_url: "http://indexer/nzb/p1",
            automatic: true,
            indexer_id: None,
            usenet_post: Some(&failed),
        },
    )
    .await
    .sent(
        "8961b021-0358-40cd-b4a7-3ba5fd41d23e",
        title,
        sid,
        &[3],
        false,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(usenet_post_of(&db, id).await.as_ref(), Some(&failed));

    for (offered, after_failure, after_no_nzb) in &cases {
        for (reason, expected) in [
            ("client_error", *after_failure),
            (NOT_FETCHED, *after_no_nzb),
            // Downloaded in full and never imported: a repost holds the
            // same files.
            ("import_stalled", true),
        ] {
            mark_failed_with_reason(&db, id, reason).await.unwrap();
            assert_eq!(
                is_blocklisted_release(&db, sid, "", title, Some(offered)).await,
                expected,
                "{reason}: {offered:?}"
            );
            assert_eq!(
                blocklist_snapshot(&db, 1)
                    .await
                    .rejects("", title, Some(offered)),
                expected,
                "{reason}: {offered:?}"
            );
        }
    }
}
