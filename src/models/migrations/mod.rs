//! Database schema migrations: idempotent SQL in code (`CREATE TABLE IF NOT
//! EXISTS`, `ALTER TABLE ... ADD COLUMN` with `.ok()` absorbing a column
//! that is already there). No migration files on disk, by design. One-shot
//! data rewrites that can't guard themselves record an id in
//! `schema_migrations`.

use std::sync::LazyLock;

use sqlx::{Row, SqlitePool};

use super::{custom_formats, group_source_map, media_probe_cache, nyaa_description_cache};

/// Whether `column` exists on `table`, for steps that must not blindly
/// ADD (an ADD-then-RENAME chain would leave a stray column).
async fn column_exists(db: &SqlitePool, table: &str, column: &str) -> bool {
    // PRAGMA takes no bound parameters; `table` is always a literal here.
    let sql = format!("PRAGMA table_info({})", table);
    let Ok(rows) = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(db).await else {
        return false;
    };
    rows.iter()
        .any(|r| r.try_get::<String, _>("name").ok().as_deref() == Some(column))
}

/// Bring a renamed column to its new name from any state a database can be
/// in:
///
/// | legacy | new | action                                                          |
/// |--------|-----|-----------------------------------------------------------------|
/// |   ✓    | ✓   | copy legacy to new where new is still the default, drop legacy  |
/// |   ✓    | ✗   | rename legacy to new                                            |
/// |   ✗    | ✓   | nothing                                                         |
/// |   ✗    | ✗   | add new with `add_decl`                                         |
///
/// Both columns exist when an earlier ADD-then-RENAME attempt added the new
/// column and the RENAME then failed, stranding the data in the legacy one.
/// `default_predicate` (`"= ''"`, `"= 0"`) keeps the copy off a value that
/// was written since. Every argument is a literal from `migrate`, so
/// interpolating them is safe.
async fn reconcile_column_rename_typed(
    db: &SqlitePool,
    table: &str,
    legacy: &str,
    new: &str,
    add_decl: &str,
    default_predicate: &str,
) {
    let legacy_exists = column_exists(db, table, legacy).await;
    let new_exists = column_exists(db, table, new).await;

    match (legacy_exists, new_exists) {
        (true, true) => {
            let copy = format!(
                "UPDATE {table} SET {new} = {legacy} WHERE {new} {default_predicate} AND {legacy} IS NOT NULL"
            );
            let _ = sqlx::query(sqlx::AssertSqlSafe(copy)).execute(db).await;

            // DROP COLUMN needs SQLite 3.35+. If it fails the legacy column
            // stays, harmless: the app reads the new one.
            let drop = format!("ALTER TABLE {table} DROP COLUMN {legacy}");
            let _ = sqlx::query(sqlx::AssertSqlSafe(drop)).execute(db).await;
        }
        (true, false) => {
            let rename = format!("ALTER TABLE {table} RENAME COLUMN {legacy} TO {new}");
            let _ = sqlx::query(sqlx::AssertSqlSafe(rename)).execute(db).await;
        }
        (false, true) => {}
        (false, false) => {
            let add = format!("ALTER TABLE {table} ADD COLUMN {new} {add_decl}");
            let _ = sqlx::query(sqlx::AssertSqlSafe(add)).execute(db).await;
        }
    }
}

/// [`reconcile_column_rename_typed`] for a `TEXT NOT NULL DEFAULT ''` column.
async fn reconcile_column_rename(db: &SqlitePool, table: &str, legacy: &str, new: &str) {
    reconcile_column_rename_typed(db, table, legacy, new, "TEXT NOT NULL DEFAULT ''", "= ''").await
}

