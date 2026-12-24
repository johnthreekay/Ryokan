use super::*;

/// The `torrent_name` to `file_name` rename keeps the data (an ADD in
/// place of the rename would leave `file_name` empty).
#[tokio::test]
async fn migrate_renames_legacy_torrent_name_to_file_name_preserving_data() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");

    // The legacy schema, so migrate's CREATE skips it and the rename runs.
    sqlx::query(
        r#"
        CREATE TABLE episode_grab_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            series_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            quality_tag TEXT NOT NULL DEFAULT '',
            release_title TEXT NOT NULL DEFAULT '',
            release_group TEXT NOT NULL DEFAULT '',
            torrent_name TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL DEFAULT 'grabbed',
            grabbed_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(&db)
    .await
    .expect("pre-create legacy table");

    sqlx::query(
        "INSERT INTO episode_grab_history
             (series_id, episode_number, quality_tag, release_title, release_group, torrent_name)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(1_i64)
    .bind(1_i32)
    .bind("WEBDL-1080p")
    .bind("[Group] Show - 01 [WEB-DL 1080p].mkv")
    .bind("Group")
    .bind("[Group] Show - 01 [WEB-DL 1080p].mkv")
    .execute(&db)
    .await
    .expect("insert legacy row");

    migrate(&db).await.expect("migrate must succeed");

    let file_name: String =
        sqlx::query_scalar("SELECT file_name FROM episode_grab_history WHERE id = 1")
            .fetch_one(&db)
            .await
            .expect("row 1 must still exist");
    assert_eq!(file_name, "[Group] Show - 01 [WEB-DL 1080p].mkv");

    assert!(!column_exists(&db, "episode_grab_history", "torrent_name").await);
}

/// Both columns present (an earlier ADD-then-RENAME): the value moves to
/// the new column and the legacy one is dropped.
#[tokio::test]
async fn reconcile_rename_recovers_half_migrated_restrict_to_group() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");

    sqlx::query(
        r#"CREATE TABLE config (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            default_restrict_to_group     TEXT NOT NULL DEFAULT '',
            default_restrict_to_uploader  TEXT NOT NULL DEFAULT ''
        )"#,
    )
    .execute(&db)
    .await
    .expect("create legacy config");
    sqlx::query(
        "INSERT INTO config (id, default_restrict_to_group, default_restrict_to_uploader)
         VALUES (1, 'SubsPlease', '')",
    )
    .execute(&db)
    .await
    .expect("seed legacy row");

    reconcile_column_rename(
        &db,
        "config",
        "default_restrict_to_group",
        "default_restrict_to_uploader",
    )
    .await;

    let uploader: String =
        sqlx::query_scalar("SELECT default_restrict_to_uploader FROM config WHERE id = 1")
            .fetch_one(&db)
            .await
            .expect("fetch uploader");
    assert_eq!(
        uploader, "SubsPlease",
        "user's uploader value must be copied forward into the new column"
    );

    assert!(
        !column_exists(&db, "config", "default_restrict_to_group").await,
        "orphan legacy column must be dropped once data has been copied"
    );
}

/// Legacy column only: renamed in place, data kept.
#[tokio::test]
async fn reconcile_rename_brings_legacy_column_forward() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");

    sqlx::query(
        r#"CREATE TABLE config (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            default_restrict_to_group TEXT NOT NULL DEFAULT ''
        )"#,
    )
    .execute(&db)
    .await
    .expect("create legacy config");
    sqlx::query("INSERT INTO config (id, default_restrict_to_group) VALUES (1, 'SubsPlease')")
        .execute(&db)
        .await
        .expect("seed legacy row");

    reconcile_column_rename(
        &db,
        "config",
        "default_restrict_to_group",
        "default_restrict_to_uploader",
    )
    .await;

    let uploader: String =
        sqlx::query_scalar("SELECT default_restrict_to_uploader FROM config WHERE id = 1")
            .fetch_one(&db)
            .await
            .expect("fetch uploader");
    assert_eq!(uploader, "SubsPlease");
    assert!(!column_exists(&db, "config", "default_restrict_to_group").await);
}

/// Both columns, new one already set: the live value wins over the stale
/// legacy one.
#[tokio::test]
async fn reconcile_rename_does_not_overwrite_populated_new_column() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");

    sqlx::query(
        r#"CREATE TABLE config (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            default_restrict_to_group     TEXT NOT NULL DEFAULT '',
            default_restrict_to_uploader  TEXT NOT NULL DEFAULT ''
        )"#,
    )
    .execute(&db)
    .await
    .expect("create legacy config");
    sqlx::query(
        "INSERT INTO config (id, default_restrict_to_group, default_restrict_to_uploader)
         VALUES (1, 'StaleLegacy', 'LiveNew')",
    )
    .execute(&db)
    .await
    .expect("seed row");

    reconcile_column_rename(
        &db,
        "config",
        "default_restrict_to_group",
        "default_restrict_to_uploader",
    )
    .await;

    let uploader: String =
        sqlx::query_scalar("SELECT default_restrict_to_uploader FROM config WHERE id = 1")
            .fetch_one(&db)
            .await
            .expect("fetch uploader");
    assert_eq!(
        uploader, "LiveNew",
        "non-empty new column must not be overwritten by stale legacy"
    );
}

