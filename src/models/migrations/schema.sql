-- The database a new install has, as `migrate` makes it from nothing.
-- Written by a test, for the other tests to load (`test_support::load_schema`)
-- and for reading: the tables in one place, where `mod.rs` has the steps.
-- After a change to the migrations:
--   RYOKAN_WRITE_SCHEMA=1 cargo t schema_file

CREATE TABLE users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            username TEXT NOT NULL UNIQUE,
            password_hash TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

CREATE TABLE sessions (
            token TEXT PRIMARY KEY,
            user_id INTEGER NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (user_id) REFERENCES users(id)
        );

CREATE TABLE login_devices (
            token_hash TEXT PRIMARY KEY,
            user_id INTEGER NOT NULL,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            last_used_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
        );

CREATE TABLE config (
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
        , tmdb_api_key TEXT NOT NULL DEFAULT '', plex_mappings_enabled INTEGER NOT NULL DEFAULT 0, plex_mappings_auto_refresh INTEGER NOT NULL DEFAULT 0, post_processing_enabled INTEGER NOT NULL DEFAULT 0, post_processing_mode TEXT NOT NULL DEFAULT 'hardlink', qbit_download_path TEXT NOT NULL DEFAULT '', auto_grab_on_add INTEGER NOT NULL DEFAULT 1, search_on_monitoring_change INTEGER NOT NULL DEFAULT 0, prefer_subs INTEGER NOT NULL DEFAULT 1, allow_non_english INTEGER NOT NULL DEFAULT 0, sonarr_enabled INTEGER NOT NULL DEFAULT 0, sonarr_api_key TEXT NOT NULL DEFAULT '', radarr_enabled INTEGER NOT NULL DEFAULT 0, radarr_api_key TEXT NOT NULL DEFAULT '', upgrade_search_enabled INTEGER NOT NULL DEFAULT 0, active_client TEXT NOT NULL DEFAULT 'qbittorrent', deluge_url TEXT NOT NULL DEFAULT '', deluge_password TEXT NOT NULL DEFAULT '', deluge_label TEXT NOT NULL DEFAULT 'ryokan', deluge_download_path TEXT NOT NULL DEFAULT '', transmission_url TEXT NOT NULL DEFAULT '', transmission_user TEXT NOT NULL DEFAULT '', transmission_password TEXT NOT NULL DEFAULT '', transmission_label TEXT NOT NULL DEFAULT 'ryokan', transmission_download_path TEXT NOT NULL DEFAULT '', rtorrent_url TEXT NOT NULL DEFAULT '', rtorrent_user TEXT NOT NULL DEFAULT '', rtorrent_password TEXT NOT NULL DEFAULT '', rtorrent_label TEXT NOT NULL DEFAULT 'ryokan', rtorrent_download_path TEXT NOT NULL DEFAULT '', remote_path_remote TEXT NOT NULL DEFAULT '', remote_path_local TEXT NOT NULL DEFAULT '', custom_format_minimum_score INTEGER NOT NULL DEFAULT -2147483648, seadex_enabled INTEGER NOT NULL DEFAULT 0, preferred_source TEXT NOT NULL DEFAULT '', cutoff_source TEXT NOT NULL DEFAULT '', cutoff_resolution TEXT NOT NULL DEFAULT '', default_custom_query_tokens TEXT NOT NULL DEFAULT '', default_restrict_to_uploader TEXT NOT NULL DEFAULT '', grab_preview_mode TEXT NOT NULL DEFAULT 'batches_only', external_sync_interval_minutes INTEGER NOT NULL DEFAULT 30, autobrr_api_key TEXT NOT NULL DEFAULT '', nyaa_download_client_id INTEGER, rss_master_enabled INTEGER NOT NULL DEFAULT 1, disable_nyaa_rss INTEGER NOT NULL DEFAULT 0, manual_search_auto_add INTEGER NOT NULL DEFAULT 1, recycle_bin_path TEXT NOT NULL DEFAULT '', recycle_bin_age_days INTEGER NOT NULL DEFAULT 14, series_folder_format TEXT NOT NULL DEFAULT '{series.title}', season_folder_format TEXT NOT NULL DEFAULT 'Season {season.number:00}', episode_file_format TEXT NOT NULL DEFAULT '{series.title} - S{season.number:00}E{episode.number:00} - {episode.title}{ext}', backup_schedule TEXT NOT NULL DEFAULT 'disabled', backup_directory TEXT NOT NULL DEFAULT '', backup_retention_count INTEGER NOT NULL DEFAULT 7, backup_include_artwork INTEGER NOT NULL DEFAULT 0, misgrab_auto_remove INTEGER NOT NULL DEFAULT 1, nyaa_enabled INTEGER NOT NULL DEFAULT 1, import_stall_hours INTEGER NOT NULL DEFAULT 24, media_server_kind TEXT NOT NULL DEFAULT 'jellyfin', proper_policy TEXT NOT NULL DEFAULT 'prefer_and_upgrade', custom_format_cutoff_score INTEGER NOT NULL DEFAULT 0, custom_format_upgrade_increment INTEGER NOT NULL DEFAULT 1, auto_redownload_failed INTEGER NOT NULL DEFAULT 1, import_extra_files INTEGER NOT NULL DEFAULT 0, extra_file_extensions TEXT NOT NULL DEFAULT 'srt,ass', strict_preferred_groups INTEGER NOT NULL DEFAULT 0, search_default_sort TEXT NOT NULL DEFAULT 'score', sonarr_season_numbers TEXT NOT NULL DEFAULT 'tmdb', theme TEXT NOT NULL DEFAULT 'default', skip_native_script_queries INTEGER NOT NULL DEFAULT 0, write_nfo_files INTEGER NOT NULL DEFAULT 1, library_root_path TEXT NOT NULL DEFAULT '', library_root_inode INTEGER NOT NULL DEFAULT 0, library_root_entries INTEGER NOT NULL DEFAULT 0);