/// Run all database migrations.
pub async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            username TEXT NOT NULL UNIQUE,
            password_hash TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS sessions (
            token TEXT PRIMARY KEY,
            user_id INTEGER NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (user_id) REFERENCES users(id)
        )
        "#,
    )
    .execute(db)
    .await?;

    // Browsers that have logged in before (`models::login_device`). Only
    // the SHA-256 of the cookie's token is stored.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS login_devices (
            token_hash TEXT PRIMARY KEY,
            user_id INTEGER NOT NULL,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            last_used_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS config (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            qbit_url TEXT NOT NULL DEFAULT '',
            qbit_user TEXT NOT NULL DEFAULT '',
            qbit_pass TEXT NOT NULL DEFAULT '',
            qbit_category TEXT NOT NULL DEFAULT '',
            jellyfin_host TEXT NOT NULL DEFAULT '',
            jellyfin_port TEXT NOT NULL DEFAULT '',
            jellyfin_api_key TEXT NOT NULL DEFAULT '',
            jellyfin_use_ssl INTEGER NOT NULL DEFAULT 0,
            jellyfin_url TEXT NOT NULL DEFAULT '',
            preferred_groups TEXT NOT NULL DEFAULT '',
            blocked_groups TEXT NOT NULL DEFAULT '',
            preferred_resolution TEXT NOT NULL DEFAULT '1080',
            quality_profile TEXT NOT NULL DEFAULT 'web_1080',
            quality_cutoff TEXT NOT NULL DEFAULT 'bd_1080',
            finished_series_quality TEXT NOT NULL DEFAULT 'prefer_bd',
            media_root TEXT NOT NULL DEFAULT '',
            title_language TEXT NOT NULL DEFAULT 'english',
            force_mal_fallback INTEGER NOT NULL DEFAULT 0,
            rss_enabled INTEGER NOT NULL DEFAULT 1,
            rss_interval_minutes INTEGER NOT NULL DEFAULT 15,
            force_kitsu_fallback INTEGER NOT NULL DEFAULT 0,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query("ALTER TABLE config ADD COLUMN title_language TEXT NOT NULL DEFAULT 'english'")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN jellyfin_use_ssl INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN jellyfin_api_key TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN jellyfin_port TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN jellyfin_host TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN quality_profile TEXT NOT NULL DEFAULT 'web_1080'")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN quality_cutoff TEXT NOT NULL DEFAULT 'bd_1080'")
        .execute(db)
        .await
        .ok();

    sqlx::query(
        "ALTER TABLE config ADD COLUMN finished_series_quality TEXT NOT NULL DEFAULT 'prefer_bd'",
    )
    .execute(db)
    .await
    .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN force_mal_fallback INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN blocked_groups TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN rss_enabled INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // 15 minutes, not less: direct feeds like SubsPlease rate-limit
    // polling more strictly than Nyaa.
    sqlx::query("ALTER TABLE config ADD COLUMN rss_interval_minutes INTEGER NOT NULL DEFAULT 15")
        .execute(db)
        .await
        .ok();

    // jellyfin_url replaces jellyfin_host / port / use_ssl. An empty one is
    // built from them below.
    sqlx::query("ALTER TABLE config ADD COLUMN jellyfin_url TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query(
        r#"
        UPDATE config SET jellyfin_url =
            CASE
                WHEN jellyfin_url != '' THEN jellyfin_url
                WHEN jellyfin_host = '' THEN ''
                WHEN jellyfin_use_ssl = 1 AND jellyfin_port != '' THEN 'https://' || jellyfin_host || ':' || jellyfin_port
                WHEN jellyfin_use_ssl = 1 THEN 'https://' || jellyfin_host
                WHEN jellyfin_port != '' THEN 'http://' || jellyfin_host || ':' || jellyfin_port
                ELSE 'http://' || jellyfin_host
            END
        WHERE id = 1 AND jellyfin_url = '' AND jellyfin_host != ''
        "#,
    )
    .execute(db)
    .await
    .ok();

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS series (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            anilist_id INTEGER NOT NULL UNIQUE,
            mal_id INTEGER,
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
    .await?;

    sqlx::query("ALTER TABLE series ADD COLUMN title_native TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN mal_id INTEGER")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN title_romaji TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN title_english TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN cover_url TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN format TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN status TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN episodes INTEGER")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN folder_name TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE series ADD COLUMN monitor_mode TEXT NOT NULL DEFAULT 'future'")
        .execute(db)
        .await
        .ok();

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS episode_cache (
            mal_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            aired TEXT NOT NULL DEFAULT '',
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (mal_id, episode_number)
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS kitsu_episode_cache (
            kitsu_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            aired TEXT NOT NULL DEFAULT '',
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (kitsu_id, episode_number)
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS episode_monitor_state (
            series_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            monitored INTEGER NOT NULL DEFAULT 0,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (series_id, episode_number),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS rss_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            started_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            finished_at DATETIME,
            trigger_source TEXT NOT NULL DEFAULT 'manual',
            status TEXT NOT NULL DEFAULT 'running',
            items_seen INTEGER NOT NULL DEFAULT 0,
            matched INTEGER NOT NULL DEFAULT 0,
            grabbed INTEGER NOT NULL DEFAULT 0,
            skipped INTEGER NOT NULL DEFAULT 0,
            detail TEXT NOT NULL DEFAULT ''
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS rss_seen (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_key TEXT NOT NULL UNIQUE,
            title TEXT NOT NULL DEFAULT '',
            link TEXT NOT NULL DEFAULT '',
            series_id INTEGER,
            series_title TEXT NOT NULL DEFAULT '',
            group_name TEXT NOT NULL DEFAULT '',
            is_batch INTEGER NOT NULL DEFAULT 0,
            decision TEXT NOT NULL DEFAULT 'skipped',
            reason TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT 'rss',
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (series_id) REFERENCES series(id)
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS series_relations_cache (
            series_id INTEGER NOT NULL,
            related_provider_id INTEGER NOT NULL,
            related_mal_id INTEGER,
            title_romaji TEXT NOT NULL DEFAULT '',
            title_english TEXT NOT NULL DEFAULT '',
            title_native TEXT NOT NULL DEFAULT '',
            cover_url TEXT NOT NULL DEFAULT '',
            format TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT '',
            episodes INTEGER,
            relation_type TEXT NOT NULL DEFAULT '',
            season_year INTEGER,
            media_type TEXT NOT NULL DEFAULT '',
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (series_id, related_provider_id, relation_type),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS series_episode_metadata (
            series_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            title_romaji TEXT NOT NULL DEFAULT '',
            title_english TEXT NOT NULL DEFAULT '',
            title_native TEXT NOT NULL DEFAULT '',
            aired TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT '',
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (series_id, episode_number),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS provider_metadata_cache (
            provider_id INTEGER PRIMARY KEY,
            mal_id INTEGER,
            detail_json TEXT NOT NULL,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;

    // `identify::load::fingerprint` reads COUNT(*) and MAX(cached_at) of
    // both provider caches on every franchise load. `cached_at` sits after
    // the multi-KB `detail_json`, so without an index MAX walks every
    // overflow chain.
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_provider_metadata_cache_cached_at ON provider_metadata_cache (cached_at)")
        .execute(db)
        .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS provider_relations_cache (
            provider_id INTEGER NOT NULL,
            related_provider_id INTEGER NOT NULL,
            related_mal_id INTEGER,
            title_romaji TEXT NOT NULL DEFAULT '',
            title_english TEXT NOT NULL DEFAULT '',
            title_native TEXT NOT NULL DEFAULT '',
            cover_url TEXT NOT NULL DEFAULT '',
            format TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT '',
            episodes INTEGER,
            relation_type TEXT NOT NULL DEFAULT '',
            season_year INTEGER,
            media_type TEXT NOT NULL DEFAULT '',
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (provider_id, related_provider_id, relation_type)
        )
        "#,
    )
    .execute(db)
    .await?;

    // The fingerprint's MAX(cached_at), and the franchise walk's
    // `related_provider_id IN (...)` (incoming edges), seek instead of scan.
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_provider_relations_cache_cached_at ON provider_relations_cache (cached_at)")
        .execute(db)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_provider_relations_cache_related ON provider_relations_cache (related_provider_id)")
        .execute(db)
        .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS provider_episode_metadata (
            provider_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            title_romaji TEXT NOT NULL DEFAULT '',
            title_english TEXT NOT NULL DEFAULT '',
            title_native TEXT NOT NULL DEFAULT '',
            aired TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT '',
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (provider_id, episode_number)
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
            level TEXT NOT NULL DEFAULT 'info',
            category TEXT NOT NULL DEFAULT 'system',
            message TEXT NOT NULL DEFAULT '',
            detail TEXT NOT NULL DEFAULT ''
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_logs_timestamp ON logs (timestamp DESC)")
        .execute(db)
        .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_logs_level_cat ON logs (level, category)")
        .execute(db)
        .await?;

    // tmdb_api_key and plex_mappings_* are unused; the columns stay in
    // existing databases.
    sqlx::query("ALTER TABLE config ADD COLUMN tmdb_api_key TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // `force_tmdb_fallback` was renamed `force_kitsu_fallback`. The
    // reconciler also drops a stray legacy column left by an earlier
    // ADD-then-RENAME attempt.
    reconcile_column_rename_typed(
        db,
        "config",
        "force_tmdb_fallback",
        "force_kitsu_fallback",
        "INTEGER NOT NULL DEFAULT 0",
        "= 0",
    )
    .await;

    sqlx::query("ALTER TABLE config ADD COLUMN plex_mappings_enabled INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    sqlx::query(
        "ALTER TABLE config ADD COLUMN plex_mappings_auto_refresh INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN post_processing_enabled INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    sqlx::query(
        "ALTER TABLE config ADD COLUMN post_processing_mode TEXT NOT NULL DEFAULT 'hardlink'",
    )
    .execute(db)
    .await
    .ok();

    // Where qBittorrent's downloads are as Ryokan sees them: in Docker,
    // qBit's save_path (e.g. /downloads/) can differ from Ryokan's view.
    sqlx::query("ALTER TABLE config ADD COLUMN qbit_download_path TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS grabbed_torrents (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            hash TEXT NOT NULL DEFAULT '',
            torrent_name TEXT NOT NULL DEFAULT '',
            series_id INTEGER NOT NULL,
            episode_numbers TEXT NOT NULL DEFAULT '[]',
            state TEXT NOT NULL DEFAULT 'pending',
            grabbed_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            imported_at DATETIME,
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_grabbed_torrents_state ON grabbed_torrents (state)",
    )
    .execute(db)
    .await?;

    // Hot-path lookups filter on series_id; the sort key lets per-series
    // reads come back in grab order without a separate sort.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_grabbed_torrents_series ON grabbed_torrents (series_id, grabbed_at DESC)",
    )
    .execute(db)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_grabbed_torrents_hash ON grabbed_torrents (hash) WHERE hash != ''")
        .execute(db)
        .await?;

    // Drop duplicate active grabs of one hash (keeping the oldest) so the
    // unique index below can be created. A no-op once there are none.
    sqlx::query(
        r#"DELETE FROM grabbed_torrents
           WHERE hash != ''
             AND state IN ('pending', 'imported')
             AND id NOT IN (
                 SELECT MIN(id) FROM grabbed_torrents
                 WHERE hash != '' AND state IN ('pending', 'imported')
                 GROUP BY hash
             )"#,
    )
    .execute(db)
    .await?;

    // Backs record_grab's atomic dedup. Limited to active states so a
    // failed (blocklisted) or removed hash can be recorded again.
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_grabbed_torrents_hash_active
         ON grabbed_torrents (hash)
         WHERE hash != '' AND state IN ('pending', 'imported')",
    )
    .execute(db)
    .await?;

    // Per-file series routing for a pack covering several series: one row
    // per sibling with its file indices (into the torrent's file list) and
    // episode numbers, plus one for the parent series covering unclaimed
    // files. A grab with no rows here routes everything to
    // grabbed_torrents.series_id.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS grabbed_torrent_series (
            grab_id INTEGER NOT NULL,
            series_id INTEGER NOT NULL,
            file_indices TEXT NOT NULL DEFAULT '[]',
            episode_numbers TEXT NOT NULL DEFAULT '[]',
            matched_subtitle TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (grab_id, series_id),
            FOREIGN KEY (grab_id) REFERENCES grabbed_torrents(id) ON DELETE CASCADE,
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_grabbed_torrent_series_series ON grabbed_torrent_series (series_id)")
        .execute(db)
        .await?;

    // Per-route offset that turns a file's absolute episode number into the
    // sibling's own (E25 with offset 24 is the sibling's E01). 0 for files
    // already numbered from 1.
    sqlx::query(
        "ALTER TABLE grabbed_torrent_series ADD COLUMN episode_offset INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // Interactive file-picker state, one row per open modal
    // (`models::pending_grabs`). No FK to `series`: series_id is nullable
    // because a grab can start before a series is chosen.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS pending_grabs (
            preview_id TEXT PRIMARY KEY,
            info_hash TEXT NOT NULL DEFAULT '',
            client_kind TEXT NOT NULL DEFAULT '',
            indexer_id INTEGER,
            series_id INTEGER,
            created_at INTEGER NOT NULL,
            heartbeat_at INTEGER NOT NULL,
            file_list_json TEXT NOT NULL DEFAULT '',
            release_metadata_json TEXT NOT NULL DEFAULT '',
            -- Empty = no metadata-fetch error yet; non-empty = human-
            -- readable failure that GET preview promotes to status=error.
            error_message TEXT NOT NULL DEFAULT '',
            -- 1 when add_torrent_paused returned Added for this preview,
            -- 0 when AlreadyPresent. grab_cancel gates its destructive
            -- delete(hash, with_files=true) on this flag so a cancel on
            -- a pre-existing torrent doesn't nuke prior-grab data. The
            -- ALTER TABLE below is idempotency for upgraders; fresh
            -- installs pick up the column from this CREATE.
            we_added_torrent INTEGER NOT NULL DEFAULT 1,
            -- The picker's last tick state as a JSON index list, posted
            -- while the modal is open, so the walkaway auto-commit takes
            -- the files the user had selected. Empty = every file.
            wanted_indices_json TEXT NOT NULL DEFAULT ''
        )
        "#,
    )
    .execute(db)
    .await?;

    // For the walkaway sweep's `heartbeat_at < cutoff`.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_pending_grabs_heartbeat ON pending_grabs (heartbeat_at)",
    )
    .execute(db)
    .await?;

    // For the "already open in another tab?" check.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_pending_grabs_hash ON pending_grabs (info_hash) WHERE info_hash != ''",
    )
    .execute(db)
    .await?;

    // Columns added to the CREATE above after it first shipped.
    sqlx::query("ALTER TABLE pending_grabs ADD COLUMN error_message TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE pending_grabs ADD COLUMN we_added_torrent INTEGER NOT NULL DEFAULT 1")
        .execute(db)
        .await
        .ok();
    sqlx::query(
        "ALTER TABLE pending_grabs ADD COLUMN wanted_indices_json TEXT NOT NULL DEFAULT ''",
    )
    .execute(db)
    .await
    .ok();

    // The client the preview's paused add landed on, so confirm resumes
    // there and not on the default.
    sqlx::query("ALTER TABLE pending_grabs ADD COLUMN download_client_id INTEGER")
        .execute(db)
        .await
        .ok();

    // Linked AL / MAL accounts. At most one row in all, enforced by
    // `external_accounts::link`, not the schema. Tokens are AEAD-encrypted
    // (`services::crypto`) before insert. `refresh_token_encrypted` is empty
    // for AniList (implicit grant, no refresh token).
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS external_accounts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            -- 'anilist' or 'mal'. CHECK keeps a typo from leaking into
            -- the sync task's provider-dispatch match arms.
            provider TEXT NOT NULL CHECK (provider IN ('anilist', 'mal')),
            -- Provider's stable, rename-immune user identifier.
            -- AL: Viewer.id (numeric, stored as string). MAL: id from
            -- `GET /v2/users/@me?fields=id` (also numeric, also stored
            -- as string) — MAL usernames are user-mutable, so keying
            -- on the numeric id is what makes re-link survive a
            -- rename on the provider side.
            provider_user_id TEXT NOT NULL,
            username TEXT NOT NULL DEFAULT '',
            access_token_encrypted BLOB NOT NULL,
            refresh_token_encrypted BLOB NOT NULL DEFAULT x'',
            -- MAL access tokens expire in 30 days; AL implicit tokens
            -- are fixed 1-year. NULL means "no known expiry, don't
            -- preemptively refresh" (the AL case).
            access_token_expires_at INTEGER,
            -- AL's POINT_3 / POINT_5 / POINT_10 / POINT_10_DECIMAL /
            -- POINT_100 per the user's Viewer.mediaListOptions.scoreFormat.
            -- Empty string pre-fetch. MAL hardcodes 'POINT_10'.
            score_format TEXT NOT NULL DEFAULT '',
            -- Delta sync cursor. NULL until the first successful sync.
            list_last_synced_at INTEGER,
            -- Separate cursor for the weekly full-resync backstop
            -- (decision #4). NULL until the first full resync completes.
            list_full_resync_at INTEGER,
            linked_at INTEGER NOT NULL,
            -- Per-list opt-in checkboxes surfaced on Settings →
            -- Connections → External Accounts. Watching + PTW default
            -- on; Paused / Dropped / Completed default off (issue body).
            import_watching INTEGER NOT NULL DEFAULT 1,
            import_planning INTEGER NOT NULL DEFAULT 1,
            import_paused INTEGER NOT NULL DEFAULT 0,
            import_dropped INTEGER NOT NULL DEFAULT 0,
            import_completed INTEGER NOT NULL DEFAULT 0,
            -- Per-account opt-in: skip episodes the user has already
            -- watched on the provider (using the `progress` field).
            -- Default off per decision #7 — airing-series case makes
            -- on-by-default silently broken.
            skip_already_watched INTEGER NOT NULL DEFAULT 0,
            -- Exactly one row per provider (AL / MAL are separate
            -- rows even though the one-at-a-time invariant means only
            -- one will exist in practice). Enforces idempotence on
            -- re-link of the same provider.
            UNIQUE (provider)
        )
        "#,
    )
    .execute(db)
    .await?;

    // series.tmdb_id is unused, kept for existing databases.
    sqlx::query("ALTER TABLE series ADD COLUMN tmdb_id INTEGER")
        .execute(db)
        .await
        .ok();

    // The account that last synced the series, NULL for one added by hand.
    // Removal detection reads it. SET NULL so unlinking an account keeps
    // the imported series.
    sqlx::query(
        "ALTER TABLE series ADD COLUMN synced_from_external_account_id INTEGER \
         REFERENCES external_accounts(id) ON DELETE SET NULL",
    )
    .execute(db)
    .await
    .ok();

    // Set when the user picks a monitor mode, cleared by "Sync from AL/MAL".
    // While set, the watch-list sync and its removal detection leave the
    // mode alone.
    sqlx::query(
        "ALTER TABLE series ADD COLUMN monitor_mode_manual_override INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // The user's score on the linked account. NULL or 0.0 means unrated
    // (never shown as "You: 0"). REAL for AL's POINT_10_DECIMAL.
    sqlx::query("ALTER TABLE series ADD COLUMN user_score REAL")
        .execute(db)
        .await
        .ok();

    // AniList custom-list membership (a series can be on many), reconciled
    // by every sync merge. Only AniList has custom lists; `provider`
    // namespaces them anyway.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS series_custom_lists (
            series_id INTEGER NOT NULL,
            provider TEXT NOT NULL,
            list_name TEXT NOT NULL,
            PRIMARY KEY (series_id, provider, list_name),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_series_custom_lists_list_name \
         ON series_custom_lists (list_name)",
    )
    .execute(db)
    .await?;

    // Genres for the library filter, copied out of the cached metadata
    // JSON on every refresh and sync merge so the filter reads an index.
    // No `provider` column: AL and MAL share the genre vocabulary.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS series_genres (
            series_id INTEGER NOT NULL,
            genre TEXT NOT NULL,
            PRIMARY KEY (series_id, genre),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_series_genres_genre \
         ON series_genres (genre)",
    )
    .execute(db)
    .await?;

    // MAL entries the last MAL sync couldn't map to AniList, for the
    // account card's banner. AL syncs leave it at 0.
    sqlx::query(
        "ALTER TABLE external_accounts ADD COLUMN last_sync_deferred_count INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // Set when a sync is refused for auth (AL 401/403, dead MAL refresh
    // token), cleared by the next success. Drives "Re-link required".
    sqlx::query(
        "ALTER TABLE external_accounts ADD COLUMN last_sync_auth_failed INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // List entries whose merge failed, for the next delta sync to retry
    // (`external_sync::cursor::FailedEntries` as JSON).
    sqlx::query(
        "ALTER TABLE external_accounts ADD COLUMN sync_failed_entries TEXT NOT NULL DEFAULT ''",
    )
    .execute(db)
    .await
    .ok();

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS series_metadata_cache (
            series_id INTEGER PRIMARY KEY,
            provider_id INTEGER NOT NULL,
            mal_id INTEGER,
            detail_json TEXT NOT NULL,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_series_metadata_cache_cached_at ON series_metadata_cache (cached_at DESC)")
        .execute(db)
        .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS artwork_cache (
            cache_key TEXT PRIMARY KEY,
            parent_kind TEXT NOT NULL DEFAULT '',
            parent_id INTEGER,
            image_kind TEXT NOT NULL DEFAULT '',
            source_url TEXT NOT NULL DEFAULT '',
            local_path TEXT NOT NULL DEFAULT '',
            content_type TEXT NOT NULL DEFAULT '',
            last_write INTEGER NOT NULL DEFAULT 0,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (parent_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_artwork_cache_parent ON artwork_cache (parent_kind, parent_id, image_kind)")
        .execute(db)
        .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS image_blobs (
            blob_hash TEXT PRIMARY KEY,
            local_path TEXT NOT NULL DEFAULT '',
            content_type TEXT NOT NULL DEFAULT '',
            byte_size INTEGER NOT NULL DEFAULT 0,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS image_refs (
            cache_key TEXT PRIMARY KEY,
            parent_kind TEXT NOT NULL DEFAULT '',
            parent_id INTEGER,
            image_kind TEXT NOT NULL DEFAULT '',
            source_url TEXT NOT NULL DEFAULT '',
            blob_hash TEXT NOT NULL,
            last_write INTEGER NOT NULL DEFAULT 0,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (blob_hash) REFERENCES image_blobs(blob_hash) ON DELETE CASCADE,
            FOREIGN KEY (parent_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_image_refs_parent ON image_refs (parent_kind, parent_id, image_kind)")
        .execute(db)
        .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_image_refs_blob_hash ON image_refs (blob_hash)")
        .execute(db)
        .await?;

    // The validators of the response an image came with, for a
    // conditional request on the next refresh. Empty for a reference
    // written before these columns, which is then fetched in full once.
    sqlx::query("ALTER TABLE image_refs ADD COLUMN etag TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE image_refs ADD COLUMN last_modified TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    // The time (Unix seconds) before which the image's host is not
    // asked again. Zero for a reference written before the column,
    // which is then asked about on the next refresh.
    sqlx::query("ALTER TABLE image_refs ADD COLUMN ask_after INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // Provider artwork never had a library series as its parent.
    crate::models::artwork_cache::detach_provider_refs(db).await?;

    // The images Ryokan put into each series' folder, by content, so an
    // import tells its own `poster.jpg` from somebody else's.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS library_artwork (
            series_id INTEGER NOT NULL,
            image_kind TEXT NOT NULL,
            blob_hash TEXT NOT NULL,
            PRIMARY KEY (series_id, image_kind, blob_hash),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;
    crate::models::artwork_cache::note_library_artwork_from_refs(db).await?;

    // The latest grabbed release for each episode.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS episode_quality_tags (
            series_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            quality_tag TEXT NOT NULL DEFAULT '',
            release_title TEXT NOT NULL DEFAULT '',
            release_group TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL DEFAULT 'grabbed',
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (series_id, episode_number),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    // Every grab per episode, with its state.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS episode_grab_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            series_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            quality_tag TEXT NOT NULL DEFAULT '',
            release_title TEXT NOT NULL DEFAULT '',
            release_group TEXT NOT NULL DEFAULT '',
            file_name TEXT NOT NULL DEFAULT '',
            size_bytes INTEGER NOT NULL DEFAULT 0,
            is_batch INTEGER NOT NULL DEFAULT 0,
            state TEXT NOT NULL DEFAULT 'grabbed',
            grabbed_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_episode_grab_history_series ON episode_grab_history (series_id, episode_number, grabbed_at DESC)")
        .execute(db)
        .await?;

    // `file_name`: the episode's imported file name (the release title
    // until import), distinct from the pack's `release_title`. Formerly
    // `torrent_name`. The RENAME's error is propagated, not `.ok()`: a
    // swallowed failure followed by an ADD would leave an empty `file_name`
    // over intact data, and the next boot would think it migrated. With
    // neither column there is nothing to lose, so plain ADD.
    if !column_exists(db, "episode_grab_history", "file_name").await {
        if column_exists(db, "episode_grab_history", "torrent_name").await {
            sqlx::query("ALTER TABLE episode_grab_history RENAME COLUMN torrent_name TO file_name")
                .execute(db)
                .await?;
        } else {
            sqlx::query(
                "ALTER TABLE episode_grab_history ADD COLUMN file_name TEXT NOT NULL DEFAULT ''",
            )
            .execute(db)
            .await?;
        }
    }

    // For a single-episode grab, the imported file's size once imported.
    // For a batch, the whole torrent's size, shown as "from an X GiB
    // batch" (`mark_grab_history_completed` keeps the two apart).
    sqlx::query(
        "ALTER TABLE episode_grab_history ADD COLUMN size_bytes INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // Whether `size_bytes` is the whole batch or the one file.
    sqlx::query("ALTER TABLE episode_grab_history ADD COLUMN is_batch INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // Search for monitored episodes right after a series is added.
    sqlx::query("ALTER TABLE config ADD COLUMN auto_grab_on_add INTEGER NOT NULL DEFAULT 1")
        .execute(db)
        .await
        .ok();

    // Search the newly monitored, aired episodes after a monitor change.
    sqlx::query(
        "ALTER TABLE config ADD COLUMN search_on_monitoring_change INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // When on, scoring penalizes dual-audio and dub releases.
    sqlx::query("ALTER TABLE config ADD COLUMN prefer_subs INTEGER NOT NULL DEFAULT 1")
        .execute(db)
        .await
        .ok();

    // When off, automatic searches use Nyaa's English-translated category.
    sqlx::query("ALTER TABLE config ADD COLUMN allow_non_english INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // Sonarr-compatible API shim.
    sqlx::query("ALTER TABLE config ADD COLUMN sonarr_enabled INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN sonarr_api_key TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // The shims' year field.
    sqlx::query("ALTER TABLE series ADD COLUMN season_year INTEGER")
        .execute(db)
        .await
        .ok();

    // For temporal inference's "finished a year or more ago": season_year is
    // the start year, and a long run can end years later. From AniList's
    // endDate.year.
    sqlx::query("ALTER TABLE series ADD COLUMN end_year INTEGER")
        .execute(db)
        .await
        .ok();

    // 0: the upgrade sweep skips the series.
    sqlx::query("ALTER TABLE series ADD COLUMN allow_upgrades INTEGER NOT NULL DEFAULT 1")
        .execute(db)
        .await
        .ok();

    // Opt-in for upgrades from private trackers. Gates only the background
    // upgrade sweep, which would otherwise re-grab from a PT unasked.
    sqlx::query("ALTER TABLE series ADD COLUMN allow_pt_upgrades INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // Radarr-compatible API shim (movies).
    sqlx::query("ALTER TABLE config ADD COLUMN radarr_enabled INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN radarr_api_key TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN upgrade_search_enabled INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // Release group to source map, with its built-in seed.
    group_source_map::migrate(db).await?;

    nyaa_description_cache::migrate(db).await?;

    media_probe_cache::migrate(db).await?;

    custom_formats::migrate(db).await?;

    // `manual`, `import` or `defaults`. Rows from before the column read
    // as `manual`.
    sqlx::query("ALTER TABLE custom_formats ADD COLUMN origin TEXT NOT NULL DEFAULT 'manual'")
        .execute(db)
        .await
        .ok();

    // The classification result at grab time, so scoring, upgrades and
    // review read structured fields instead of parsing quality_tag (which
    // is still written).
    sqlx::query("ALTER TABLE episode_quality_tags ADD COLUMN source TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE episode_quality_tags ADD COLUMN resolution TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE episode_quality_tags ADD COLUMN is_remux INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE episode_quality_tags ADD COLUMN classification_confidence REAL NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    sqlx::query(
        "ALTER TABLE episode_quality_tags ADD COLUMN needs_review INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();
    sqlx::query(
        "ALTER TABLE episode_quality_tags ADD COLUMN manual_override INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // BD-RAW / BDMV (a full disc structure), apart from an encode or a
    // Remux. Exclusive with is_remux in the label.
    sqlx::query("ALTER TABLE episode_quality_tags ADD COLUMN is_bdmv INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    // The grab's batch flag, so the post-download classifier keeps
    // temporal inference's "finished a year ago + batch = BluRay" signal.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN is_batch INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // The grab's client kind. Old rows are qBittorrent, the only client
    // there was.
    sqlx::query(
        "ALTER TABLE grabbed_torrents ADD COLUMN client_type TEXT NOT NULL DEFAULT 'qbittorrent'",
    )
    .execute(db)
    .await
    .ok();

    // Set with `state = 'replaced'` (not `removed`, which means gone from
    // the client) when an upgrade's import supersedes this grab. No FK:
    // ON DELETE SET NULL would need a table rebuild in SQLite, and readers
    // tolerate a dangling id.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN replaced_by_grab_id INTEGER")
        .execute(db)
        .await
        .ok();

    // Single-client config columns, which the `download_clients` seed
    // below copies from.
    sqlx::query("ALTER TABLE config ADD COLUMN active_client TEXT NOT NULL DEFAULT 'qbittorrent'")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN deluge_url TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN deluge_password TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN deluge_label TEXT NOT NULL DEFAULT 'ryokan'")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN deluge_download_path TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN transmission_url TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN transmission_user TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN transmission_password TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN transmission_label TEXT NOT NULL DEFAULT 'ryokan'")
        .execute(db)
        .await
        .ok();
    sqlx::query(
        "ALTER TABLE config ADD COLUMN transmission_download_path TEXT NOT NULL DEFAULT ''",
    )
    .execute(db)
    .await
    .ok();

    sqlx::query("ALTER TABLE config ADD COLUMN rtorrent_url TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN rtorrent_user TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN rtorrent_password TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN rtorrent_label TEXT NOT NULL DEFAULT 'ryokan'")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN rtorrent_download_path TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // Unused columns, kept: dropping them rewrites the whole table.
    sqlx::query("ALTER TABLE config ADD COLUMN remote_path_remote TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN remote_path_local TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // Copy a `remote_path_local` value into the active client's download
    // path. Only into an empty one, so a rerun is a no-op.
    let _ = sqlx::query(
        "UPDATE config
         SET deluge_download_path = remote_path_local
         WHERE active_client = 'deluge'
           AND remote_path_local <> ''
           AND deluge_download_path = ''",
    )
    .execute(db)
    .await;
    let _ = sqlx::query(
        "UPDATE config
         SET qbit_download_path = remote_path_local
         WHERE active_client = 'qbittorrent'
           AND remote_path_local <> ''
           AND qbit_download_path = ''",
    )
    .execute(db)
    .await;

    // `client_content_path`: the client's own content path (or save_path),
    // stamped when the client reports the torrent complete. Formerly
    // `qbit_content_path`. Never ADD the legacy column first: every boot
    // would then hit the both-present arm, and DROP COLUMN rewrites the
    // whole table.
    reconcile_column_rename(
        db,
        "grabbed_torrents",
        "qbit_content_path",
        "client_content_path",
    )
    .await;

    // Rewrite base32 (32-char) hashes to lowercase hex, which is what the
    // clients report. Self-guarding: hex hashes are 40 chars and never
    // match again. The unused `base32_backfill_done` column some databases
    // carry is left in place.
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, hash FROM grabbed_torrents WHERE LENGTH(hash) = 32")
            .fetch_all(db)
            .await
            .unwrap_or_default();

    for (id, b32_hash) in rows {
        if let Some(bytes) = crate::services::nyaa::base32_decode_infohash(&b32_hash) {
            let hex_hash = hex::encode(bytes);
            let _ = sqlx::query("UPDATE grabbed_torrents SET hash = ? WHERE id = ?")
                .bind(&hex_hash)
                .bind(id)
                .execute(db)
                .await;
        }
    }

    // "WEB-DL" or "WEBRip" when the name tells them apart, else empty.
    sqlx::query("ALTER TABLE episode_quality_tags ADD COLUMN web_kind TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    // The `Vec<SourceEvidence>` as JSON, so Needs Review can show why a row
    // was flagged. Empty when there was no live trail.
    sqlx::query(
        "ALTER TABLE episode_quality_tags ADD COLUMN classification_evidence TEXT NOT NULL DEFAULT ''",
    )
    .execute(db)
    .await
    .ok();

    // When the full classifier (ffprobe included) last ran on the file.
    // NULL until then: a grab-time write is filename-only and leaves it
    // alone, a re-grab included. The library sweep skips rows with an
    // unknown source and a stamp, since the same bytes give the same
    // verdict.
    sqlx::query("ALTER TABLE episode_quality_tags ADD COLUMN classification_attempted_at TEXT")
        .execute(db)
        .await
        .ok();

    // Must run after the episode_quality_tags columns above exist.
    group_source_map::reconcile_episode_seed_drift(db).await?;
    group_source_map::reset_overruled_group_verdicts(db).await?;

    // Floor for a candidate's summed Custom Format score. i32::MIN means no
    // floor.
    sqlx::query("ALTER TABLE config ADD COLUMN custom_format_minimum_score INTEGER NOT NULL DEFAULT -2147483648")
        .execute(db)
        .await
        .ok();

    // SeaDex best-release boost, off by default so upgrades don't start
    // unasked. Ignored when a SeaDexBest Custom Format exists.
    sqlx::query("ALTER TABLE config ADD COLUMN seadex_enabled INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // quality_profile / quality_cutoff split into source and resolution
    // fields. preferred_resolution already held a bare resolution ("1080").
    sqlx::query("ALTER TABLE config ADD COLUMN preferred_source TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN cutoff_source TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN cutoff_resolution TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // Fill the new columns from the combined fields, only where still empty.
    sqlx::query(
        r#"
        UPDATE config SET preferred_source = CASE
            WHEN quality_profile LIKE 'web_%' THEN 'web'
            WHEN quality_profile LIKE 'bd_%' THEN 'bluray'
            WHEN quality_profile LIKE 'remux_%' THEN 'bluray'
            WHEN quality_profile = 'dvd' THEN 'dvd'
            ELSE 'web'
        END
        WHERE id = 1 AND preferred_source = ''
        "#,
    )
    .execute(db)
    .await
    .ok();

    sqlx::query(
        r#"
        UPDATE config SET cutoff_source = CASE
            WHEN quality_cutoff LIKE 'web_%' THEN 'web'
            WHEN quality_cutoff LIKE 'bd_%' THEN 'bluray'
            WHEN quality_cutoff LIKE 'remux_%' THEN 'bluray'
            WHEN quality_cutoff = 'dvd' THEN 'dvd'
            ELSE 'bluray'
        END
        WHERE id = 1 AND cutoff_source = ''
        "#,
    )
    .execute(db)
    .await
    .ok();

    sqlx::query(
        r#"
        UPDATE config SET cutoff_resolution = CASE
            WHEN quality_cutoff LIKE '%_480' OR quality_cutoff = 'dvd' THEN '480'
            WHEN quality_cutoff LIKE '%_720' THEN '720'
            WHEN quality_cutoff LIKE '%_1080' THEN '1080'
            WHEN quality_cutoff LIKE '%_2160' THEN '2160'
            ELSE '1080'
        END
        WHERE id = 1 AND cutoff_resolution = ''
        "#,
    )
    .execute(db)
    .await
    .ok();

    // Bring stored `quality_tag` labels to the current Sonarr-style form
    // (`BD-1080p`, `BD-1080p Remux`, `BD-1080p RAW`, `WEB-1080p`,
    // `WEBRip-1080p`, ...). `episode_quality_tags` regenerates the label
    // from its structured columns. `episode_grab_history` has none, so it
    // gets ordered REPLACEs on the old label shapes below.
    //
    // The CASE is in both SET and WHERE on purpose: only rows whose label
    // would change are written, so a boot on a migrated database writes
    // nothing (rewriting every row churned the WAL and held the write lock
    // into the first request). Keep the two CASEs identical.
    sqlx::query(
        r#"
        UPDATE episode_quality_tags SET quality_tag = CASE
            WHEN TRIM(COALESCE(source, '')) = ''
              OR LOWER(source) = 'unknown' THEN
                CASE WHEN COALESCE(resolution, '') IN ('', 'Unknown')
                     THEN 'Unknown' ELSE resolution END
            ELSE
                (CASE
                    WHEN LOWER(source) IN ('bluray', 'blu-ray', 'bd') THEN 'BD'
                    WHEN LOWER(source) = 'web' THEN
                        CASE
                            WHEN LOWER(COALESCE(web_kind, '')) IN ('webrip', 'web-rip', 'web.rip') THEN 'WEBRip'
                            ELSE 'WEB'
                        END
                    ELSE UPPER(source)
                END)
                || CASE WHEN COALESCE(resolution, '') IN ('', 'Unknown')
                        THEN '' ELSE '-' || resolution END
                || CASE
                    WHEN LOWER(source) IN ('bluray', 'blu-ray', 'bd')
                         AND COALESCE(is_bdmv, 0) = 1 THEN ' RAW'
                    WHEN LOWER(source) IN ('bluray', 'blu-ray', 'bd')
                         AND COALESCE(is_remux, 0) = 1 THEN ' Remux'
                    ELSE ''
                END
        END
        WHERE COALESCE(quality_tag, '') <> CASE
            WHEN TRIM(COALESCE(source, '')) = ''
              OR LOWER(source) = 'unknown' THEN
                CASE WHEN COALESCE(resolution, '') IN ('', 'Unknown')
                     THEN 'Unknown' ELSE resolution END
            ELSE
                (CASE
                    WHEN LOWER(source) IN ('bluray', 'blu-ray', 'bd') THEN 'BD'
                    WHEN LOWER(source) = 'web' THEN
                        CASE
                            WHEN LOWER(COALESCE(web_kind, '')) IN ('webrip', 'web-rip', 'web.rip') THEN 'WEBRip'
                            ELSE 'WEB'
                        END
                    ELSE UPPER(source)
                END)
                || CASE WHEN COALESCE(resolution, '') IN ('', 'Unknown')
                        THEN '' ELSE '-' || resolution END
                || CASE
                    WHEN LOWER(source) IN ('bluray', 'blu-ray', 'bd')
                         AND COALESCE(is_bdmv, 0) = 1 THEN ' RAW'
                    WHEN LOWER(source) IN ('bluray', 'blu-ray', 'bd')
                         AND COALESCE(is_remux, 0) = 1 THEN ' Remux'
                    ELSE ''
                END
        END
        "#,
    )
    .execute(db)
    .await
    .ok();

    // REPLACE is a plain substring swap, so this goes in order. Pass A turns
    // space-joined labels ("BluRay BDMV 1080p") into the dash form, the
    // qualified BluRay patterns before the bare "BluRay ". Pass B reorders
    // `BD-{RAW|Remux}-{res}` into `BD-{res} {RAW|Remux}`, one entry per
    // resolution, as do the `WEBDL-<res>` fixes. A new `Resolution`
    // variant needs its entries here.
    for (old, new) in [
        // Pass A
        ("BluRay BDMV ", "BD-RAW-"),
        ("BluRay Remux ", "BD-Remux-"),
        ("BluRay ", "BD-"),
        // WEB-DL is labeled plain "WEB".
        ("WEB-DL ", "WEB-"),
        ("WEBRip ", "WEBRip-"),
        ("Web ", "WEB-"),
        ("HDTV ", "HDTV-"),
        ("DVD ", "DVD-"),
        ("TV ", "TV-"),
        // Pass B
        ("BD-RAW-480p", "BD-480p RAW"),
        ("BD-RAW-576p", "BD-576p RAW"),
        ("BD-RAW-720p", "BD-720p RAW"),
        ("BD-RAW-1080p", "BD-1080p RAW"),
        ("BD-RAW-2160p", "BD-2160p RAW"),
        ("BD-Remux-480p", "BD-480p Remux"),
        ("BD-Remux-576p", "BD-576p Remux"),
        ("BD-Remux-720p", "BD-720p Remux"),
        ("BD-Remux-1080p", "BD-1080p Remux"),
        ("BD-Remux-2160p", "BD-2160p Remux"),
        ("WEBRIP-", "WEBRip-"),
        ("WEBDL-480p", "WEB-480p"),
        ("WEBDL-576p", "WEB-576p"),
        ("WEBDL-720p", "WEB-720p"),
        ("WEBDL-1080p", "WEB-1080p"),
        ("WEBDL-2160p", "WEB-2160p"),
    ] {
        let like_pat = format!("%{}%", old);
        let _ = sqlx::query(
            "UPDATE episode_grab_history
             SET quality_tag = REPLACE(quality_tag, ?, ?)
             WHERE quality_tag LIKE ?",
        )
        .bind(old)
        .bind(new)
        .bind(like_pat)
        .execute(db)
        .await;
    }

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS scheduled_task_runs (
            task_key TEXT PRIMARY KEY,
            display_name TEXT NOT NULL DEFAULT '',
            schedule_label TEXT NOT NULL DEFAULT '',
            enabled INTEGER NOT NULL DEFAULT 1,
            last_started_at DATETIME,
            last_finished_at DATETIME,
            last_status TEXT NOT NULL DEFAULT 'idle',
            last_detail TEXT NOT NULL DEFAULT '',
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;

    // Stored run summaries in an old wording stay until the task runs
    // again (RSS sync with RSS off, never), so rewrite them: the RSS
    // summary to "Processed 75 items | Matched 0 | Grabbed 0 | Skipped 75",
    // any other dot-separated one to commas. Both touch nothing once no row
    // holds the old form. The first uses GLOB because LIKE is
    // case-insensitive: it would match the new form too and rewrite every
    // `rss_runs` row (never pruned) on every start.
    for (table, column) in [
        ("scheduled_task_runs", "last_detail"),
        ("rss_runs", "detail"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table}
             SET {column} = REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE({column},
                 ' • matched ', ' | Matched '), ' • grabbed ', ' | Grabbed '), ' • skipped ', ' | Skipped '),
                 ', matched ', ' | Matched '), ', grabbed ', ' | Grabbed '), ', skipped ', ' | Skipped ')
             WHERE {column} GLOB 'Processed * items*'
               AND ({column} GLOB '* matched *' OR {column} GLOB '* grabbed *' OR {column} GLOB '* skipped *')"
        )))
        .execute(db)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table}
             SET {column} = REPLACE(REPLACE({column}, ' • ', ', '), ' · ', ', ')
             WHERE {column} LIKE '% • %' OR {column} LIKE '% · %'"
        )))
        .execute(db)
        .await?;
    }

    // Fill an empty folder_name from the English, romaji or plain title.
    let empty_folder_rows: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT id, title, title_romaji, title_english FROM series WHERE folder_name = '' OR folder_name IS NULL",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();

    for (id, title, title_romaji, title_english) in &empty_folder_rows {
        let best = if !title_english.is_empty() {
            title_english.as_str()
        } else if !title_romaji.is_empty() {
            title_romaji.as_str()
        } else {
            title.as_str()
        };
        let folder = crate::services::media::sanitize_folder_name(best);
        if !folder.is_empty() {
            let _ = sqlx::query("UPDATE series SET folder_name = ? WHERE id = ?")
                .bind(&folder)
                .bind(id)
                .execute(db)
                .await;
        }
    }

    // Extra Nyaa query tokens appended verbatim after the title: a global
    // default on `config`, a per-series override on `series`. Empty: none.
    sqlx::query(
        "ALTER TABLE config ADD COLUMN default_custom_query_tokens TEXT NOT NULL DEFAULT ''",
    )
    .execute(db)
    .await
    .ok();
    sqlx::query("ALTER TABLE series ADD COLUMN custom_query_tokens TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    // Per-series alternate titles, one per line: names release groups use
    // that AniList doesn't list. Automatic grabs need an exact title match.
    sqlx::query("ALTER TABLE series ADD COLUMN alternate_titles TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // `*_restrict_to_group` was renamed `*_restrict_to_uploader`.
    reconcile_column_rename(
        db,
        "config",
        "default_restrict_to_group",
        "default_restrict_to_uploader",
    )
    .await;
    reconcile_column_rename(db, "series", "restrict_to_group", "restrict_to_uploader").await;

    // Episodes before this entry in absolute numbering, so an absolute
    // release number maps onto a cour (47 prior + E9 = "- 56"). Decided
    // only by `anime_relations::cumulative_prior_episodes`.
    sqlx::query(
        "ALTER TABLE series ADD COLUMN cumulative_prior_episodes INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // SeaDex lookups persisted across restarts (24 h window), so a restart
    // doesn't re-fetch every series. Errors are not persisted: a restart
    // should probe again.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS seadex_lookup_cache (
            anilist_id INTEGER PRIMARY KEY,
            payload_json TEXT NOT NULL,
            cached_at INTEGER NOT NULL
        )
        "#,
    )
    .execute(db)
    .await?;

    // When the file picker opens: `batches_only` or `never`.
    sqlx::query(
        "ALTER TABLE config ADD COLUMN grab_preview_mode TEXT NOT NULL DEFAULT 'batches_only'",
    )
    .execute(db)
    .await
    .ok();

    // Watch-list sync interval in minutes, clamped to 15..=10080 on save
    // and again on read.
    sqlx::query(
        "ALTER TABLE config ADD COLUMN external_sync_interval_minutes INTEGER NOT NULL DEFAULT 30",
    )
    .execute(db)
    .await
    .ok();

    // Torznab / newznab indexers. Nyaa never gets a row. `kind` is
    // `torznab` or `newznab`. `priority` follows Sonarr's convention,
    // lower preferred (1-50, default 25), and orders fan-out and breaks
    // dedup and display ties. `caps_json` / `caps_refreshed_at` hold the
    // `t=caps` response, 7-day lazy TTL. `request_timeout_secs` NULL means
    // the default (`RYOKAN_INDEXER_DEFAULT_TIMEOUT_SECS`, else 30 s).
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS indexers (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            kind TEXT NOT NULL,
            url TEXT NOT NULL,
            api_key TEXT NOT NULL DEFAULT '',
            priority INTEGER NOT NULL DEFAULT 25,
            enabled INTEGER NOT NULL DEFAULT 1,
            is_private_tracker INTEGER NOT NULL DEFAULT 0,
            seed_ratio REAL,
            seed_time_minutes INTEGER,
            min_seeders INTEGER NOT NULL DEFAULT 1,
            request_timeout_secs INTEGER,
            caps_json TEXT NOT NULL DEFAULT '',
            caps_refreshed_at INTEGER,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
        )
        "#,
    )
    .execute(db)
    .await?;

    // The indexer that surfaced the grab. No FK (ALTER TABLE can't add
    // one), so deleting an indexer NULLs it by hand. NULL (Nyaa, or a
    // deleted indexer) means no per-indexer rules apply.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN indexer_id INTEGER")
        .execute(db)
        .await
        .ok();

    // The client the grab went to, so post-processing looks for it there.
    // NULL (old rows, or no client at the time): the default client.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN download_client_id INTEGER")
        .execute(db)
        .await
        .ok();

    // Set when the indexer's seed ratio / time rules were applied at add.
    // Delete paths leave such a torrent in the client to finish seeding.
    sqlx::query(
        "ALTER TABLE grabbed_torrents ADD COLUMN respect_seed_rules INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // Set while the client does not have those rules yet. Post-processing
    // sets them once it lists the download (`post_processing::seed_rules`).
    sqlx::query(
        "ALTER TABLE grabbed_torrents ADD COLUMN seed_rules_owed INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // JSON array of the paths (Ryokan's view) an import took its files
    // from. Episode and series deletes clean them up when SAB's
    // `del_files=1` misses them: SAB can report the parent complete dir
    // while the .mkv sits in a subfolder from the archive. NULL when no
    // import succeeded.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN imported_source_paths TEXT")
        .execute(db)
        .await
        .ok();

    // Repeats the ALTER above; a no-op.
    sqlx::query("ALTER TABLE series ADD COLUMN allow_pt_upgrades INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // Empty until generated, and empty refuses every push.
    sqlx::query("ALTER TABLE config ADD COLUMN autobrr_api_key TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // One row per configured client (several of one kind allowed). Seeded
    // once from the single-client config columns below.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS download_clients (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            kind TEXT NOT NULL,
            url TEXT NOT NULL,
            username TEXT NOT NULL DEFAULT '',
            password TEXT NOT NULL DEFAULT '',
            label TEXT NOT NULL DEFAULT '',
            download_path TEXT NOT NULL DEFAULT '',
            enabled INTEGER NOT NULL DEFAULT 1,
            is_default INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
        )",
    )
    .execute(db)
    .await
    .ok();

    // The indexer's pinned client, NULL for the default. ALTER can't add
    // ON DELETE SET NULL, so deleting a client NULLs these by hand.
    sqlx::query("ALTER TABLE indexers ADD COLUMN download_client_id INTEGER")
        .execute(db)
        .await
        .ok();

    // Nyaa has no `indexers` row, so its pin lives on config.
    sqlx::query("ALTER TABLE config ADD COLUMN nyaa_download_client_id INTEGER")
        .execute(db)
        .await
        .ok();

    // Seed one default `download_clients` row from the single-client
    // config, once (`schema_migrations`), so it isn't re-created after
    // the user changes their clients.
    crate::models::group_source_map::ensure_schema_migrations_table(db)
        .await
        .ok();
    if !crate::models::group_source_map::migration_already_applied(
        db,
        "multi_client_seed_default_v1",
    )
    .await
    .unwrap_or(false)
    {
        // Each read falls back to empty on its own, so one unreadable
        // kind can't keep the migration from ever being marked applied.
        let legacy_qbit = sqlx::query_as::<_, (String, String, String, String, String, String)>(
            "SELECT active_client, qbit_url, qbit_user, qbit_pass, qbit_category, qbit_download_path \
             FROM config WHERE id = 1",
        )
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        let legacy_deluge = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT deluge_url, deluge_password, deluge_label, deluge_download_path \
             FROM config WHERE id = 1",
        )
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        let legacy_tx = sqlx::query_as::<_, (String, String, String, String, String)>(
            "SELECT transmission_url, transmission_user, transmission_password, \
                    transmission_label, transmission_download_path \
             FROM config WHERE id = 1",
        )
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        let legacy_rt = sqlx::query_as::<_, (String, String, String, String, String)>(
            "SELECT rtorrent_url, rtorrent_user, rtorrent_password, rtorrent_label, \
                    rtorrent_download_path \
             FROM config WHERE id = 1",
        )
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

        let (active, q_url, q_user, q_pass, q_cat, q_dp) = legacy_qbit;
        let (d_url, d_pass, d_label, d_dp) = legacy_deluge;
        let (t_url, t_user, t_pass, t_label, t_dp) = legacy_tx;
        let (r_url, r_user, r_pass, r_label, r_dp) = legacy_rt;

        let (name, kind, url, username, password, label, download_path) = match active.as_str() {
            "deluge" => (
                "Deluge",
                "deluge",
                d_url,
                String::new(),
                d_pass,
                d_label,
                d_dp,
            ),
            "transmission" => (
                "Transmission",
                "transmission",
                t_url,
                t_user,
                t_pass,
                t_label,
                t_dp,
            ),
            "rtorrent" => ("rTorrent", "rtorrent", r_url, r_user, r_pass, r_label, r_dp),
            _ => (
                "qBittorrent",
                "qbittorrent",
                q_url,
                q_user,
                q_pass,
                q_cat,
                q_dp,
            ),
        };
        // The marker gets its own transaction so a failed seed doesn't
        // retry every boot. Both are best-effort: a missed seed is fixed
        // in Settings, which beats blocking startup.
        if let Ok(mut tx) = db.begin().await {
            let _ = crate::models::group_source_map::mark_migration_applied(
                &mut tx,
                "multi_client_seed_default_v1",
            )
            .await;
            let _ = tx.commit().await;
        }
        // Seed only a configured slot (non-empty URL).
        if !url.is_empty()
            && let Ok(mut tx) = db.begin().await
        {
            let _ = sqlx::query(
                "INSERT INTO download_clients
                 (name, kind, url, username, password, label, download_path, enabled, is_default)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 1, 1)",
            )
            .bind(name)
            .bind(kind)
            .bind(url)
            .bind(username)
            .bind(password)
            .bind(label)
            .bind(download_path)
            .execute(&mut *tx)
            .await;
            let _ = tx.commit().await;
        }
    }

    // The single-client passwords were copied into `download_clients` by
    // the seed and nothing reads them. Blank the plaintext copies once,
    // only after the seed ran.
    {
        use crate::models::group_source_map::{mark_migration_applied, migration_already_applied};
        const ID: &str = "legacy_client_passwords_cleared_v1";
        if migration_already_applied(db, "multi_client_seed_default_v1")
            .await
            .unwrap_or(false)
            && !migration_already_applied(db, ID).await.unwrap_or(false)
            && let Ok(mut tx) = db.begin().await
            && sqlx::query(
                "UPDATE config SET qbit_pass = '', deluge_password = '', \
                 transmission_password = '', rtorrent_password = ''",
            )
            .execute(&mut *tx)
            .await
            .is_ok()
        {
            let _ = mark_migration_applied(&mut tx, ID).await;
            let _ = tx.commit().await;
        }
    }

    // A client row's blank download path means "no mapping". Rows that
    // relied on the old fallback to `config.<active_client>_download_path`
    // get that value written onto them once: every blank torrent-client
    // row, of any kind, since all of them were mapped through it. Usenet
    // rows stay blank (the fallback was never right for them).
    // Post-processing no longer reads the config field.
    {
        use crate::models::group_source_map::{mark_migration_applied, migration_already_applied};
        const ID: &str = "legacy_download_path_on_rows_v1";
        if migration_already_applied(db, "multi_client_seed_default_v1")
            .await
            .unwrap_or(false)
            && !migration_already_applied(db, ID).await.unwrap_or(false)
            && let Ok(mut tx) = db.begin().await
            && sqlx::query(
                "UPDATE download_clients \
                 SET download_path = ( \
                     SELECT CASE active_client \
                         WHEN 'deluge' THEN deluge_download_path \
                         WHEN 'transmission' THEN transmission_download_path \
                         WHEN 'rtorrent' THEN rtorrent_download_path \
                         ELSE qbit_download_path END \
                     FROM config WHERE id = 1) \
                 WHERE TRIM(download_path) = '' \
                   AND kind IN ('qbittorrent', 'deluge', 'transmission', 'rtorrent') \
                   AND COALESCE(( \
                     SELECT TRIM(CASE active_client \
                         WHEN 'deluge' THEN deluge_download_path \
                         WHEN 'transmission' THEN transmission_download_path \
                         WHEN 'rtorrent' THEN rtorrent_download_path \
                         ELSE qbit_download_path END) \
                     FROM config WHERE id = 1), '') != ''",
            )
            .execute(&mut *tx)
            .await
            .is_ok()
        {
            let _ = mark_migration_applied(&mut tx, ID).await;
            let _ = tx.commit().await;
        }
    }

    // Direct RSS feeds (per-uploader Nyaa filters, SubsPlease, ...), renamed
    // `direct_rss_feeds` below. Items share the `rss_seen` dedup.
    // `download_client_id` pins a client, NULL for the default.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS rss_feeds (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            url TEXT NOT NULL UNIQUE,
            enabled INTEGER NOT NULL DEFAULT 1,
            download_client_id INTEGER REFERENCES download_clients(id) ON DELETE SET NULL,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
        )
        "#,
    )
    .execute(db)
    .await?;

    // Opt-in: the indexer's RSS endpoint joins each RSS sync.
    sqlx::query("ALTER TABLE indexers ADD COLUMN rss_enabled INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // Last poll status shown on the indexer's Settings row.
    sqlx::query("ALTER TABLE indexers ADD COLUMN rss_last_polled_at INTEGER")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE indexers ADD COLUMN rss_last_poll_error TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE indexers ADD COLUMN rss_last_item_count INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    // Category override (comma-separated torznab ids), sent as written.
    // Blank asks for what the series needs (5070, plus Movies or XXX by
    // format and adult flag), falling back to the indexer's caps.
    sqlx::query("ALTER TABLE indexers ADD COLUMN categories TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    // What Prowlarr sent with an indexer it added and Ryokan has no setting
    // for, as JSON, so the shim can answer it back.
    sqlx::query("ALTER TABLE indexers ADD COLUMN synced_settings TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    // Never skip a torrent's files. On for the private trackers there are when
    // the column is added: their packs were downloaded whole until then.
    if let Ok(mut tx) = db.begin().await
        && sqlx::query("ALTER TABLE indexers ADD COLUMN whole_torrents INTEGER NOT NULL DEFAULT 0")
            .execute(&mut *tx)
            .await
            .is_ok()
        && sqlx::query("UPDATE indexers SET whole_torrents = is_private_tracker")
            .execute(&mut *tx)
            .await
            .is_ok()
    {
        tx.commit().await?;
    }

    // RENAME keeps every column, the download_client_id FK included.
    sqlx::query("ALTER TABLE rss_feeds RENAME TO direct_rss_feeds")
        .execute(db)
        .await
        .ok();
    // `detected_protocol` is set by a sync. Once set, a client pin must
    // match it.
    sqlx::query("ALTER TABLE direct_rss_feeds ADD COLUMN request_timeout_secs INTEGER")
        .execute(db)
        .await
        .ok();
    sqlx::query(
        "ALTER TABLE direct_rss_feeds ADD COLUMN detected_protocol TEXT NOT NULL DEFAULT ''",
    )
    .execute(db)
    .await
    .ok();
    sqlx::query("ALTER TABLE direct_rss_feeds ADD COLUMN last_polled_at INTEGER")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE direct_rss_feeds ADD COLUMN last_poll_error TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query(
        "ALTER TABLE direct_rss_feeds ADD COLUMN last_item_count INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();

    // Dedup is scoped by source, since sites can share numeric GUIDs:
    //   ('nyaa', NULL), ('indexer', indexer id), ('direct', feed id).
    // Rows with the old default `source = 'rss'` are Nyaa's.
    sqlx::query("UPDATE rss_seen SET source = 'nyaa' WHERE source = 'rss'")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE rss_seen ADD COLUMN source_id INTEGER")
        .execute(db)
        .await
        .ok();
    // `source_id IS NULL` can use this index; no COALESCE needed.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_rss_seen_source_key \
         ON rss_seen (source, source_id, item_key)",
    )
    .execute(db)
    .await
    .ok();

    // Off stops every RSS fetch (Nyaa, indexers, direct feeds).
    sqlx::query("ALTER TABLE config ADD COLUMN rss_master_enabled INTEGER NOT NULL DEFAULT 1")
        .execute(db)
        .await
        .ok();

    // Stops only Nyaa's RSS; `rss_master_enabled` stops all of it.
    sqlx::query("ALTER TABLE config ADD COLUMN disable_nyaa_rss INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // Log category `qbit` became `download_client` (it covers every
    // client). Rewritten once via `schema_migrations` to spare a per-boot
    // scan of `logs`. Non-fatal: `from_str` still reads "qbit".
    {
        use crate::models::group_source_map::{
            ensure_schema_migrations_table, mark_migration_applied, migration_already_applied,
        };
        const ID: &str = "logs_category_qbit_to_download_client_v1";
        ensure_schema_migrations_table(db).await.ok();
        if !migration_already_applied(db, ID).await.unwrap_or(false) {
            // UPDATE and marker in one transaction.
            if let Ok(mut tx) = db.begin().await {
                let upd = sqlx::query(
                    "UPDATE logs SET category = 'download_client' WHERE category = 'qbit'",
                )
                .execute(&mut *tx)
                .await;
                if upd.is_ok() {
                    let _ = mark_migration_applied(&mut tx, ID).await;
                    let _ = tx.commit().await;
                }
            }
        }
    }

    // A grab from the Search page adds the matched series to the library
    // when it isn't there.
    sqlx::query("ALTER TABLE config ADD COLUMN manual_search_auto_add INTEGER NOT NULL DEFAULT 1")
        .execute(db)
        .await
        .ok();

    // Notification providers. `kind` picks the implementation (webhook,
    // discord, script); `config_json` is that kind's settings. Per-event
    // switches live in `notification_settings`.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS notification_providers (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            kind TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            config_json TEXT NOT NULL DEFAULT '{}',
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
        )",
    )
    .execute(db)
    .await
    .ok();

    // Per (provider, event) switch. `event_kind` is the event's serde name
    // ("Grabbed", "Imported", ...). A missing row means off; the defaults
    // are seeded when a provider is created.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS notification_settings (
            provider_id INTEGER NOT NULL REFERENCES notification_providers(id) ON DELETE CASCADE,
            event_kind  TEXT    NOT NULL,
            enabled     INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (provider_id, event_kind)
        )",
    )
    .execute(db)
    .await
    .ok();

    // Scoped API keys. `key` is plaintext, like every other integration
    // key in this database: encrypting only this one would protect
    // nothing. `scopes` is a JSON array (`models::api_key::ALL_SCOPES`).
    // `last_used_at` is best-effort.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS api_keys (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            key TEXT NOT NULL DEFAULT '' UNIQUE,
            scopes TEXT NOT NULL DEFAULT '[]',
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            last_used_at INTEGER,
            enabled INTEGER NOT NULL DEFAULT 1
        )
        "#,
    )
    .execute(db)
    .await?;

    // Rows from an earlier hashed schema get an empty key, which never
    // authenticates.
    sqlx::query("ALTER TABLE api_keys ADD COLUMN key TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // Redundant with the UNIQUE's index; kept in case UNIQUE is dropped.
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_api_keys_key ON api_keys (key)")
        .execute(db)
        .await
        .ok();

    // AniList airing schedules, stamped by the 12 h `airing_refresh` task
    // so the calendar is a local range scan, never an AniList request
    // (as Sonarr serves its calendar from `Episode.AirDateUtc`).
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS episode_airings (
            series_id        INTEGER NOT NULL REFERENCES series(id) ON DELETE CASCADE,
            episode          INTEGER NOT NULL,
            airing_at        INTEGER NOT NULL,
            duration_minutes INTEGER NOT NULL DEFAULT 24,
            refreshed_at     INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            PRIMARY KEY (series_id, episode)
        )",
    )
    .execute(db)
    .await
    .ok();
    // The calendar's `airing_at` range scan.
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_episode_airings_at ON episode_airings (airing_at)")
        .execute(db)
        .await
        .ok();

    // Recycle bin. Empty path: deletes are permanent. Age 0: never purged.
    sqlx::query("ALTER TABLE config ADD COLUMN recycle_bin_path TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE config ADD COLUMN recycle_bin_age_days INTEGER NOT NULL DEFAULT 14")
        .execute(db)
        .await
        .ok();

    // Naming templates. Built with format! so the column default can't
    // drift from the constant.
    for (column, default) in [
        (
            "series_folder_format",
            crate::services::naming::DEFAULT_SERIES_FOLDER_FORMAT,
        ),
        (
            "season_folder_format",
            crate::services::naming::DEFAULT_SEASON_FOLDER_FORMAT,
        ),
        (
            "episode_file_format",
            crate::services::naming::DEFAULT_EPISODE_FILE_FORMAT,
        ),
    ] {
        // A default containing an apostrophe would otherwise break
        // the statement, and `.ok()` would hide that until every
        // `get_config` SELECT failed on the missing column.
        let default = default.replace('\'', "''");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE config ADD COLUMN {column} TEXT NOT NULL DEFAULT '{default}'"
        )))
        .execute(db)
        .await
        .ok();
    }

    // Scheduled backups, off by default: users with their own backup of
    // the data dir shouldn't get a second copy.
    for sql in [
        "ALTER TABLE config ADD COLUMN backup_schedule TEXT NOT NULL DEFAULT 'disabled'",
        "ALTER TABLE config ADD COLUMN backup_directory TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE config ADD COLUMN backup_retention_count INTEGER NOT NULL DEFAULT 7",
        "ALTER TABLE config ADD COLUMN backup_include_artwork INTEGER NOT NULL DEFAULT 0",
    ] {
        sqlx::query(sql).execute(db).await.ok();
    }

    // AniList `isAdult`, stamped by the metadata refresh. Nyaa keeps adult
    // releases on sukebei, which Ryokan doesn't search, so the flag mostly
    // explains an empty auto-search.
    sqlx::query("ALTER TABLE series ADD COLUMN is_adult INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();

    // How each grab's title match was made, so a misgrab can be traced
    // from the history.
    for sql in [
        "ALTER TABLE episode_grab_history ADD COLUMN match_kind TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE episode_grab_history ADD COLUMN match_phase TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE episode_grab_history ADD COLUMN matched_alias TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE episode_grab_history ADD COLUMN match_ratio REAL NOT NULL DEFAULT 0",
        // A file Library Import filed under the match a person picked.
        "ALTER TABLE episode_grab_history ADD COLUMN picked_by_hand INTEGER NOT NULL DEFAULT 0",
        // `episode_tags::FileRecord::written_by`. Rows that are there already
        // stay empty: nothing says who wrote them.
        "ALTER TABLE episode_grab_history ADD COLUMN written_by TEXT NOT NULL DEFAULT ''",
    ] {
        sqlx::query(sql).execute(db).await.ok();
    }

    // Misgrab guardrails. `verification` is NULL until the file list is
    // checked (verified / misgrab / whitelisted / unverifiable).
    // `misgrab_action` is what the sweep did (removed / removed_no_delete /
    // flagged). `failure_reason` tells a misgrab from a client error on
    // the blocklist. `source_url` lets Restore re-add a removed grab.
    for sql in [
        "ALTER TABLE grabbed_torrents ADD COLUMN verification TEXT",
        "ALTER TABLE grabbed_torrents ADD COLUMN verified_at TEXT",
        "ALTER TABLE grabbed_torrents ADD COLUMN verification_detail TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE grabbed_torrents ADD COLUMN failure_reason TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE grabbed_torrents ADD COLUMN misgrab_action TEXT",
        "ALTER TABLE grabbed_torrents ADD COLUMN reviewed_at TEXT",
        "ALTER TABLE grabbed_torrents ADD COLUMN source_url TEXT NOT NULL DEFAULT ''",
        "CREATE INDEX IF NOT EXISTS idx_grabbed_torrents_verification ON grabbed_torrents (verification) WHERE verification IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_grabbed_torrents_name ON grabbed_torrents (torrent_name)",
        "CREATE INDEX IF NOT EXISTS idx_grabbed_torrents_failed_name ON grabbed_torrents (series_id, torrent_name) WHERE state = 'failed'",
        "ALTER TABLE config ADD COLUMN misgrab_auto_remove INTEGER NOT NULL DEFAULT 1",
    ] {
        sqlx::query(sql).execute(db).await.ok();
    }

    // `client_name`: what the download client lists a usenet job as, to
    // know it by when it runs again under a new id.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN client_name TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // `usenet_post`: which post of its release a usenet grab took (JSON,
    // `grabbed_torrents::UsenetPost`).
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN usenet_post TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    // `whole_by`: when the grab's download would be whole, from its last
    // look in the client (`grabbed_torrents::set_whole_by`). NULL: no list
    // had it yet.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN whole_by INTEGER")
        .execute(db)
        .await
        .ok();

    // Every start: a release blocklisted only while its replacement was
    // searched for, when a restart cut that search.
    crate::models::grabbed_torrents::unblock_not_fetched(db, None)
        .await
        .ok();

    // `completed_seen_at`: the first tick that saw the client report the
    // grab complete, so the stall timer measures the stuck time, not the
    // download. `import_stall_hours` is the limit; 0 turns it off.
    for sql in [
        "ALTER TABLE grabbed_torrents ADD COLUMN completed_seen_at TEXT",
        "ALTER TABLE config ADD COLUMN import_stall_hours INTEGER NOT NULL DEFAULT 24",
    ] {
        sqlx::query(sql).execute(db).await.ok();

        // Turns the built-in Nyaa search off everywhere (auto and
        // interactive search, the SeaDex seed, Nyaa RSS).
        sqlx::query("ALTER TABLE config ADD COLUMN nyaa_enabled INTEGER NOT NULL DEFAULT 1")
            .execute(db)
            .await
            .ok();
    }

    // Which server `jellyfin_url` / `jellyfin_api_key` point at
    // (`jellyfin`, `emby`, `plex`).
    sqlx::query("ALTER TABLE config ADD COLUMN media_server_kind TEXT NOT NULL DEFAULT 'jellyfin'")
        .execute(db)
        .await
        .ok();

    {
        // Sonarr's upgrade policy (propers, repacks, fansub `v2`; upgrade
        // until a Custom Format score), with Sonarr's defaults.
        sqlx::query(
            "ALTER TABLE config ADD COLUMN proper_policy TEXT NOT NULL DEFAULT 'prefer_and_upgrade'",
        )
        .execute(db)
        .await
        .ok();
        sqlx::query(
            "ALTER TABLE config ADD COLUMN custom_format_cutoff_score INTEGER NOT NULL DEFAULT 0",
        )
        .execute(db)
        .await
        .ok();
        sqlx::query(
            "ALTER TABLE config ADD COLUMN custom_format_upgrade_increment INTEGER NOT NULL DEFAULT 1",
        )
        .execute(db)
        .await
        .ok();
        // Sonarr's "Redownload failed": search again when the download
        // client reports a grab as failed. Default on, like Sonarr.
        sqlx::query(
            "ALTER TABLE config ADD COLUMN auto_redownload_failed INTEGER NOT NULL DEFAULT 1",
        )
        .execute(db)
        .await
        .ok();
        // Sonarr's "Import Extra Files": subtitles next to the video.
        // Off by default, like Sonarr.
        sqlx::query("ALTER TABLE config ADD COLUMN import_extra_files INTEGER NOT NULL DEFAULT 0")
            .execute(db)
            .await
            .ok();
        sqlx::query(
            "ALTER TABLE config ADD COLUMN extra_file_extensions TEXT NOT NULL DEFAULT 'srt,ass'",
        )
        .execute(db)
        .await
        .ok();
    }

    {
        // Set once `series::update_cumulative_prior_episodes` has written
        // the offset, so `{episode.absolute}` renders nothing, not a wrong
        // number, while the prequel chain is unknown.
        sqlx::query(
            "ALTER TABLE series ADD COLUMN cumulative_offset_known INTEGER NOT NULL DEFAULT 0",
        )
        .execute(db)
        .await
        .ok();
    }

    // Sessions are stored as the cookie's SHA-256. Older rows hold raw
    // tokens that match nothing: clear them once (everyone signs in again).
    {
        use crate::models::group_source_map::{
            ensure_schema_migrations_table, mark_migration_applied, migration_already_applied,
        };
        const ID: &str = "sessions_hashed_v1";
        ensure_schema_migrations_table(db).await.ok();
        if !migration_already_applied(db, ID).await.unwrap_or(false)
            && let Ok(mut tx) = db.begin().await
            && sqlx::query("DELETE FROM sessions")
                .execute(&mut *tx)
                .await
                .is_ok()
        {
            let _ = mark_migration_applied(&mut tx, ID).await;
            let _ = tx.commit().await;
        }
    }

    // The TVDB show and season Seerr asked for through the Sonarr shim,
    // reported back as `tvdbId` (Seerr matches series by it). NULL: the
    // anibridge mappings.
    sqlx::query("ALTER TABLE series ADD COLUMN tvdb_id INTEGER")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE series ADD COLUMN tvdb_season INTEGER")
        .execute(db)
        .await
        .ok();

    // Watch-list sync exclusions (Sonarr's import-list exclusions): a
    // series removed with "keep it off my watch-list sync" is not added
    // again by the AniList / MAL sync until the row is deleted.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS external_sync_exclusions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            anilist_id INTEGER,
            mal_id INTEGER,
            title TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_exclusions_anilist \
         ON external_sync_exclusions(anilist_id) WHERE anilist_id IS NOT NULL",
    )
    .execute(db)
    .await?;
    // One MAL-only exclusion per MAL id. Rows with an AniList id may share
    // a MAL id (AniList splits some MAL entries in two).
    sqlx::query("DROP INDEX IF EXISTS idx_sync_exclusions_mal")
        .execute(db)
        .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_exclusions_mal_only \
         ON external_sync_exclusions(mal_id) WHERE mal_id IS NOT NULL AND anilist_id IS NULL",
    )
    .execute(db)
    .await?;

    // Folders Library Import has scanned, one row per path, for one-click
    // rescans.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS import_folders (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL UNIQUE,
            follow_symlinks INTEGER NOT NULL DEFAULT 0,
            include_hidden INTEGER NOT NULL DEFAULT 0,
            last_scanned_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;

    // Sonarr's per-client "Remove Completed". `client_removed_at` is
    // stamped once an imported grab is removed from (or found gone in) its
    // client, so the finished-seed sweep stops looking at it.
    for sql in [
        "ALTER TABLE download_clients ADD COLUMN remove_completed INTEGER NOT NULL DEFAULT 1",
        // Sonarr's "Remove Failed Downloads": delete a download the client
        // reports failed, files included, before the re-search.
        "ALTER TABLE download_clients ADD COLUMN remove_failed INTEGER NOT NULL DEFAULT 1",
        // SABnzbd: delete a misgrab's finished job, files included.
        "ALTER TABLE download_clients ADD COLUMN remove_misgrabs INTEGER NOT NULL DEFAULT 1",
        // The daemon of Deluge's Connection Manager this client uses.
        "ALTER TABLE download_clients ADD COLUMN deluge_daemon TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE grabbed_torrents ADD COLUMN client_removed_at TEXT",
        // The file-operation mode a grab was imported under, so the
        // sweep's move-mode rule never applies to a row imported by
        // hardlink because the mode was switched later.
        "ALTER TABLE grabbed_torrents ADD COLUMN import_mode TEXT",
        // Where `cumulative_prior_episodes` came from (`rule`, `split`,
        // `walk`; empty until a refresh writes it) and the user's numbering
        // choice (empty = automatic, `anilist`, `absolute`). See
        // `services::numbering`.
        "ALTER TABLE series ADD COLUMN cumulative_offset_source TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE series ADD COLUMN episode_numbering TEXT NOT NULL DEFAULT ''",
        // The TVDB season the entry starts part-way into, and how many of
        // its episodes come before the entry (NULL: as many as
        // `cumulative_prior_episodes`). Its tags (`S06E07`) count on.
        "ALTER TABLE series ADD COLUMN cumulative_offset_season INTEGER",
        "ALTER TABLE series ADD COLUMN cumulative_offset_season_prior INTEGER",
        // Monitor rows a mode wrote without knowing enough, decided again
        // later (`monitoring::settle_provisional`): why, as bits
        // (`monitoring::AIRED_UNKNOWN`, `SEASON_UNKNOWN`).
        "ALTER TABLE episode_monitor_state ADD COLUMN provisional INTEGER NOT NULL DEFAULT 0",
        // Under Future Episodes, how many episodes had aired when the
        // mode was applied (`monitoring::future_after`). NULL: not known.
        "ALTER TABLE series ADD COLUMN future_after INTEGER",
        // Not 0 while the background work of an add is not done
        // (`series::Hydration`).
        "ALTER TABLE series ADD COLUMN hydration_pending INTEGER NOT NULL DEFAULT 0",
    ] {
        sqlx::query(sql).execute(db).await.ok();
    }

    // A MAL id is not a series identity: AniList splits some MAL entries
    // in several (Steel Ball Run's 1st STAGE and 2nd - 3rd STAGE are both
    // MAL 61469), and a UNIQUE `mal_id` folds the second into the first.
    // Drop the index and the column constraint (a table rebuild).
    sqlx::query("DROP INDEX IF EXISTS idx_series_mal_id")
        .execute(db)
        .await?;
    drop_series_mal_id_unique(db).await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_series_mal_id_lookup ON series (mal_id) WHERE mal_id IS NOT NULL",
    )
    .execute(db)
    .await?;

    // Titles of a MAL entry AniList split in several. Release groups name
    // the MAL entry, so RSS matches the parts by these too.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS mal_entry_titles (
            mal_id INTEGER PRIMARY KEY,
            titles_json TEXT NOT NULL,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;

    // Release group filter. `strict_preferred_groups` makes the Preferred
    // Group list a filter for every automatic grab. `series.only_groups`
    // replaces it for one series.
    sqlx::query("ALTER TABLE config ADD COLUMN strict_preferred_groups INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    sqlx::query("ALTER TABLE series ADD COLUMN only_groups TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();
    // The search an add has not begun yet (`series::OwedSearch`).
    sqlx::query("ALTER TABLE series ADD COLUMN owed_search INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    // When the upgrade search last started on a series (unix seconds;
    // NULL = never). Its pass starts with the least recently checked.
    sqlx::query("ALTER TABLE series ADD COLUMN upgrade_checked_at INTEGER")
        .execute(db)
        .await
        .ok();
    // The Search page's order when the URL names none: a
    // `handlers::search::SearchSort` slug.
    sqlx::query("ALTER TABLE config ADD COLUMN search_default_sort TEXT NOT NULL DEFAULT 'score'")
        .execute(db)
        .await
        .ok();
    // Whose season numbers Seerr sends (`anibridge::SeasonNumbers`).
    sqlx::query("ALTER TABLE config ADD COLUMN sonarr_season_numbers TEXT NOT NULL DEFAULT 'tmdb'")
        .execute(db)
        .await
        .ok();
    // The series' monitor rows are a season request's and cover part of
    // it (`monitoring::apply_season_request`).
    sqlx::query("ALTER TABLE series ADD COLUMN monitored_by_part INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    // A `services::theme` id: a built-in theme or a file in the data
    // folder's `themes/`.
    sqlx::query("ALTER TABLE config ADD COLUMN theme TEXT NOT NULL DEFAULT 'default'")
        .execute(db)
        .await
        .ok();
    // The Nyaa card's "Skip Japanese, Chinese and Korean titles in
    // automatic searches" (`auto_search::native_script_query`).
    sqlx::query(
        "ALTER TABLE config ADD COLUMN skip_native_script_queries INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();
    // The Media Server card's "Write NFO files" (for Plex, `.plexmatch`).
    // On by default: Ryokan always wrote them.
    sqlx::query("ALTER TABLE config ADD COLUMN write_nfo_files INTEGER NOT NULL DEFAULT 1")
        .execute(db)
        .await
        .ok();
    // Who chose the release (`grabbed_torrents::ChosenBy`). 1 is Ryokan
    // itself: such a grab replaces a file only when it is an upgrade over
    // it. 0 is a person's pick. 2 and 3 are ones a search made for a
    // person, for one episode or for the missing ones in a pack.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN automatic INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    // The upgrade settings an automatic grab was chosen under
    // (`source::upgrade_settings_fingerprint`). NULL is not known: an
    // older row, a person's pick, or one found for a single episode.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN upgrade_settings TEXT")
        .execute(db)
        .await
        .ok();
    // The best resolution the files had of an upgrade the import refused
    // (`grabbed_torrents::upgrades_that_fell_short`). NULL for every other
    // grab, and when no file's could be read.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN measured_resolution TEXT")
        .execute(db)
        .await
        .ok();
    // Set when a pack's grab passes to a sibling because its series is
    // being removed (`grabbed_torrents::hand_shared_grabs_to_siblings`).
    // Only routed files import: the rest belonged to the removed series and
    // would otherwise fall to the grab's series, now the sibling.
    sqlx::query(
        "ALTER TABLE grabbed_torrents ADD COLUMN routed_files_only INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();
    // The client did not have the pack's file list when it was grabbed,
    // so it is still to be narrowed to the series' files
    // (`services::grab_narrowing`).
    sqlx::query(
        "ALTER TABLE grabbed_torrents ADD COLUMN narrowing_owed INTEGER NOT NULL DEFAULT 0",
    )
    .execute(db)
    .await
    .ok();
    // When the grab's client entry was deleted. The user may be adding it
    // again (`grabbed_torrents::may_get_its_client_back`).
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN client_deleted_at TEXT")
        .execute(db)
        .await
        .ok();
    // The folder last taken for the library (`services::library_root`).
    for column in [
        "library_root_path TEXT NOT NULL DEFAULT ''",
        "library_root_inode INTEGER NOT NULL DEFAULT 0",
        "library_root_entries INTEGER NOT NULL DEFAULT 0",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE config ADD COLUMN {column}"
        )))
        .execute(db)
        .await
        .ok();
    }
    // A person chose among the pack's files in the picker
    // (`grabbed_torrents::mark_files_picked`).
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN files_picked INTEGER NOT NULL DEFAULT 0")
        .execute(db)
        .await
        .ok();
    // The files ticked in the picker, as a JSON list of the client's
    // indices, and when the client was last told them
    // (`grabbed_torrents::set_picked_files`). An empty list: a person has
    // unticked them all in the client since (`drop_pick`).
    for column in ["picked_files TEXT", "picked_sent_at TEXT"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE grabbed_torrents ADD COLUMN {column}"
        )))
        .execute(db)
        .await
        .ok();
    }
    // The files of the download that are this grab's, as a JSON list of the
    // client's indices, when an earlier grab of the torrent took others
    // (`services::grab_narrowing`). NULL: every wanted file.
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN own_files TEXT")
        .execute(db)
        .await
        .ok();
    // The day the release was posted (`YYYY-MM-DD`), where the grab knew it
    // (`grabbed_torrents::set_posted`).
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN posted TEXT")
        .execute(db)
        .await
        .ok();

    // When the client last listed the download under Ryokan's category or
    // label (`grabbed_torrents::label_seen`). NULL: not since the grab.
    // Empty: it was taken off there (`label_taken_off`).
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN label_seen_at TEXT")
        .execute(db)
        .await
        .ok();
    // When the import pass that found the download failed in its client
    // began (`grabbed_torrents::stamp_failed_in`).
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN failed_in_pass TEXT")
        .execute(db)
        .await
        .ok();
    // What the library had taken of a download when it would take no more
    // (`grabbed_torrents::FiledInPart`).
    sqlx::query("ALTER TABLE grabbed_torrents ADD COLUMN filed_in_part TEXT")
        .execute(db)
        .await
        .ok();
    // RSS used to refuse every group off a non-empty Preferred Group list.
    // Turn the switch on once where there is a list, so RSS keeps
    // filtering.
    {
        use crate::models::group_source_map::{
            ensure_schema_migrations_table, mark_migration_applied, migration_already_applied,
        };
        const ID: &str = "strict_preferred_groups_v1";
        ensure_schema_migrations_table(db).await.ok();
        if !migration_already_applied(db, ID).await.unwrap_or(false)
            && let Ok(mut tx) = db.begin().await
            && sqlx::query(
                "UPDATE config SET strict_preferred_groups = 1 WHERE TRIM(preferred_groups) != ''",
            )
            .execute(&mut *tx)
            .await
            .is_ok()
        {
            let _ = mark_migration_applied(&mut tx, ID).await;
            let _ = tx.commit().await;
        }
    }

    // The tag row a grab replaced, kept so a grab that ends without
    // importing can put it back (`episode_tags::restore_displaced_tags`).
    sqlx::query("ALTER TABLE episode_quality_tags ADD COLUMN displaced_tag TEXT")
        .execute(db)
        .await
        .ok();
    // Rows earlier versions left wrong when a grab ended. A failure
    // here is retried on the next start.
    crate::models::episode_tags::repair_tags_of_ended_grabs(db)
        .await
        .ok();
    crate::models::episode_tags::restore_overwritten_file_tags(db)
        .await
        .ok();
    crate::models::episode_tags::repair_tags_with_no_grab(db)
        .await
        .ok();

    Ok(())
}

/// `mal_id INTEGER UNIQUE` in a stored `series` definition (older
/// installs carry it from the original `CREATE TABLE`).
static SERIES_MAL_UNIQUE: LazyLock<regex_lite::Regex> =
    LazyLock::new(|| regex_lite::Regex::new(r"(?i)\bmal_id\s+INTEGER\s+UNIQUE\b").unwrap());

/// The table name in a stored `CREATE TABLE series (` statement, in any
/// of the quoting styles SQLite keeps verbatim.
static SERIES_CREATE_HEAD: LazyLock<regex_lite::Regex> = LazyLock::new(|| {
    regex_lite::Regex::new(
        r#"(?i)^\s*CREATE\s+TABLE\s+(?:"series"|`series`|\[series\]|series)\s*\("#,
    )
    .unwrap()
});

/// Rebuild `series` without the column-level UNIQUE on `mal_id` (SQLite
/// can't drop a column constraint in place). Self-guarding: a definition
/// without it is left alone. The new table is the stored definition with
/// only that word removed, so every column survives as it was. Indexes,
/// triggers and the AUTOINCREMENT high-water mark carry over, so a deleted
/// series' id is never handed out again.
///
/// Foreign keys are off for the swap on one pooled connection: every
/// child of `series(id)` cascades, and `DROP TABLE series` with them on
/// would empty all of them. They go back on before the connection
/// returns to the pool; if that fails the connection is closed instead.
async fn drop_series_mal_id_unique(db: &SqlitePool) -> Result<(), sqlx::Error> {
    let create: Option<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'series'",
    )
    .fetch_optional(db)
    .await?;
    let Some(create) = create else {
        return Ok(());
    };
    if !SERIES_MAL_UNIQUE.is_match(&create) {
        return Ok(());
    }
    if !SERIES_CREATE_HEAD.is_match(&create) {
        tracing::warn!(
            target: "ryokan::migrations",
            "series table definition not recognized; mal_id stays UNIQUE"
        );
        return Ok(());
    }
    let rebuilt = SERIES_MAL_UNIQUE.replace(&create, "mal_id INTEGER");
    let rebuilt = SERIES_CREATE_HEAD
        .replace(&rebuilt, "CREATE TABLE series_rebuild_292 (")
        .into_owned();
    let extras: Vec<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master \
         WHERE tbl_name = 'series' AND type IN ('index', 'trigger') AND sql IS NOT NULL",
    )
    .fetch_all(db)
    .await?;
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('series')")
        .fetch_all(db)
        .await?;
    let columns = columns
        .iter()
        .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");

    let mut conn = db.acquire().await?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await?;
    let result = rebuild_series_table(&mut conn, rebuilt, &columns, &extras).await;
    if sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .is_err()
    {
        conn.close_on_drop();
    }
    result
}