/// Neither column: the new one is added with the empty default.
#[tokio::test]
async fn reconcile_rename_adds_new_column_on_fresh_install() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");

    sqlx::query(
        r#"CREATE TABLE config (
            id INTEGER PRIMARY KEY CHECK (id = 1)
        )"#,
    )
    .execute(&db)
    .await
    .expect("create bare config");
    sqlx::query("INSERT INTO config (id) VALUES (1)")
        .execute(&db)
        .await
        .expect("seed empty row");

    reconcile_column_rename(
        &db,
        "config",
        "default_restrict_to_group",
        "default_restrict_to_uploader",
    )
    .await;

    assert!(column_exists(&db, "config", "default_restrict_to_uploader").await);
    let uploader: String =
        sqlx::query_scalar("SELECT default_restrict_to_uploader FROM config WHERE id = 1")
            .fetch_one(&db)
            .await
            .expect("fetch uploader");
    assert_eq!(uploader, "", "fresh install starts with the default empty");
}

// Idempotency and schema shape.

async fn fresh_migrated_pool() -> SqlitePool {
    let pool = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    migrate(&pool).await.expect("migrate must succeed");
    pool
}

async fn table_exists(db: &SqlitePool, table: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
    )
    .bind(table)
    .fetch_one(db)
    .await
    .unwrap_or(0)
        > 0
}

#[tokio::test]
async fn migrate_on_empty_db_succeeds() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    migrate(&db).await.expect("first migrate should succeed");
}

#[tokio::test]
async fn migrate_is_idempotent_on_second_invocation() {
    // A new ALTER without `.ok()` would fail the second run.
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    migrate(&db).await.expect("first migrate");
    migrate(&db)
        .await
        .expect("second migrate must also succeed");
}

/// Stored summaries take today's wording: the RSS summary becomes the
/// pipe list from its dot and comma forms, another task's dot list a
/// comma list.
#[tokio::test]
async fn migrate_rewrites_old_separators_in_stored_task_summaries() {
    let db = fresh_migrated_pool().await;
    for (key, detail) in [
        (
            "rss_sync",
            "Processed 75 items • matched 0 • grabbed 0 • skipped 75",
        ),
        (
            "rss_sync_commas",
            "Processed 8 items, matched 3, grabbed 1, skipped 5",
        ),
        ("upgrade_search", "Checked 4 series · 12 episodes"),
        ("cleanup", "Cleanup completed"),
    ] {
        sqlx::query(
            "INSERT OR REPLACE INTO scheduled_task_runs (task_key, last_detail) VALUES (?, ?)",
        )
        .bind(key)
        .bind(detail)
        .execute(&db)
        .await
        .expect("seed task row");
    }

    // The RSS page reads the newest run's own copy of the summary.
    sqlx::query("INSERT INTO rss_runs (status, detail) VALUES ('ok', ?)")
        .bind("Processed 75 items • matched 0 • grabbed 0 • skipped 75")
        .execute(&db)
        .await
        .expect("seed rss run");

    // A later start finds nothing to rewrite and writes no row (a
    // case-blind LIKE would match the new wording and rewrite every row).
    // The trigger counts every row an UPDATE touches.
    migrate(&db).await.expect("second migrate");
    sqlx::query("CREATE TABLE rewrite_count (n INTEGER NOT NULL)")
        .execute(&db)
        .await
        .expect("counter table");
    for table in ["rss_runs", "scheduled_task_runs"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER count_{table}_rewrites AFTER UPDATE ON {table} \
             BEGIN INSERT INTO rewrite_count (n) VALUES (1); END"
        )))
        .execute(&db)
        .await
        .expect("counter trigger");
    }
    migrate(&db).await.expect("third migrate");
    let rewritten: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rewrite_count")
        .fetch_one(&db)
        .await
        .expect("rewrite count");
    assert_eq!(
        rewritten, 0,
        "a start with nothing to rewrite writes no row"
    );

    let run: String = sqlx::query_scalar("SELECT detail FROM rss_runs ORDER BY id DESC LIMIT 1")
        .fetch_one(&db)
        .await
        .expect("rss run");
    assert_eq!(
        run,
        "Processed 75 items | Matched 0 | Grabbed 0 | Skipped 75"
    );

    let detail = |key: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT last_detail FROM scheduled_task_runs WHERE task_key = ?",
            )
            .bind(key)
            .fetch_one(&db)
            .await
            .expect("task row")
        }
    };
    assert_eq!(
        detail("rss_sync").await,
        "Processed 75 items | Matched 0 | Grabbed 0 | Skipped 75"
    );
    assert_eq!(
        detail("rss_sync_commas").await,
        "Processed 8 items | Matched 3 | Grabbed 1 | Skipped 5"
    );
    assert_eq!(
        detail("upgrade_search").await,
        "Checked 4 series, 12 episodes"
    );
    assert_eq!(detail("cleanup").await, "Cleanup completed");
}

#[tokio::test]
async fn migrate_creates_core_tables() {
    // A spot check of foundational tables, not every table.
    let db = fresh_migrated_pool().await;
    for table in [
        "users",
        "sessions",
        "config",
        "series",
        "grabbed_torrents",
        "grabbed_torrent_series",
        "episode_quality_tags",
        "episode_grab_history",
        "rss_seen",
        "logs",
    ] {
        assert!(
            table_exists(&db, table).await,
            "core table `{table}` missing after migrate"
        );
    }
}

#[tokio::test]
async fn foreign_keys_pragma_is_enabled_after_migrate() {
    // sqlx's default, which the CASCADE and NO ACTION policies depend on.
    let db = fresh_migrated_pool().await;
    let pragma: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&db)
        .await
        .expect("PRAGMA foreign_keys should read");
    assert_eq!(pragma, 1, "foreign_keys pragma must be ON");
}