CREATE TABLE series (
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
        , monitor_mode TEXT NOT NULL DEFAULT 'future', tmdb_id INTEGER, synced_from_external_account_id INTEGER REFERENCES external_accounts(id) ON DELETE SET NULL, monitor_mode_manual_override INTEGER NOT NULL DEFAULT 0, user_score REAL, season_year INTEGER, end_year INTEGER, allow_upgrades INTEGER NOT NULL DEFAULT 1, allow_pt_upgrades INTEGER NOT NULL DEFAULT 0, custom_query_tokens TEXT NOT NULL DEFAULT '', alternate_titles TEXT NOT NULL DEFAULT '', restrict_to_uploader TEXT NOT NULL DEFAULT '', cumulative_prior_episodes INTEGER NOT NULL DEFAULT 0, is_adult INTEGER NOT NULL DEFAULT 0, cumulative_offset_known INTEGER NOT NULL DEFAULT 0, tvdb_id INTEGER, tvdb_season INTEGER, cumulative_offset_source TEXT NOT NULL DEFAULT '', episode_numbering TEXT NOT NULL DEFAULT '', cumulative_offset_season INTEGER, cumulative_offset_season_prior INTEGER, future_after INTEGER, hydration_pending INTEGER NOT NULL DEFAULT 0, only_groups TEXT NOT NULL DEFAULT '', owed_search INTEGER NOT NULL DEFAULT 0, upgrade_checked_at INTEGER, monitored_by_part INTEGER NOT NULL DEFAULT 0);

CREATE TABLE episode_cache (
            mal_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            aired TEXT NOT NULL DEFAULT '',
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (mal_id, episode_number)
        );

CREATE TABLE kitsu_episode_cache (
            kitsu_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            aired TEXT NOT NULL DEFAULT '',
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (kitsu_id, episode_number)
        );