async fn rebuild_series_table(
    conn: &mut sqlx::SqliteConnection,
    create: String,
    columns: &str,
    extras: &[String],
) -> Result<(), sqlx::Error> {
    use sqlx::Connection;
    let mut tx = conn.begin().await?;
    let seq: Option<i64> =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'series'")
            .fetch_optional(&mut *tx)
            .await?;
    sqlx::query(sqlx::AssertSqlSafe(create))
        .execute(&mut *tx)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO series_rebuild_292 ({columns}) SELECT {columns} FROM series"
    )))
    .execute(&mut *tx)
    .await?;
    sqlx::query("DROP TABLE series").execute(&mut *tx).await?;
    sqlx::query("ALTER TABLE series_rebuild_292 RENAME TO series")
        .execute(&mut *tx)
        .await?;
    for sql in extras {
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .execute(&mut *tx)
            .await?;
    }
    if let Some(seq) = seq {
        let updated =
            sqlx::query("UPDATE sqlite_sequence SET seq = MAX(seq, ?) WHERE name = 'series'")
                .bind(seq)
                .execute(&mut *tx)
                .await?;
        if updated.rows_affected() == 0 {
            sqlx::query("INSERT INTO sqlite_sequence (name, seq) VALUES ('series', ?)")
                .bind(seq)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await
}

#[cfg(test)]
mod tests;