#[tokio::test]
async fn deleting_a_series_cascades_to_grabbed_torrents() {
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (1, 'Show', 'Show', 'show')",
    )
    .execute(&db)
    .await
    .unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = 1")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO grabbed_torrents (series_id, hash, torrent_name, episode_numbers, state) \
         VALUES (?, 'h1', 'name', '[1]', 'pending')",
    )
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .expect("series delete should succeed");
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents WHERE series_id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        remaining, 0,
        "grabbed_torrents row must CASCADE with series"
    );
}

#[tokio::test]
async fn deleting_a_series_cascades_to_episode_quality_tags() {
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (2, 'Show', 'Show', 'show')",
    )
    .execute(&db)
    .await
    .unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = 2")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag) \
         VALUES (?, 1, 'WEBDL-1080p')",
    )
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn rss_seen_is_no_action_not_cascade_on_series() {
    // `rss_seen.series_id` is NO ACTION so the audit trail survives a
    // series delete, once `series::remove` has NULLed the column.
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (3, 'Show', 'Show', 'show')",
    )
    .execute(&db)
    .await
    .unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = 3")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO rss_seen (item_key, series_id, series_title) VALUES (?, ?, ?)")
        .bind("guid-keep")
        .bind(series_id)
        .bind("Show")
        .execute(&db)
        .await
        .unwrap();

    sqlx::query("UPDATE rss_seen SET series_id = NULL WHERE series_id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .expect("delete after NULL-out should succeed");

    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rss_seen WHERE item_key = 'guid-keep'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        remaining, 1,
        "rss_seen audit row must survive series delete"
    );
}

#[tokio::test]
async fn direct_series_delete_without_null_out_fails_fk_constraint() {
    // Without the NULL first, the delete must fail on the FK.
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (4, 'Show', 'Show', 'show')",
    )
    .execute(&db)
    .await
    .unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = 4")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO rss_seen (item_key, series_id, series_title) VALUES (?, ?, ?)")
        .bind("guid-fail")
        .bind(series_id)
        .bind("Show")
        .execute(&db)
        .await
        .unwrap();

    let result = sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await;
    assert!(
        result.is_err(),
        "delete without NULL-out must fail FK constraint (got {result:?})"
    );
}

#[tokio::test]
async fn migrate_creates_schema_migrations_table() {
    let db = fresh_migrated_pool().await;
    // Created on first use by `ensure_schema_migrations_table`.
    group_source_map::seed_defaults(&db)
        .await
        .expect("seed_defaults should succeed");
    assert!(
        table_exists(&db, "schema_migrations").await,
        "schema_migrations table should exist after seed pass"
    );
}

/// A second run must not overwrite a value a backfill derived and the
/// user then changed: the `jellyfin_url = ''` gate on the Jellyfin URL
/// backfill.
#[tokio::test]
async fn migrate_does_not_overwrite_user_values_on_second_invocation() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    migrate(&db).await.expect("first migrate");

    // migrate() doesn't create the config row.
    sqlx::query(
        "INSERT INTO config (id, jellyfin_url, jellyfin_host, jellyfin_port, jellyfin_use_ssl) \
         VALUES (1, 'https://my.real.jellyfin.example/jf', 'derived.example', '8096', 0)",
    )
    .execute(&db)
    .await
    .expect("seed config row with user-customized jellyfin_url");

    migrate(&db).await.expect("second migrate must succeed");

    let url: String = sqlx::query_scalar("SELECT jellyfin_url FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .expect("read jellyfin_url back");
    assert_eq!(
        url, "https://my.real.jellyfin.example/jf",
        "second migrate must not overwrite the user's custom jellyfin_url"
    );
}

/// Both INTEGER columns present: the bit moves to the new column and the
/// legacy one is dropped.
#[tokio::test]
async fn reconcile_typed_rename_recovers_half_migrated_integer_column() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");

    sqlx::query(
        r#"CREATE TABLE config (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            force_tmdb_fallback   INTEGER NOT NULL DEFAULT 0,
            force_kitsu_fallback  INTEGER NOT NULL DEFAULT 0
        )"#,
    )
    .execute(&db)
    .await
    .expect("create legacy config");
    sqlx::query(
        "INSERT INTO config (id, force_tmdb_fallback, force_kitsu_fallback) VALUES (1, 1, 0)",
    )
    .execute(&db)
    .await
    .expect("seed legacy bit");

    reconcile_column_rename_typed(
        &db,
        "config",
        "force_tmdb_fallback",
        "force_kitsu_fallback",
        "INTEGER NOT NULL DEFAULT 0",
        "= 0",
    )
    .await;

    let kitsu: i64 = sqlx::query_scalar("SELECT force_kitsu_fallback FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .expect("read new column");
    assert_eq!(
        kitsu, 1,
        "user's enable bit must move from legacy → new column"
    );
    assert!(
        !column_exists(&db, "config", "force_tmdb_fallback").await,
        "legacy column must be dropped, not duplicated"
    );
}

/// Neither column: the new one is added with the caller's INTEGER
/// declaration.
#[tokio::test]
async fn reconcile_typed_rename_adds_integer_column_on_fresh_install() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    sqlx::query("CREATE TABLE config (id INTEGER PRIMARY KEY CHECK (id = 1))")
        .execute(&db)
        .await
        .expect("create empty config");
    sqlx::query("INSERT INTO config (id) VALUES (1)")
        .execute(&db)
        .await
        .expect("seed config row");

    reconcile_column_rename_typed(
        &db,
        "config",
        "force_tmdb_fallback",
        "force_kitsu_fallback",
        "INTEGER NOT NULL DEFAULT 0",
        "= 0",
    )
    .await;

    assert!(column_exists(&db, "config", "force_kitsu_fallback").await);
    let kitsu: i64 = sqlx::query_scalar("SELECT force_kitsu_fallback FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .expect("read new column");
    assert_eq!(kitsu, 0, "fresh-install default must be the integer 0");
    assert!(
        !column_exists(&db, "config", "force_tmdb_fallback").await,
        "fresh-install path must not create the legacy column",
    );
}

