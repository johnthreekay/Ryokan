use std::sync::LazyLock;

use sqlx::{AssertSqlSafe, FromRow, SqlitePool};

use crate::services::anibridge::SeasonNumbers;
use crate::services::naming::{
    DEFAULT_EPISODE_FILE_FORMAT, DEFAULT_SEASON_FOLDER_FORMAT, DEFAULT_SERIES_FOLDER_FORMAT,
};
use crate::services::post_processing::extras::DEFAULT_EXTRA_FILE_EXTENSIONS;

/// Every setting, once: its name, which is also its column's, its type
/// and its default. [`Config`], the SELECT and the upsert all follow from
/// this list. A new setting is a line here and a column in the migrations,
/// `NOT NULL` with the same default.
macro_rules! settings {
    (
        // Read with the rest, but written by its own handler alone.
        read_only { $( $(#[$ro_doc:meta])* $ro_name:ident: $ro_ty:ty = $ro_default:expr; )* }
        saved { $( $(#[$doc:meta])* $name:ident: $ty:ty = $default:expr; )* }
    ) => {
        #[derive(Debug, Clone, FromRow)]
        pub struct Config {
            $( $(#[$doc])* pub $name: $ty, )*
            $( $(#[$ro_doc])* pub $ro_name: $ro_ty, )*
        }

        impl Default for Config {
            fn default() -> Self {
                Self {
                    $( $name: $default, )*
                    $( $ro_name: $ro_default, )*
                }
            }
        }

        /// The columns a save writes.
        const COLUMNS: &[&str] = &[$( stringify!($name) ),*];
        const READ_ONLY_COLUMNS: &[&str] = &[$( stringify!($ro_name) ),*];

        /// A save's values, in the order of [`COLUMNS`].
        fn bind_columns<'q>(query: SettingsQuery<'q>, config: &'q Config) -> SettingsQuery<'q> {
            query$( .bind(&config.$name) )*
        }

        /// Every setting at a value that is not its default.
        #[cfg(test)]
        fn nothing_at_its_default() -> Config {
            use tests::OtherValue;
            let default = Config::default();
            Config {
                $( $name: default.$name.other_value(stringify!($name)), )*
                $( $ro_name: default.$ro_name, )*
            }
        }
    };
}

type SettingsQuery<'q> = sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>;

settings! {
    read_only {
        /// The `download_clients` row built-in Nyaa grabs go to, like an
        /// indexer's pin. `None` uses the default torrent client.
        nyaa_download_client_id: Option<i64> = None;
    }

    saved {
        /// Legacy single-client choice. The client pool reads the
        /// `download_clients` table instead; this only seeds that table's
        /// default row on upgrade. One of `qbittorrent`, `deluge`,
        /// `transmission`, `rtorrent`, `sabnzbd`; anything else is saved as
        /// `qbittorrent`.
        active_client: String = "qbittorrent".to_string();
        qbit_url: String = String::new();
        qbit_user: String = String::new();
        qbit_pass: String = String::new();
        qbit_category: String = String::new();
        /// Where Ryokan finds qBit's completed files on its own filesystem,
        /// overriding qBit's `save_path` (qBit in a container, or a seedbox
        /// mounted over SSHFS / NFS). The other clients' `*_download_path`
        /// fields work the same way.
        qbit_download_path: String = String::new();
        /// Deluge Web UI base URL (`http://host:8112`); the client appends
        /// `/json`.
        deluge_url: String = String::new();
        deluge_password: String = String::new();
        /// Label on every Ryokan torrent in Deluge, so several Ryokan
        /// instances can share one daemon. Same for Transmission and rtorrent.
        deluge_label: String = "ryokan".to_string();
        deluge_download_path: String = String::new();
        /// Transmission RPC base URL (`http://host:9091`); the client
        /// appends `/transmission/rpc`.
        transmission_url: String = String::new();
        transmission_user: String = String::new();
        transmission_password: String = String::new();
        transmission_label: String = "ryokan".to_string();
        transmission_download_path: String = String::new();
        /// rtorrent XML-RPC endpoint (`http://seedbox.example.com/RPC2`),
        /// taken verbatim: deployments vary too much to append a path.
        rtorrent_url: String = String::new();
        rtorrent_user: String = String::new();
        rtorrent_password: String = String::new();
        /// Stored in rtorrent's `custom1` field (ruTorrent's convention).
        rtorrent_label: String = "ryokan".to_string();
        rtorrent_download_path: String = String::new();
        jellyfin_url: String = String::new();
        jellyfin_api_key: String = String::new();
        /// Which server `jellyfin_url` / `jellyfin_api_key` belong to
        /// (`jellyfin`, `emby`, `plex`; `services::jellyfin::MediaServerKind`).
        media_server_kind: String = "jellyfin".to_string();
        /// "Write NFO files": the metadata files for the media server, which
        /// [`MetadataFiles`](crate::services::jellyfin::MetadataFiles) picks
        /// by `media_server_kind` (NFOs, or a `.plexmatch` for Plex). Off
        /// writes neither and leaves existing files alone. Artwork is separate.
        write_nfo_files: bool = true;
        preferred_groups: String = String::new();
        blocked_groups: String = String::new();
        /// "Only grab from preferred groups": the preferred list becomes a
        /// filter for every automatic grab, not only a score bonus. A series'
        /// own `only_groups` replaces it. Read through
        /// `services::group_filter::GroupFilter`.
        strict_preferred_groups: bool = false;
        preferred_resolution: String = "1080".to_string();
        preferred_source: String = "web".to_string();
        cutoff_source: String = "bluray".to_string();
        cutoff_resolution: String = "1080".to_string();
        /// Legacy combined preferred quality. Read `preferred_source` and
        /// `preferred_resolution` instead.
        quality_profile: String = "web_1080".to_string();
        /// Legacy combined cutoff field. See `quality_profile`.
        quality_cutoff: String = "bd_1080".to_string();
        finished_series_quality: String = "prefer_bd".to_string();
        media_root: String = String::new();
        title_language: String = "english".to_string();
        force_mal_fallback: bool = false;
        rss_enabled: bool = true;
        rss_interval_minutes: i32 = 15;
        /// Master switch for the scheduled RSS sync: off fetches nothing
        /// (Nyaa, indexer feeds, direct feeds) whatever the per-source flags
        /// say. `rss_enabled` is only the Nyaa card's own feed box.
        rss_master_enabled: bool = true;
        /// Skip Nyaa's feed while still polling the others. The Nyaa card
        /// writes it as the inverse of `rss_enabled`; both are read by
        /// `services::rss::nyaa_rss_enabled`.
        disable_nyaa_rss: bool = false;
        force_kitsu_fallback: bool = false;
        post_processing_enabled: bool = false;
        post_processing_mode: String = "hardlink".to_string();
        auto_grab_on_add: bool = true;
        /// Changing a series' monitoring mode searches the newly monitored,
        /// aired episodes.
        search_on_monitoring_change: bool = false;
        prefer_subs: bool = true;
        allow_non_english: bool = false;
        /// "Skip Japanese, Chinese and Korean titles in automatic searches":
        /// automatic paths send no `auto_search::native_script_query` to
        /// Nyaa's English-translated category, unless the series has such an
        /// alternate title. Interactive searches send every query.
        skip_native_script_queries: bool = false;
        sonarr_enabled: bool = false;
        sonarr_api_key: String = String::new();
        radarr_enabled: bool = false;
        radarr_api_key: String = String::new();
        /// Key for the autobrr webhook, `POST /api/webhook/autobrr`. Empty
        /// disables it (503).
        autobrr_api_key: String = String::new();
        upgrade_search_enabled: bool = false;
        /// Candidates whose summed CF score is below this are rejected.
        /// `i32::MIN` (the default) means no floor.
        custom_format_minimum_score: i32 = i32::MIN;
        /// Sonarr's "Propers and Repacks": `prefer_and_upgrade` (default),
        /// `do_not_upgrade`, `do_not_prefer`. Read through
        /// `source::ProperPolicy::from_str`.
        proper_policy: String = "prefer_and_upgrade".to_string();
        /// "Upgrade until Custom Format score": a file whose CF total
        /// reaches this is not replaced for score alone. Sonarr's
        /// `CutoffFormatScore`, default 0.
        custom_format_cutoff_score: i32 = 0;
        /// Least CF-score gain a same-quality release needs to replace the
        /// file on disk. Sonarr's `MinUpgradeFormatScore`, default 1.
        custom_format_upgrade_increment: i32 = 1;
        /// Search for a replacement when the download client reports a
        /// grab as failed. Sonarr's `AutoRedownloadFailed`, default on.
        auto_redownload_failed: bool = true;
        /// Import subtitle files next to the video (Sonarr's "Import Extra
        /// Files"). Off by default.
        import_extra_files: bool = false;
        /// Comma list of extensions `import_extra_files` looks for.
        extra_file_extensions: String = DEFAULT_EXTRA_FILE_EXTENSIONS.to_string();
        /// Apply the fixed SeaDex "best release" boost (`SEADEX_SCORE_BOOST`).
        /// Ignored while any Custom Format uses `SeaDexBest`, which scores it
        /// instead.
        seadex_enabled: bool = false;
        /// Extra tokens appended to every Nyaa query (`bd 1080p`). A series'
        /// own value wins.
        default_custom_query_tokens: String = String::new();
        /// Nyaa uploader restriction: sets `?u=<name>` on every Nyaa search
        /// so only that account's uploads come back. The name must be a real
        /// Nyaa account, or every search comes back empty. A series' own value
        /// wins. Empty means no restriction.
        default_restrict_to_uploader: String = String::new();
        /// When a grab opens the file picker: `batches_only` (multi-file
        /// torrents) or `never`. No `always`: a single file has nothing to
        /// pick. Anything else is saved as `batches_only`.
        grab_preview_mode: String = "batches_only".to_string();
        /// Watch-list sync interval in minutes, 15..=10080. Clamped on save
        /// and again by the task, so a hand-edited row can't go outside it.
        external_sync_interval_minutes: i32 = 30;
        /// A Search page grab that matches no library series adds one
        /// (`services::library_link::resolve_or_add_series_for_grab`). Off,
        /// the grab goes to the client with no library row.
        manual_search_auto_add: bool = true;
        /// Misgrab guardrails: when the files inside a grab clearly name a
        /// different series, remove the download from the client, blocklist
        /// the release, notify, and search again. Off keeps the download in
        /// the client and only flags it on System > Misgrabs.
        misgrab_auto_remove: bool = true;
        /// Hours a grab may sit complete in the client with no importable
        /// video before it is marked failed, counted from
        /// `grabbed_torrents.completed_seen_at`. `0` retries forever.
        import_stall_hours: i64 = 24;
        /// The built-in Nyaa card's switch. Off skips Nyaa in every automatic
        /// path and RSS; the Search page still uses it.
        nyaa_enabled: bool = true;
        /// Recycle bin root; empty makes every library delete permanent. See
        /// `services::recycle`. On the same mount as `media_root` a
        /// recycle is a rename, elsewhere a copy and unlink.
        recycle_bin_path: String = String::new();
        /// Days before the `cleanup` task purges a recycled entry's date
        /// folder. `0` keeps entries until the bin is emptied by hand.
        recycle_bin_age_days: i64 = 14;
        /// Naming templates (`services::naming`). The series-folder one
        /// applies once, at add time; the other two on every import. Empty
        /// means the default.
        series_folder_format: String = DEFAULT_SERIES_FOLDER_FORMAT.to_string();
        season_folder_format: String = DEFAULT_SEASON_FOLDER_FORMAT.to_string();
        episode_file_format: String = DEFAULT_EPISODE_FILE_FORMAT.to_string();
        /// `disabled`, `daily` or `weekly`.
        backup_schedule: String = "disabled".to_string();
        /// Empty = `<data dir>/backups`.
        backup_directory: String = String::new();
        backup_retention_count: i64 = 7;
        backup_include_artwork: bool = false;
    }
}

/// The title language for page rendering, `"english"` on any error or
/// with no config row yet, so `data-title-language` (which the CSS title
/// switch keys on) is never empty.
pub async fn get_title_language(db: &SqlitePool) -> String {
    sqlx::query_scalar::<_, String>("SELECT title_language FROM config WHERE id = 1")
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "english".to_string())
}

/// The Search page's order when its address names none: a
/// `handlers::search::SearchSort` slug, `score` by default. Kept outside
/// [`Config`] on purpose: one reader and one writer, so no tab form has
/// to carry it along. The same goes for the theme below.
pub async fn get_search_default_sort(db: &SqlitePool) -> String {
    sqlx::query_scalar::<_, String>("SELECT search_default_sort FROM config WHERE id = 1")
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .filter(|slug| !slug.is_empty())
        .unwrap_or_else(|| "score".to_string())
}

/// Store the Search page's default order. The config row has to exist:
/// the one caller saves the rest of the Nyaa card first.
pub async fn set_search_default_sort(db: &SqlitePool, slug: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE config SET search_default_sort = ? WHERE id = 1")
        .bind(slug)
        .execute(db)
        .await
        .map(|_| ())
}

/// Whose season numbers Seerr's requests carry: TMDB's, which is Seerr's
/// own default, or TheTVDB's. Outside [`Config`] like the two around it.
pub async fn get_sonarr_season_numbers(db: &SqlitePool) -> SeasonNumbers {
    sqlx::query_scalar::<_, String>("SELECT sonarr_season_numbers FROM config WHERE id = 1")
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .and_then(|slug| SeasonNumbers::from_slug(&slug))
        .unwrap_or(SeasonNumbers::Tmdb)
}

/// Store whose season numbers Seerr sends. The config row has to exist.
pub async fn set_sonarr_season_numbers(
    db: &SqlitePool,
    numbers: SeasonNumbers,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE config SET sonarr_season_numbers = ? WHERE id = 1")
        .bind(numbers.as_str())
        .execute(db)
        .await
        .map(|_| ())
}

/// The id of the theme the interface is drawn in (`services::theme`), or
/// the default theme with no row yet or an empty value.
pub async fn get_theme(db: &SqlitePool) -> String {
    sqlx::query_scalar::<_, String>("SELECT theme FROM config WHERE id = 1")
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| crate::services::theme::DEFAULT_ID.to_string())
}

/// Store the theme's id. The config row has to exist: the one caller
/// saves the General form first.
pub async fn set_theme(db: &SqlitePool, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE config SET theme = ? WHERE id = 1")
        .bind(id)
        .execute(db)
        .await
        .map(|_| ())
}

/// A folder taken for the library (`services::library_root`).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct LibraryRoot {
    pub path: String,
    /// 0 where there is none to read.
    pub inode: i64,
    /// How many series folders, and whatever else is not hidden, it holds.
    pub entries: i64,
}

/// The media root as it was last taken for the library. `None` before the
/// first time. A saved change of the media root turns its path into
/// "(set since)", which is no media root's (`save_config`).
pub async fn get_library_root_seen(db: &SqlitePool) -> Option<LibraryRoot> {
    sqlx::query_as::<_, LibraryRoot>(
        "SELECT library_root_path AS path, library_root_inode AS inode, \
         library_root_entries AS entries FROM config WHERE id = 1",
    )
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .filter(|root| !root.path.is_empty())
}

pub async fn set_library_root_seen(db: &SqlitePool, root: &LibraryRoot) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE config SET library_root_path = ?, library_root_inode = ?, \
         library_root_entries = ? WHERE id = 1",
    )
    .bind(&root.path)
    .bind(root.inode)
    .bind(root.entries)
    .execute(db)
    .await
    .map(|_| ())
}

/// The two config values the series-folder template needs at add time.
/// `series::upsert` reads this itself so its callers needn't pass a
/// `Config`. Defaults on any error, so an add never fails on naming.
#[derive(Clone, Debug)]
pub struct NamingPrefs {
    pub title_language: String,
    pub series_folder_format: String,
}

pub async fn get_naming_prefs(db: &SqlitePool) -> NamingPrefs {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT title_language, series_folder_format FROM config WHERE id = 1")
            .fetch_optional(db)
            .await
            .ok()
            .flatten();
    let defaults = Config::default();
    match row {
        Some((lang, fmt)) => NamingPrefs {
            title_language: if lang.is_empty() {
                defaults.title_language
            } else {
                lang
            },
            series_folder_format: if fmt.trim().is_empty() {
                defaults.series_folder_format
            } else {
                fmt
            },
        },
        None => NamingPrefs {
            title_language: defaults.title_language,
            series_folder_format: defaults.series_folder_format,
        },
    }
}

pub async fn get_config(db: &SqlitePool) -> Result<Option<Config>, sqlx::Error> {
    static SELECT: LazyLock<String> = LazyLock::new(|| {
        let columns = [COLUMNS, READ_ONLY_COLUMNS].concat().join(", ");
        format!("SELECT {columns} FROM config WHERE id = 1")
    });
    sqlx::query_as(AssertSqlSafe(SELECT.as_str()))
        .fetch_optional(db)
        .await
}

/// Upsert the config row.
pub async fn save_config(db: &SqlitePool, config: &Config) -> Result<(), sqlx::Error> {
    static UPSERT: LazyLock<String> = LazyLock::new(|| {
        let columns = COLUMNS.join(", ");
        let values = vec!["?"; COLUMNS.len()].join(", ");
        let updates: Vec<String> = COLUMNS
            .iter()
            .map(|column| format!("{column} = excluded.{column}"))
            .collect();
        format!(
            "INSERT INTO config (id, {columns}) VALUES (1, {values}) \
             ON CONFLICT(id) DO UPDATE SET {}, \
             library_root_path = CASE WHEN media_root = excluded.media_root \
                 THEN library_root_path ELSE '(set since)' END",
            updates.join(", ")
        )
    });
    bind_columns(sqlx::query(AssertSqlSafe(UPSERT.as_str())), config)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    /// A value other than `self`, told apart from other settings' by name.
    pub(super) trait OtherValue {
        fn other_value(&self, name: &str) -> Self;
    }
    impl OtherValue for String {
        fn other_value(&self, name: &str) -> Self {
            format!("other {name}")
        }
    }
    impl OtherValue for bool {
        fn other_value(&self, _name: &str) -> Self {
            !self
        }
    }
    impl OtherValue for i32 {
        fn other_value(&self, name: &str) -> Self {
            1000 + name.len() as i32
        }
    }
    impl OtherValue for i64 {
        fn other_value(&self, name: &str) -> Self {
            1000 + name.len() as i64
        }
    }

    #[tokio::test]
    async fn every_setting_reads_back_as_it_was_saved() {
        let db = in_memory_pool().await;
        for saved in [nothing_at_its_default(), Config::default()] {
            save_config(&db, &saved).await.unwrap();
            let read = get_config(&db).await.unwrap().unwrap();
            assert_eq!(format!("{read:#?}"), format!("{saved:#?}"));
        }
    }

    /// Setup saves `Config::default()`, but a column's own default is what
    /// an upgrade gives everyone who already has a row.
    #[tokio::test]
    async fn a_new_column_starts_at_the_settings_default() {
        let db = in_memory_pool().await;
        sqlx::query("DELETE FROM config")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO config (id) VALUES (1)")
            .execute(&db)
            .await
            .unwrap();
        let read = get_config(&db).await.unwrap().unwrap();
        let expected = Config {
            // Blank until the step that splits the older combined quality
            // settings fills them.
            preferred_source: String::new(),
            cutoff_source: String::new(),
            cutoff_resolution: String::new(),
            ..Config::default()
        };
        assert_eq!(format!("{read:#?}"), format!("{expected:#?}"));
    }
}