CREATE TABLE episode_monitor_state (
            series_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            monitored INTEGER NOT NULL DEFAULT 0,
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP, provisional INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (series_id, episode_number),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE TABLE rss_runs (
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
        );

CREATE TABLE rss_seen (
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
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP, source_id INTEGER,
            FOREIGN KEY (series_id) REFERENCES series(id)
        );

CREATE TABLE series_relations_cache (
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
        );

CREATE TABLE series_episode_metadata (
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
        );

CREATE TABLE provider_metadata_cache (
            provider_id INTEGER PRIMARY KEY,
            mal_id INTEGER,
            detail_json TEXT NOT NULL,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

CREATE INDEX idx_provider_metadata_cache_cached_at ON provider_metadata_cache (cached_at);

CREATE TABLE provider_relations_cache (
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
        );

CREATE INDEX idx_provider_relations_cache_cached_at ON provider_relations_cache (cached_at);

CREATE INDEX idx_provider_relations_cache_related ON provider_relations_cache (related_provider_id);

CREATE TABLE provider_episode_metadata (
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
        );

CREATE TABLE logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
            level TEXT NOT NULL DEFAULT 'info',
            category TEXT NOT NULL DEFAULT 'system',
            message TEXT NOT NULL DEFAULT '',
            detail TEXT NOT NULL DEFAULT ''
        );

CREATE INDEX idx_logs_timestamp ON logs (timestamp DESC);

CREATE INDEX idx_logs_level_cat ON logs (level, category);

CREATE TABLE grabbed_torrents (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            hash TEXT NOT NULL DEFAULT '',
            torrent_name TEXT NOT NULL DEFAULT '',
            series_id INTEGER NOT NULL,
            episode_numbers TEXT NOT NULL DEFAULT '[]',
            state TEXT NOT NULL DEFAULT 'pending',
            grabbed_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            imported_at DATETIME, is_batch INTEGER NOT NULL DEFAULT 0, client_type TEXT NOT NULL DEFAULT 'qbittorrent', replaced_by_grab_id INTEGER, client_content_path TEXT NOT NULL DEFAULT '', indexer_id INTEGER, download_client_id INTEGER, respect_seed_rules INTEGER NOT NULL DEFAULT 0, seed_rules_owed INTEGER NOT NULL DEFAULT 0, imported_source_paths TEXT, verification TEXT, verified_at TEXT, verification_detail TEXT NOT NULL DEFAULT '', failure_reason TEXT NOT NULL DEFAULT '', misgrab_action TEXT, reviewed_at TEXT, source_url TEXT NOT NULL DEFAULT '', client_name TEXT NOT NULL DEFAULT '', usenet_post TEXT NOT NULL DEFAULT '', whole_by INTEGER, completed_seen_at TEXT, client_removed_at TEXT, import_mode TEXT, automatic INTEGER NOT NULL DEFAULT 0, upgrade_settings TEXT, measured_resolution TEXT, routed_files_only INTEGER NOT NULL DEFAULT 0, narrowing_owed INTEGER NOT NULL DEFAULT 0, client_deleted_at TEXT, files_picked INTEGER NOT NULL DEFAULT 0, picked_files TEXT, picked_sent_at TEXT, own_files TEXT, posted TEXT, label_seen_at TEXT, failed_in_pass TEXT, filed_in_part TEXT,
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE INDEX idx_grabbed_torrents_state ON grabbed_torrents (state);

CREATE INDEX idx_grabbed_torrents_series ON grabbed_torrents (series_id, grabbed_at DESC);

CREATE INDEX idx_grabbed_torrents_hash ON grabbed_torrents (hash) WHERE hash != '';

CREATE UNIQUE INDEX idx_grabbed_torrents_hash_active
         ON grabbed_torrents (hash)
         WHERE hash != '' AND state IN ('pending', 'imported');

CREATE TABLE grabbed_torrent_series (
            grab_id INTEGER NOT NULL,
            series_id INTEGER NOT NULL,
            file_indices TEXT NOT NULL DEFAULT '[]',
            episode_numbers TEXT NOT NULL DEFAULT '[]',
            matched_subtitle TEXT NOT NULL DEFAULT '', episode_offset INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (grab_id, series_id),
            FOREIGN KEY (grab_id) REFERENCES grabbed_torrents(id) ON DELETE CASCADE,
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE INDEX idx_grabbed_torrent_series_series ON grabbed_torrent_series (series_id);

CREATE TABLE pending_grabs (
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
        , download_client_id INTEGER);

CREATE INDEX idx_pending_grabs_heartbeat ON pending_grabs (heartbeat_at);

CREATE INDEX idx_pending_grabs_hash ON pending_grabs (info_hash) WHERE info_hash != '';

CREATE TABLE external_accounts (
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
            skip_already_watched INTEGER NOT NULL DEFAULT 0, last_sync_deferred_count INTEGER NOT NULL DEFAULT 0, last_sync_auth_failed INTEGER NOT NULL DEFAULT 0, sync_failed_entries TEXT NOT NULL DEFAULT '',
            -- Exactly one row per provider (AL / MAL are separate
            -- rows even though the one-at-a-time invariant means only
            -- one will exist in practice). Enforces idempotence on
            -- re-link of the same provider.
            UNIQUE (provider)
        );

CREATE TABLE series_custom_lists (
            series_id INTEGER NOT NULL,
            provider TEXT NOT NULL,
            list_name TEXT NOT NULL,
            PRIMARY KEY (series_id, provider, list_name),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE INDEX idx_series_custom_lists_list_name ON series_custom_lists (list_name);

CREATE TABLE series_genres (
            series_id INTEGER NOT NULL,
            genre TEXT NOT NULL,
            PRIMARY KEY (series_id, genre),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE INDEX idx_series_genres_genre ON series_genres (genre);

CREATE TABLE series_metadata_cache (
            series_id INTEGER PRIMARY KEY,
            provider_id INTEGER NOT NULL,
            mal_id INTEGER,
            detail_json TEXT NOT NULL,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE INDEX idx_series_metadata_cache_cached_at ON series_metadata_cache (cached_at DESC);

CREATE TABLE artwork_cache (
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
        );

CREATE INDEX idx_artwork_cache_parent ON artwork_cache (parent_kind, parent_id, image_kind);

CREATE TABLE image_blobs (
            blob_hash TEXT PRIMARY KEY,
            local_path TEXT NOT NULL DEFAULT '',
            content_type TEXT NOT NULL DEFAULT '',
            byte_size INTEGER NOT NULL DEFAULT 0,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

CREATE TABLE image_refs (
            cache_key TEXT PRIMARY KEY,
            parent_kind TEXT NOT NULL DEFAULT '',
            parent_id INTEGER,
            image_kind TEXT NOT NULL DEFAULT '',
            source_url TEXT NOT NULL DEFAULT '',
            blob_hash TEXT NOT NULL,
            last_write INTEGER NOT NULL DEFAULT 0,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP, etag TEXT NOT NULL DEFAULT '', last_modified TEXT NOT NULL DEFAULT '', ask_after INTEGER NOT NULL DEFAULT 0,
            FOREIGN KEY (blob_hash) REFERENCES image_blobs(blob_hash) ON DELETE CASCADE,
            FOREIGN KEY (parent_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE INDEX idx_image_refs_parent ON image_refs (parent_kind, parent_id, image_kind);

CREATE INDEX idx_image_refs_blob_hash ON image_refs (blob_hash);

CREATE TABLE library_artwork (
            series_id INTEGER NOT NULL,
            image_kind TEXT NOT NULL,
            blob_hash TEXT NOT NULL,
            PRIMARY KEY (series_id, image_kind, blob_hash),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE TABLE episode_quality_tags (
            series_id INTEGER NOT NULL,
            episode_number INTEGER NOT NULL,
            quality_tag TEXT NOT NULL DEFAULT '',
            release_title TEXT NOT NULL DEFAULT '',
            release_group TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL DEFAULT 'grabbed',
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP, source TEXT NOT NULL DEFAULT '', resolution TEXT NOT NULL DEFAULT '', is_remux INTEGER NOT NULL DEFAULT 0, classification_confidence REAL NOT NULL DEFAULT 0, needs_review INTEGER NOT NULL DEFAULT 0, manual_override INTEGER NOT NULL DEFAULT 0, is_bdmv INTEGER NOT NULL DEFAULT 0, web_kind TEXT NOT NULL DEFAULT '', classification_evidence TEXT NOT NULL DEFAULT '', classification_attempted_at TEXT, displaced_tag TEXT,
            PRIMARY KEY (series_id, episode_number),
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE TABLE episode_grab_history (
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
            grabbed_at DATETIME DEFAULT CURRENT_TIMESTAMP, match_kind TEXT NOT NULL DEFAULT '', match_phase TEXT NOT NULL DEFAULT '', matched_alias TEXT NOT NULL DEFAULT '', match_ratio REAL NOT NULL DEFAULT 0, picked_by_hand INTEGER NOT NULL DEFAULT 0, written_by TEXT NOT NULL DEFAULT '',
            FOREIGN KEY (series_id) REFERENCES series(id) ON DELETE CASCADE
        );

CREATE INDEX idx_episode_grab_history_series ON episode_grab_history (series_id, episode_number, grabbed_at DESC);

CREATE TABLE group_source_map (
            group_name    TEXT PRIMARY KEY COLLATE NOCASE,
            source        TEXT NOT NULL,
            confidence    REAL NOT NULL,
            is_user_edit  INTEGER NOT NULL DEFAULT 0,
            notes         TEXT NOT NULL DEFAULT '',
            updated_at    DATETIME DEFAULT CURRENT_TIMESTAMP
        , web_kind TEXT NOT NULL DEFAULT '');

CREATE TABLE nyaa_description_cache (
            info_hash   TEXT PRIMARY KEY COLLATE NOCASE,
            description TEXT NOT NULL DEFAULT '',
            cached_at   DATETIME DEFAULT CURRENT_TIMESTAMP
        );

CREATE TABLE media_probe_cache (
            path        TEXT PRIMARY KEY,
            mtime       INTEGER NOT NULL,
            size        INTEGER NOT NULL,
            probe_json  TEXT NOT NULL,
            cached_at   DATETIME DEFAULT CURRENT_TIMESTAMP
        );

CREATE TABLE custom_formats (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            name       TEXT NOT NULL UNIQUE,
            trash_id   TEXT,
            json       TEXT NOT NULL,
            origin     TEXT NOT NULL DEFAULT 'manual',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );

CREATE TABLE custom_format_scores (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            custom_format_id INTEGER NOT NULL REFERENCES custom_formats(id) ON DELETE CASCADE,
            profile_id       INTEGER NOT NULL DEFAULT 1,
            score            INTEGER NOT NULL DEFAULT 0,
            UNIQUE(custom_format_id, profile_id)
        );

CREATE TABLE schema_migrations (
             id TEXT PRIMARY KEY,
             applied_at DATETIME DEFAULT CURRENT_TIMESTAMP
         );

CREATE TABLE scheduled_task_runs (
            task_key TEXT PRIMARY KEY,
            display_name TEXT NOT NULL DEFAULT '',
            schedule_label TEXT NOT NULL DEFAULT '',
            enabled INTEGER NOT NULL DEFAULT 1,
            last_started_at DATETIME,
            last_finished_at DATETIME,
            last_status TEXT NOT NULL DEFAULT 'idle',
            last_detail TEXT NOT NULL DEFAULT '',
            updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

CREATE TABLE seadex_lookup_cache (
            anilist_id INTEGER PRIMARY KEY,
            payload_json TEXT NOT NULL,
            cached_at INTEGER NOT NULL
        );

CREATE TABLE indexers (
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
        , download_client_id INTEGER, rss_enabled INTEGER NOT NULL DEFAULT 0, rss_last_polled_at INTEGER, rss_last_poll_error TEXT NOT NULL DEFAULT '', rss_last_item_count INTEGER NOT NULL DEFAULT 0, categories TEXT NOT NULL DEFAULT '', synced_settings TEXT NOT NULL DEFAULT '', whole_torrents INTEGER NOT NULL DEFAULT 0);

CREATE TABLE download_clients (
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
        , remove_completed INTEGER NOT NULL DEFAULT 1, remove_failed INTEGER NOT NULL DEFAULT 1, remove_misgrabs INTEGER NOT NULL DEFAULT 1, deluge_daemon TEXT NOT NULL DEFAULT '');

CREATE TABLE "direct_rss_feeds" (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            url TEXT NOT NULL UNIQUE,
            enabled INTEGER NOT NULL DEFAULT 1,
            download_client_id INTEGER REFERENCES download_clients(id) ON DELETE SET NULL,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
        , request_timeout_secs INTEGER, detected_protocol TEXT NOT NULL DEFAULT '', last_polled_at INTEGER, last_poll_error TEXT NOT NULL DEFAULT '', last_item_count INTEGER NOT NULL DEFAULT 0);

CREATE INDEX idx_rss_seen_source_key ON rss_seen (source, source_id, item_key);

CREATE TABLE notification_providers (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            kind TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            config_json TEXT NOT NULL DEFAULT '{}',
            created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
        );

CREATE TABLE notification_settings (
            provider_id INTEGER NOT NULL REFERENCES notification_providers(id) ON DELETE CASCADE,
            event_kind  TEXT    NOT NULL,
            enabled     INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (provider_id, event_kind)
        );

CREATE TABLE api_keys (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            key TEXT NOT NULL DEFAULT '' UNIQUE,
            scopes TEXT NOT NULL DEFAULT '[]',
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            last_used_at INTEGER,
            enabled INTEGER NOT NULL DEFAULT 1
        );

CREATE INDEX idx_api_keys_key ON api_keys (key);

CREATE TABLE episode_airings (
            series_id        INTEGER NOT NULL REFERENCES series(id) ON DELETE CASCADE,
            episode          INTEGER NOT NULL,
            airing_at        INTEGER NOT NULL,
            duration_minutes INTEGER NOT NULL DEFAULT 24,
            refreshed_at     INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            PRIMARY KEY (series_id, episode)
        );

CREATE INDEX idx_episode_airings_at ON episode_airings (airing_at);

CREATE INDEX idx_grabbed_torrents_verification ON grabbed_torrents (verification) WHERE verification IS NOT NULL;

CREATE INDEX idx_grabbed_torrents_name ON grabbed_torrents (torrent_name);

CREATE INDEX idx_grabbed_torrents_failed_name ON grabbed_torrents (series_id, torrent_name) WHERE state = 'failed';

CREATE TABLE external_sync_exclusions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            anilist_id INTEGER,
            mal_id INTEGER,
            title TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );

CREATE UNIQUE INDEX idx_sync_exclusions_anilist ON external_sync_exclusions(anilist_id) WHERE anilist_id IS NOT NULL;

CREATE UNIQUE INDEX idx_sync_exclusions_mal_only ON external_sync_exclusions(mal_id) WHERE mal_id IS NOT NULL AND anilist_id IS NULL;

CREATE TABLE import_folders (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL UNIQUE,
            follow_symlinks INTEGER NOT NULL DEFAULT 0,
            include_hidden INTEGER NOT NULL DEFAULT 0,
            last_scanned_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );

CREATE INDEX idx_series_mal_id_lookup ON series (mal_id) WHERE mal_id IS NOT NULL;

CREATE TABLE mal_entry_titles (
            mal_id INTEGER PRIMARY KEY,
            titles_json TEXT NOT NULL,
            cached_at DATETIME DEFAULT CURRENT_TIMESTAMP
        );

INSERT INTO group_source_map (group_name, source, confidence, is_user_edit, notes, web_kind) VALUES
('VCB-Studio', 'BluRay', 0.94999998807907105, 0, 'legacy BD encode specialist', ''),
('Coalgirls', 'BluRay', 0.94999998807907105, 0, 'legacy BD encoder', ''),
('DemiHuman', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 01', ''),
('Flugel', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 01', ''),
('Moxie', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 01', ''),
('NAN0', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Aergia', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('FateSucks', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('hchcsen', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('hydes', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('JOHNTiTOR', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('JySzE', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('koala', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('Kulot', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('Lulu', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('Meakes', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('Orphan', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('PMR', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('WAP', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('YURI', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 02', ''),
('ARC', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('BBT-RMX', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('cappybara', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('ChucksMux', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('CRUCiBLE', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('CUNNY', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Cunnysseur', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Doc', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('fig', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Headpatter', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Inka-Subs', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('LaCroiX', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Legion', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Mehul', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Mysteria', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Netaro', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Noiy', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('npz', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('NTRX', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('P9', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('RaiN', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('RMX', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('RUDY', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Sekkon', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('Serendipity', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('SubsMix', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('uba', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 03', ''),
('ABdex', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Afro', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('aRMX', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('BiRJU', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('BKC', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('CBT', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Chimera', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('derp', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('DIY', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('EXP', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('grimf', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('IK', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Iznjie_Biznjie', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Kaleido-subs', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Kametsu', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Kawatare', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('KH', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('LazyRemux', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Metal', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('MK', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('neko-kBaraka', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('OZR', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('pog42', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Quetzal', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Shimatta', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Smoke', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Spirale', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('UDF', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('UQW', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Vanilla', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Virtuality', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('VULCAN', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 04', ''),
('Animorphs', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('AOmundson', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('ASC', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('B00BA', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Beatrice-Raws', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Cait-Sidhe', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('CsS', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('CTR', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('D4C', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('deanzel', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Drag', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('eldon', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Freehold', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('GHS', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Hark0N', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Holomux', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Judgment', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('MC', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('mottoj', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('NTRM', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('o7', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('QM', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Thighs', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('TTGA', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('UltraRemux', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('WBDP', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('WSE', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('Yuki', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 05', ''),
('ANE', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('Bunny-Apocalypse', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('CyC', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('Datte13', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('EJF', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('GetItTwisted', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('iKaos', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('karios', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('Pookie', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('RASETSU', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('Starbez', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('Yoghurt', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('YURASUKA', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 06', ''),
('AC', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Almighty', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('BlurayDesuYo', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Bolshevik', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Brrrrrrr', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Crow', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Dekinai', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Dragon-Releases', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('DragsterPS', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('E-D', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Exiled-Destiny', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('FFF', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Final8', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Geonope', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('iAHD', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('inid4c', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Koten_Gars', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('kuchikirukia', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('LCE', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('NTW', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('orz', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('RAI', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('REVO', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('SCP-2223', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Senjou', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('SEV', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('THORA', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('Vivid', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 07', ''),
('AkihitoSubs', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 08', ''),
('Arukoru', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 08', ''),
('EDGE', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 08', ''),
('EMBER', 'Web', 0.85000002384185791, 0, 'WebRip re-encoder (occasional BD)', 'WEBRip'),
('GHOST', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 08', ''),
('naiyas', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 08', ''),
('Nep_Blanc', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 08', ''),
('Prof', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 08', ''),
('Shiro', 'BluRay', 0.94999998807907105, 0, 'TRaSH BD tier 08', ''),
('Kawaiika-Raws', 'BluRay', 0.94999998807907105, 0, 'BD raws', ''),
('LowPower-Raws', 'BluRay', 0.94999998807907105, 0, 'BD raws', ''),
('Moozzi2', 'BluRay', 0.94999998807907105, 0, 'BD raws', ''),
('neko-raws', 'BluRay', 0.94999998807907105, 0, 'BD raws', ''),
('ReinForce', 'BluRay', 0.94999998807907105, 0, 'BD raws', ''),
('Lilith-Raws', 'Web', 0.94999998807907105, 0, 'WEB raws', ''),
('NC-Raws', 'Web', 0.94999998807907105, 0, 'WEB raws', ''),
('New-Raws', 'Web', 0.94999998807907105, 0, 'WEB raws', ''),
('Pandoratv-Raws', 'HDTV', 0.94999998807907105, 0, 'TV raws', ''),
('Setsugen', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 01', ''),
('Z4ST1N', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 01', ''),
('0x539', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('Cyan', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('Cytox', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('Gao', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('Half-Baked', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('HatSubs', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('MALD', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('Not-Vodes', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('Slyfox', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('SoLCE', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('tenshi', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 02', ''),
('AnoZu', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 03', ''),
('Dooky', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 03', ''),
('Kitsune', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 03', ''),
('SubsPlus+', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 03', ''),
('Erai-raws', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 04', ''),
('ToonsHub', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 04', ''),
('VARYG', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 04', ''),
('BlueLobster', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('GST', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('HorribleRips', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('HorribleSubs', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('KAN3D2M', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('KiyoshiStar', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('Lia', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('NanDesuKa', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('PlayWeb', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('SobsPlease', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('Some-Stuffs', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('SubsPlease', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('URANIME', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('ZigZag', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 05', ''),
('DameDesuYo', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 06', ''),
('Doki', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 06', ''),
('Kaleido', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 06', ''),
('Kantai', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 06', ''),
('KawaSubs', 'Web', 0.94999998807907105, 0, 'TRaSH WEB tier 06', '');

INSERT INTO schema_migrations (id) VALUES
('seed_drift_episode_v1'),
('group_prior_verdicts_v1'),
('multi_client_seed_default_v1'),
('legacy_client_passwords_cleared_v1'),
('legacy_download_path_on_rows_v1'),
('logs_category_qbit_to_download_client_v1'),
('sessions_hashed_v1'),
('strict_preferred_groups_v1'),
('tags_of_ended_grabs_v1'),
('grabbed_tags_with_no_grab_v1');

DELETE FROM sqlite_sequence;