#[tokio::test]
async fn migrate_creates_metadata_cache_tables() {
    let db = fresh_migrated_pool().await;
    for table in [
        "episode_cache",
        "kitsu_episode_cache",
        "provider_metadata_cache",
        "provider_relations_cache",
        "provider_episode_metadata",
        "series_relations_cache",
        "series_episode_metadata",
        "media_probe_cache",
        "nyaa_description_cache",
    ] {
        assert!(
            table_exists(&db, table).await,
            "metadata cache table `{table}` missing after migrate"
        );
    }
}

#[tokio::test]
async fn migrate_creates_seed_and_settings_tables() {
    let db = fresh_migrated_pool().await;
    for table in [
        "custom_formats",
        "custom_format_scores",
        "group_source_map",
        "schema_migrations",
        "indexers",
        "download_clients",
        "scheduled_task_runs",
        "seadex_lookup_cache",
        "episode_monitor_state",
    ] {
        assert!(
            table_exists(&db, table).await,
            "seed/settings table `{table}` missing after migrate"
        );
    }
}

#[tokio::test]
async fn migrate_creates_external_account_tables() {
    let db = fresh_migrated_pool().await;
    for table in ["external_accounts", "series_custom_lists", "series_genres"] {
        assert!(
            table_exists(&db, table).await,
            "external-account table `{table}` missing after migrate"
        );
    }
}

#[tokio::test]
async fn migrate_creates_artwork_cache_tables() {
    let db = fresh_migrated_pool().await;
    for table in [
        "artwork_cache",
        "image_blobs",
        "image_refs",
        "library_artwork",
    ] {
        assert!(
            table_exists(&db, table).await,
            "artwork table `{table}` missing after migrate"
        );
    }
}

// Fresh-install defaults: each test reads one column of a bare
// `INSERT INTO config (id) VALUES (1)`.

async fn insert_default_config_row(db: &SqlitePool) {
    sqlx::query("INSERT OR IGNORE INTO config (id) VALUES (1)")
        .execute(db)
        .await
        .expect("seed default config row");
}

#[tokio::test]
async fn migrate_default_title_language_is_english() {
    let db = fresh_migrated_pool().await;
    insert_default_config_row(&db).await;
    let v: String = sqlx::query_scalar("SELECT title_language FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(v, "english", "title_language default must be `english`");
}

#[tokio::test]
async fn migrate_default_finished_series_quality_is_prefer_bd() {
    let db = fresh_migrated_pool().await;
    insert_default_config_row(&db).await;
    let v: String = sqlx::query_scalar("SELECT finished_series_quality FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(v, "prefer_bd");
}

#[tokio::test]
async fn migrate_default_jellyfin_use_ssl_is_zero() {
    let db = fresh_migrated_pool().await;
    insert_default_config_row(&db).await;
    let v: i64 = sqlx::query_scalar("SELECT jellyfin_use_ssl FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(v, 0);
}

#[tokio::test]
async fn migrate_default_rss_interval_minutes_is_fifteen() {
    // Not 5: direct feeds rate-limit at that cadence.
    let db = fresh_migrated_pool().await;
    insert_default_config_row(&db).await;
    let v: i64 = sqlx::query_scalar("SELECT rss_interval_minutes FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(v, 15);
}

#[tokio::test]
async fn migrate_default_quality_profile_is_web_1080() {
    let db = fresh_migrated_pool().await;
    insert_default_config_row(&db).await;
    let v: String = sqlx::query_scalar("SELECT quality_profile FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(v, "web_1080");
}

#[tokio::test]
async fn migrate_default_series_monitor_mode_is_future() {
    // "all" would grab the whole back catalogue on every add.
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (777, 'Default Show', 'Default Show', 'default')",
    )
    .execute(&db)
    .await
    .unwrap();
    let v: String = sqlx::query_scalar("SELECT monitor_mode FROM series WHERE anilist_id = 777")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(v, "future");
}

// FK cascades.

#[tokio::test]
async fn deleting_a_series_cascades_to_episode_grab_history() {
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (10, 'S', 'S', 's')",
    )
    .execute(&db)
    .await
    .unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = 10")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO episode_grab_history (series_id, episode_number, release_title) \
         VALUES (?, 1, 'fixture release')",
    )
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .expect("series delete should succeed");

    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM episode_grab_history WHERE series_id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn deleting_a_series_cascades_to_episode_monitor_state() {
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (11, 'S', 'S', 's')",
    )
    .execute(&db)
    .await
    .unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = 11")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) \
         VALUES (?, 1, 1)",
    )
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM series WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();

    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM episode_monitor_state WHERE series_id = ?")
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn deleting_a_grabbed_torrent_cascades_to_grabbed_torrent_series() {
    // Route rows left behind would be acted on by post-processing.
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (12, 'S', 'S', 's')",
    )
    .execute(&db)
    .await
    .unwrap();
    let series_id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = 12")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO grabbed_torrents (series_id, hash, torrent_name, episode_numbers, state) \
         VALUES (?, 'h3', 'name', '[1]', 'pending')",
    )
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();
    let grab_id: i64 = sqlx::query_scalar("SELECT id FROM grabbed_torrents WHERE hash = 'h3'")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO grabbed_torrent_series (grab_id, series_id, file_indices, episode_numbers) \
         VALUES (?, ?, '[0]', '[1]')",
    )
    .bind(grab_id)
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM grabbed_torrents WHERE id = ?")
        .bind(grab_id)
        .execute(&db)
        .await
        .unwrap();

    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrent_series WHERE grab_id = ?")
            .bind(grab_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn deleting_an_external_account_sets_synced_series_pointer_to_null() {
    // Unlinking an account keeps the imported series.
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO external_accounts (provider, provider_user_id, username, \
         access_token_encrypted, linked_at) \
         VALUES ('anilist', '1001', 'tester', X'00', 0)",
    )
    .execute(&db)
    .await
    .unwrap();
    let acct_id: i64 =
        sqlx::query_scalar("SELECT id FROM external_accounts WHERE provider_user_id = '1001'")
            .fetch_one(&db)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name, \
         synced_from_external_account_id) VALUES (20, 'S', 'S', 's', ?)",
    )
    .bind(acct_id)
    .execute(&db)
    .await
    .unwrap();

    sqlx::query("DELETE FROM external_accounts WHERE id = ?")
        .bind(acct_id)
        .execute(&db)
        .await
        .expect("delete external account");

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE anilist_id = 20")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 1, "series row must survive external_account delete");
    let pointer: Option<i64> = sqlx::query_scalar(
        "SELECT synced_from_external_account_id FROM series WHERE anilist_id = 20",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(
        pointer.is_none(),
        "synced_from_external_account_id must be NULL after account delete; got {pointer:?}"
    );
}

// UNIQUE and CHECK constraints.

#[tokio::test]
async fn config_id_check_constraint_enforces_singleton() {
    let db = fresh_migrated_pool().await;
    insert_default_config_row(&db).await;
    let res = sqlx::query("INSERT INTO config (id) VALUES (2)")
        .execute(&db)
        .await;
    assert!(
        res.is_err(),
        "config id=2 must be rejected by CHECK constraint"
    );
}

#[tokio::test]
async fn users_username_unique_constraint_rejects_duplicate() {
    let db = fresh_migrated_pool().await;
    sqlx::query("INSERT INTO users (username, password_hash) VALUES ('admin', 'h')")
        .execute(&db)
        .await
        .expect("first user inserts");
    let res = sqlx::query("INSERT INTO users (username, password_hash) VALUES ('admin', 'h2')")
        .execute(&db)
        .await;
    assert!(res.is_err(), "duplicate username must be rejected");
}

#[tokio::test]
async fn series_anilist_id_unique_rejects_duplicate() {
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (50, 'A', 'A', 'a')",
    )
    .execute(&db)
    .await
    .unwrap();
    let res = sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (50, 'B', 'B', 'b')",
    )
    .execute(&db)
    .await;
    assert!(
        res.is_err(),
        "duplicate anilist_id must be rejected by UNIQUE"
    );
}

#[tokio::test]
async fn series_rows_may_share_a_mal_id() {
    // AniList splits some MAL entries in two (Steel Ball Run's 1st STAGE
    // and 2nd - 3rd STAGE are both MAL 61469).
    let db = fresh_migrated_pool().await;
    for (anilist, title) in [(190327, "1st"), (210482, "2nd")] {
        sqlx::query(
            "INSERT INTO series (anilist_id, mal_id, title, title_romaji, folder_name) \
             VALUES (?, 61469, ?, ?, ?)",
        )
        .bind(anilist)
        .bind(title)
        .bind(title)
        .bind(title)
        .execute(&db)
        .await
        .expect("a shared MAL id must be accepted");
    }
}

/// The older `series` definition, with the column-level UNIQUE on
/// `mal_id` and the old unique index.
async fn pool_with_pre_292_series(db: &SqlitePool) {
    sqlx::query(
        r#"
        CREATE TABLE series (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            anilist_id INTEGER NOT NULL UNIQUE,
            mal_id INTEGER UNIQUE,
            title TEXT NOT NULL,
            title_romaji TEXT NOT NULL DEFAULT '',
            title_english TEXT NOT NULL DEFAULT '',
            title_native TEXT NOT NULL DEFAULT '',
            cover_url TEXT NOT NULL DEFAULT '',
            format TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT '',
            episodes INTEGER,
            folder_name TEXT NOT NULL DEFAULT '',
            added_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "CREATE UNIQUE INDEX idx_series_mal_id ON series (mal_id) WHERE mal_id IS NOT NULL",
    )
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn pre_292_series_table_is_rebuilt_without_the_mal_id_unique() {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    pool_with_pre_292_series(&db).await;
    for (id, anilist) in [(3, 190327), (9, 999)] {
        sqlx::query(
            "INSERT INTO series (id, anilist_id, mal_id, title, folder_name) \
             VALUES (?, ?, 61469 + ?, 'Kept', 'Kept')",
        )
        .bind(id)
        .bind(anilist)
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    }
    // The newest series was removed: its id must not come back.
    sqlx::query("DELETE FROM series WHERE id = 9")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE series SET mal_id = 61469 WHERE id = 3")
        .execute(&db)
        .await
        .unwrap();

    migrate(&db).await.expect("migrate must succeed");
    // A second boot finds nothing to rebuild.
    migrate(&db).await.expect("re-migrate must succeed");

    let create: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'series'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!SERIES_MAL_UNIQUE.is_match(&create), "{create}");
    assert!(
        create.contains("anilist_id INTEGER NOT NULL UNIQUE"),
        "{create}"
    );
    assert!(!index_exists(&db, "idx_series_mal_id").await);
    assert!(index_exists(&db, "idx_series_mal_id_lookup").await);
    // Columns added by later migrations survived the rebuild.
    assert!(column_exists(&db, "series", "cumulative_prior_episodes").await);

    let kept: (String, i64) = sqlx::query_as("SELECT title, mal_id FROM series WHERE id = 3")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, ("Kept".to_string(), 61469));

    let new_id: i64 = sqlx::query_scalar(
        "INSERT INTO series (anilist_id, mal_id, title, folder_name) \
         VALUES (210482, 61469, 'Second', 'Second') RETURNING id",
    )
    .fetch_one(&db)
    .await
    .expect("a shared MAL id must be accepted after the rebuild");
    assert!(new_id > 9, "AUTOINCREMENT high-water mark lost: {new_id}");

    // Foreign keys are back on, and children cascade off the new table.
    let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(fk, 1);
    sqlx::query("INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (3, 1, 0)")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM series WHERE id = 3")
        .execute(&db)
        .await
        .unwrap();
    let orphans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_airings")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(orphans, 0);
}

#[tokio::test]
async fn external_accounts_provider_check_rejects_unknown_provider() {
    let db = fresh_migrated_pool().await;
    let res = sqlx::query(
        "INSERT INTO external_accounts (provider, provider_user_id, username, \
         access_token_encrypted, linked_at) \
         VALUES ('not-a-real-provider', '1', 'x', X'00', 0)",
    )
    .execute(&db)
    .await;
    assert!(
        res.is_err(),
        "unknown provider must be rejected by CHECK constraint"
    );
}

#[tokio::test]
async fn external_accounts_provider_unique_rejects_two_same_provider_rows() {
    // `UNIQUE (provider)` backs up `link()`'s own check.
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO external_accounts (provider, provider_user_id, username, \
         access_token_encrypted, linked_at) \
         VALUES ('anilist', '1', 'a', X'00', 0)",
    )
    .execute(&db)
    .await
    .unwrap();
    let res = sqlx::query(
        "INSERT INTO external_accounts (provider, provider_user_id, username, \
         access_token_encrypted, linked_at) \
         VALUES ('anilist', '2', 'b', X'00', 0)",
    )
    .execute(&db)
    .await;
    assert!(
        res.is_err(),
        "second `anilist` row must be rejected by UNIQUE (provider)"
    );
}

// Indexes.

async fn index_exists(db: &SqlitePool, name: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
    )
    .bind(name)
    .fetch_one(db)
    .await
    .unwrap_or(0)
        > 0
}

#[tokio::test]
async fn migrate_creates_partial_unique_index_for_active_grab_dedup() {
    // Without it, two concurrent grabs of one hash both get a row.
    let db = fresh_migrated_pool().await;
    assert!(
        index_exists(&db, "idx_grabbed_torrents_hash_active").await,
        "active-grab dedup index missing"
    );
}

#[tokio::test]
async fn migrate_indexes_series_mal_id_without_uniqueness() {
    let db = fresh_migrated_pool().await;
    assert!(index_exists(&db, "idx_series_mal_id_lookup").await);
    assert!(!index_exists(&db, "idx_series_mal_id").await);
}

/// The franchise loader's two queries (copied from `identify::load`) run
/// per search target, RSS sync and misgrab verdict, so every step on a
/// provider cache must use an index: a scan of `provider_metadata_cache`
/// reads every multi-KB `detail_json` overflow chain.
#[tokio::test]
async fn identify_franchise_queries_do_not_scan_provider_caches() {
    let db = fresh_migrated_pool().await;
    let fingerprint = "SELECT \
           (SELECT COUNT(*) FROM provider_relations_cache) AS rel_count, \
           (SELECT COALESCE(MAX(cached_at), '') FROM provider_relations_cache) AS rel_at, \
           (SELECT COUNT(*) FROM provider_metadata_cache) AS meta_count, \
           (SELECT COALESCE(MAX(cached_at), '') FROM provider_metadata_cache) AS meta_at, \
           (SELECT COUNT(*) FROM series) AS series_count, \
           (SELECT COALESCE(MAX(id), 0) FROM series) AS series_newest";
    let relation_rows = "SELECT provider_id, related_provider_id, related_mal_id, relation_type, \
             title_romaji, title_english, title_native, format, episodes, season_year \
             FROM provider_relations_cache \
             WHERE media_type IN ('ANIME', '') \
               AND (provider_id IN (?,?) OR related_provider_id IN (?,?))";
    for (name, sql) in [
        ("fingerprint", fingerprint),
        ("relation_rows", relation_rows),
    ] {
        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(explain));
        if name == "relation_rows" {
            for id in [1_i64, 2, 1, 2] {
                query = query.bind(id);
            }
        }
        let plan: Vec<String> = query
            .fetch_all(&db)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        for step in &plan {
            if step.contains("provider_metadata_cache") || step.contains("provider_relations_cache")
            {
                assert!(
                    step.contains(" USING "),
                    "{name} reads a provider cache without an index: {step:?} in {plan:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn episode_grab_history_gains_match_provenance_columns() {
    let db = fresh_migrated_pool().await;
    for col in [
        "match_kind",
        "match_phase",
        "matched_alias",
        "match_ratio",
        "picked_by_hand",
    ] {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('episode_grab_history') WHERE name = ?",
        )
        .bind(col)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(n, 1, "column {col} missing");
    }
    crate::models::migrations::migrate(&db)
        .await
        .expect("second migrate is idempotent");
}

/// An indexer marked as a private tracker goes on getting whole torrents
/// after an update, and a second run keeps the user's choice.
#[tokio::test]
async fn whole_torrents_is_on_for_the_private_trackers_of_an_existing_install() {
    let db = fresh_migrated_pool().await;
    let private = crate::test_support::seed_indexer(&db, false).await;
    let public = crate::test_support::seed_indexer(&db, false).await;
    sqlx::query("UPDATE indexers SET is_private_tracker = 1 WHERE id = ?")
        .bind(private)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE indexers DROP COLUMN whole_torrents")
        .execute(&db)
        .await
        .expect("back to the table of an older version");

    crate::models::migrations::migrate(&db).await.unwrap();
    let whole = |id| crate::models::indexers::sends_whole_torrents(&db, Some(id));
    assert_eq!((whole(private).await, whole(public).await), (true, false));

    sqlx::query("UPDATE indexers SET whole_torrents = 1 - whole_torrents")
        .execute(&db)
        .await
        .unwrap();
    crate::models::migrations::migrate(&db).await.unwrap();
    assert_eq!((whole(private).await, whole(public).await), (false, true));
}

/// `write_nfo_files` is on for an existing settings row, and a second run
/// keeps the user's choice.
#[tokio::test]
async fn the_media_server_files_switch_is_on_for_an_existing_install() {
    let db = fresh_migrated_pool().await;
    crate::models::config::save_config(&db, &crate::models::config::Config::default())
        .await
        .unwrap();
    sqlx::query("ALTER TABLE config DROP COLUMN write_nfo_files")
        .execute(&db)
        .await
        .expect("back to the table of an older version");
    let stored = || async {
        sqlx::query_scalar::<_, i64>("SELECT write_nfo_files FROM config WHERE id = 1")
            .fetch_one(&db)
            .await
    };
    assert!(stored().await.is_err(), "the column is gone");

    crate::models::migrations::migrate(&db).await.unwrap();
    assert_eq!(stored().await.unwrap(), 1);
    let cfg = crate::models::config::get_config(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(cfg.write_nfo_files);

    sqlx::query("UPDATE config SET write_nfo_files = 0 WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();
    crate::models::migrations::migrate(&db).await.unwrap();
    assert_eq!(
        stored().await.unwrap(),
        0,
        "a second run keeps what was chosen"
    );
}

#[tokio::test]
async fn import_robustness_columns_exist_with_defaults() {
    // The stall timer's stamp on grabs and its limit on config.
    let db = fresh_migrated_pool().await;
    for (table, col) in [
        ("grabbed_torrents", "completed_seen_at"),
        ("config", "import_stall_hours"),
    ] {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
            .bind(table)
            .bind(col)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(n, 1, "{table}.{col} missing");
    }
    let cfg = crate::models::config::get_config(&db)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(cfg.import_stall_hours, 24, "default window is a day");
    crate::models::migrations::migrate(&db)
        .await
        .expect("second migrate is idempotent");
}

#[tokio::test]
async fn client_removal_columns_exist_with_defaults() {
    let db = fresh_migrated_pool().await;
    for (table, col) in [
        ("download_clients", "remove_completed"),
        ("download_clients", "remove_failed"),
        ("download_clients", "remove_misgrabs"),
        ("download_clients", "deluge_daemon"),
        ("grabbed_torrents", "client_removed_at"),
        ("grabbed_torrents", "import_mode"),
    ] {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
            .bind(table)
            .bind(col)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(n, 1, "{table}.{col} missing");
    }
    let default_on: String = sqlx::query_scalar(
        "SELECT dflt_value FROM pragma_table_info('download_clients') WHERE name = 'remove_completed'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(default_on, "1", "removal is on by default for a new client");
    for switch in ["remove_failed", "remove_misgrabs"] {
        let default_on: String = sqlx::query_scalar(
            "SELECT dflt_value FROM pragma_table_info('download_clients') WHERE name = ?",
        )
        .bind(switch)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(default_on, "1", "{switch} is on by default");
    }
    crate::models::migrations::migrate(&db)
        .await
        .expect("second migrate is idempotent");
}

/// The one-shot turns the strict switch on where a Preferred Group list
/// exists, once: turned off again, it stays off.
#[tokio::test]
async fn strict_preferred_groups_turns_on_once_for_an_existing_list() {
    let db = fresh_migrated_pool().await;
    insert_default_config_row(&db).await;
    let strict = || async {
        sqlx::query_scalar::<_, i64>("SELECT strict_preferred_groups FROM config WHERE id = 1")
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(
        strict().await,
        0,
        "a fresh install starts with the switch off"
    );

    // An older install: a list, and the one-shot not yet run.
    sqlx::query("UPDATE config SET preferred_groups = 'SubsPlease, Erai-raws' WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE id = 'strict_preferred_groups_v1'")
        .execute(&db)
        .await
        .unwrap();
    migrate(&db).await.expect("migrate");
    assert_eq!(strict().await, 1, "an existing list keeps RSS filtering");

    // Turned off by the user: the next boot leaves it off.
    sqlx::query("UPDATE config SET strict_preferred_groups = 0 WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();
    migrate(&db).await.expect("migrate");
    assert_eq!(strict().await, 0, "the one-shot runs once");
}

#[tokio::test]
async fn strict_preferred_groups_stays_off_without_a_list() {
    let db = fresh_migrated_pool().await;
    insert_default_config_row(&db).await;
    sqlx::query("UPDATE config SET preferred_groups = '   ' WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE id = 'strict_preferred_groups_v1'")
        .execute(&db)
        .await
        .unwrap();
    migrate(&db).await.expect("migrate");
    let strict: i64 = sqlx::query_scalar("SELECT strict_preferred_groups FROM config WHERE id = 1")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(strict, 0);
    let only_groups_default: String = sqlx::query_scalar(
        "SELECT dflt_value FROM pragma_table_info('series') WHERE name = 'only_groups'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(only_groups_default, "''");
}

// The single-client download path.

async fn client_download_path(db: &SqlitePool, name: &str) -> String {
    sqlx::query_scalar("SELECT download_path FROM download_clients WHERE name = ?")
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap()
}

/// The single-client download path goes once onto every blank torrent
/// client row, of any kind, and never onto a usenet row.
#[tokio::test]
async fn migrate_moves_the_legacy_download_path_onto_the_rows_that_used_it() {
    let db = fresh_migrated_pool().await;
    sqlx::query(
        "INSERT INTO config (id, active_client, qbit_download_path) \
         VALUES (1, 'qbittorrent', '/mnt/seedbox') \
         ON CONFLICT(id) DO UPDATE SET active_client = excluded.active_client, \
             qbit_download_path = excluded.qbit_download_path",
    )
    .execute(&db)
    .await
    .unwrap();
    for (name, kind, path) in [
        ("first", "qbittorrent", ""),
        ("another kind", "transmission", ""),
        ("own path", "qbittorrent", "/its/own"),
        ("usenet", "sabnzbd", ""),
    ] {
        sqlx::query(
            "INSERT INTO download_clients (name, kind, url, download_path) VALUES (?, ?, 'http://c', ?)",
        )
        .bind(name)
        .bind(kind)
        .bind(path)
        .execute(&db)
        .await
        .unwrap();
    }
    // As if the one-shot hadn't run.
    sqlx::query("DELETE FROM schema_migrations WHERE id = 'legacy_download_path_on_rows_v1'")
        .execute(&db)
        .await
        .unwrap();

    migrate(&db).await.unwrap();

    assert_eq!(client_download_path(&db, "first").await, "/mnt/seedbox");
    assert_eq!(
        client_download_path(&db, "another kind").await,
        "/mnt/seedbox",
        "a torrent client of another kind imported through this path before the upgrade"
    );
    assert_eq!(client_download_path(&db, "own path").await, "/its/own");
    assert_eq!(
        client_download_path(&db, "usenet").await,
        "",
        "a usenet job's folder was never mapped rightly through that path"
    );

    // Cleared on the form afterwards, it stays cleared.
    sqlx::query("UPDATE download_clients SET download_path = '' WHERE name = 'first'")
        .execute(&db)
        .await
        .unwrap();
    migrate(&db).await.unwrap();
    assert_eq!(client_download_path(&db, "first").await, "");
}

// ─── schema.sql ──────────────────────────────────────────────────────

const SCHEMA_HEAD: &str = "\
-- The database a new install has, as `migrate` makes it from nothing.
-- Written by a test, for the other tests to load (`test_support::load_schema`)
-- and for reading: the tables in one place, where `mod.rs` has the steps.
-- After a change to the migrations:
--   RYOKAN_WRITE_SCHEMA=1 cargo t schema_file
";

/// A database as the statements that make it: every table and index, and the
/// rows, without the columns that hold the time of the insert.
async fn dump(db: &SqlitePool) -> String {
    let mut out = String::from(SCHEMA_HEAD);
    let objects: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT type, name, sql FROM sqlite_master \
         WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' ORDER BY rowid",
    )
    .fetch_all(db)
    .await
    .unwrap();
    for (_, _, sql) in &objects {
        out.push_str(&format!("\n{sql};\n"));
    }
    for (_, table, _) in objects.iter().filter(|(kind, ..)| kind == "table") {
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info(?) \
             WHERE COALESCE(dflt_value, '') NOT LIKE '%CURRENT_TIMESTAMP%' \
               AND COALESCE(dflt_value, '') NOT LIKE '%now%'",
        )
        .bind(table)
        .fetch_all(db)
        .await
        .unwrap();
        let quoted: Vec<String> = columns.iter().map(|c| format!("quote({c})")).collect();
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM {table} ORDER BY rowid",
            quoted.join(" || ', ' || ")
        )))
        .fetch_all(db)
        .await
        .unwrap();
        if !rows.is_empty() {
            out.push_str(&format!(
                "\nINSERT INTO {table} ({}) VALUES\n({});\n",
                columns.join(", "),
                rows.join("),\n(")
            ));
        }
    }
    let ids: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, seq FROM sqlite_sequence ORDER BY name")
            .fetch_all(db)
            .await
            .unwrap();
    out.push_str("\nDELETE FROM sqlite_sequence;\n");
    for (table, last) in ids {
        out.push_str(&format!(
            "INSERT INTO sqlite_sequence (name, seq) VALUES ('{table}', {last});\n"
        ));
    }
    out
}

/// The tests' databases come from `schema.sql`, so it has to be what the
/// migrations make, and to load as that.
#[tokio::test]
async fn schema_file_is_what_the_migrations_make() {
    let migrated = SqlitePool::connect(":memory:").await.unwrap();
    migrate(&migrated).await.unwrap();
    let made = dump(&migrated).await;
    if std::env::var_os("RYOKAN_WRITE_SCHEMA").is_some() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/models/migrations/schema.sql"
        );
        std::fs::write(path, &made).unwrap();
        return;
    }
    assert!(
        made == include_str!("schema.sql"),
        "the migrations changed: RYOKAN_WRITE_SCHEMA=1 cargo t schema_file"
    );
    let loaded = crate::test_support::in_memory_pool().await;
    assert!(
        dump(&loaded).await == made,
        "schema.sql does not load as it reads"
    );
}
