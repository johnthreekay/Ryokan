// Boot entry point only. The module tree lives in `src/lib.rs` so
// integration tests can use it as a library.
use ryokan::{AppState, handlers, models, services};

use axum::http::{HeaderValue, header};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware,
    routing::{get, post},
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tower_http::services::ServeFile;
use tower_http::set_header::SetResponseHeaderLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use services::{
    custom_formats::{self, CompiledCfCache},
    jellyfin::JellyfinClient,
    progress::ProgressRegistry,
};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Ryokan API",
        description = "Self-hosted anime PVR: search, download, and manage your anime library.",
    ),
    paths(
        // Library
        handlers::library::search::anilist_search,
        handlers::library::search::api_series_detail,
        handlers::library::crud::add_series,
        handlers::library::crud::library_contains,
        handlers::library::crud::library_list,
        handlers::library::crud::remove_series,
        handlers::library::crud::reconcile_fallbacks,
        handlers::library::crud::set_folder,
        handlers::library::crud::refresh_series,
        handlers::library::crud::set_monitoring,
        handlers::library::crud::set_episode_monitoring,
        handlers::library::crud::set_allow_upgrades,
        handlers::library::crud::set_allow_pt_upgrades,
        handlers::library::crud::set_search_overrides,
        handlers::library::crud::set_manual_override,
        handlers::library::crud::reclassify_episode,
        handlers::library::crud::list_folders,
        handlers::library::search::auto_search_series,
        handlers::library::search::auto_search_episode,
        handlers::library::search::search_batch_releases,
        handlers::library::search::interactive_search_episode,
        handlers::library::search::interactive_search_episodes,
        handlers::library::search::interactive_search_batches,
        handlers::library::search::grab_interactive_result,
        handlers::library::search::grab_batch_result,
        handlers::library::episodes::delete_episode_file,
        handlers::library::episodes::cancel_pending_episode,
        handlers::library::episodes::get_episode_grab_history,
        handlers::library::episodes::mark_episode_failed,
        handlers::library::episodes::episode_download_progress,
        handlers::library::episodes::series_episodes_json,
        // Search
        handlers::search::search_page_api,
        handlers::search::grab_release,
        handlers::search::get_torrents,
        // Downloads
        handlers::downloads::api_pause_torrent,
        handlers::downloads::api_resume_torrent,
        handlers::downloads::api_delete_torrent,
        handlers::downloads::api_blocklist_remove,
        handlers::library::misgrabs::restore_misgrab,
        handlers::library::misgrabs::dismiss_misgrab,
        // System
        handlers::settings::api_health,
        handlers::settings::jellyfin_test,
        handlers::settings::jellyfin_refresh,
        // Settings: Custom Formats
        handlers::settings::custom_formats::settings_custom_formats_upsert,
        handlers::settings::custom_formats::settings_custom_formats_delete,
        handlers::settings::custom_formats::settings_custom_formats_import,
        handlers::settings::custom_formats::settings_custom_formats_import_resolve,
        handlers::settings::custom_formats::settings_custom_formats_install_defaults,
        handlers::settings::custom_formats::settings_custom_formats_reset_defaults,
        handlers::settings::custom_formats::settings_custom_formats_export,
        handlers::settings::custom_formats::settings_custom_formats_test,
        // Settings: indexers
        handlers::settings::indexers::settings_indexers_upsert,
        handlers::settings::indexers::settings_indexers_delete,
        // Settings: download clients
        handlers::settings::download_clients::settings_download_clients_upsert,
        handlers::settings::download_clients::settings_download_clients_delete,
        handlers::settings::download_clients::settings_download_clients_set_default,
        handlers::settings::download_clients::settings_download_clients_test,
        handlers::settings::download_clients::settings_download_clients_section,
        handlers::settings::download_clients::settings_download_clients_edit_form,
        handlers::settings::download_clients::settings_download_clients_add_form,
        handlers::settings::download_clients::settings_download_clients_status,
        handlers::settings::indexers::settings_indexers_nyaa_form,
        handlers::settings::indexers::settings_indexers_nyaa_save,
        // Settings: autobrr key
        handlers::settings::autobrr_key::settings_autobrr_regenerate_key,
        // Webhooks
        handlers::webhook::autobrr::webhook_autobrr,
        handlers::system::api_logs_poll,
        handlers::system::api_logs_clear,
        handlers::system::api_logs_export,
        handlers::system::api_logs_client,
        handlers::system::api_force_external_sync,
        handlers::progress::poll_progress,
        handlers::system::api_rss_sync,
        handlers::system::api_rss_clear_history,
        handlers::system::api_force_metadata_refresh,
        handlers::system::api_force_airing_refresh,
        handlers::system::api_force_cleanup,
        handlers::system::api_force_post_processing,
        handlers::system::api_force_library_classify,
        handlers::system::api_force_upgrade_search,
        handlers::system::api_rebuild_cached_metadata,
        handlers::system::api_anibridge_reload,
        handlers::system::api_system_tasks,
        // Grab: interactive file picker
        handlers::grab::grab_preview,
        handlers::grab::grab_preview_status,
        handlers::grab::grab_heartbeat,
        handlers::grab::grab_selection,
        handlers::grab::grab_confirm,
        handlers::grab::grab_cancel,
        // Library bulk actions and recycle bin
        handlers::library::bulk::bulk_delete,
        handlers::library::bulk::bulk_refresh,
        handlers::library::bulk::bulk_monitor,
        handlers::library::crud::bulk_manual_override,
        handlers::library::recycle::restore,
        handlers::library::recycle::purge_entry,
        handlers::library::recycle::empty,
        // Progress stream
        handlers::progress::stream_progress,
        // Settings: indexer section, forms, and tests
        handlers::settings::indexers::settings_indexers_section,
        handlers::settings::indexers::settings_indexers_add_form,
        handlers::settings::indexers::settings_indexers_edit_form,
        handlers::settings::indexers::settings_indexers_test_rss,
        handlers::settings::indexers::settings_indexers_test_stateless,
        // Settings: direct RSS feeds
        handlers::settings::direct_rss_feeds::settings_direct_rss_feeds_upsert,
        handlers::settings::direct_rss_feeds::settings_direct_rss_feeds_delete,
        handlers::settings::direct_rss_feeds::settings_direct_rss_feeds_test,
        // Settings: naming preview
        handlers::settings::naming::naming_preview,
        // Settings: watch-list sync exclusions
        handlers::settings::sync_exclusion_delete,
        // Scoped API keys
        handlers::api_keys::list,
        handlers::api_keys::create,
        handlers::api_keys::toggle,
        handlers::api_keys::delete,
        handlers::api_keys::reveal,
        // Calendar feed
        handlers::calendar::ical_feed,
        // Wanted page search
        handlers::wanted::search,
        // Notifications
        handlers::notifications::test_provider,
        // Backup and restore
        handlers::system::backup::api_backup_download,
        handlers::system::backup::api_backup_run,
        handlers::system::backup::api_backup_file,
        handlers::system::backup::backup_file_delete,
        handlers::system::backup::api_restore_upload,
        handlers::system::backup::restore_cancel,
    ),
    components(schemas(
        services::anilist::AnimeEntry,
        services::anilist::AnimeDetail,
        services::anilist::RelatedEntry,
        services::anilist::StreamingEpisode,
        services::nyaa::SearchResult,
        services::nyaa::SearchResponse,
        services::download_client::DownloadItem,
        services::auto_search::AutoSearchReport,
        services::auto_search::AutoSearchHit,
        services::progress::ProgressEvent,
        services::progress::ProgressPoll,
        services::task_registry::TaskSnapshot,
        handlers::system::SystemTasksResponse,
        models::log::LogEntry,
        models::episode_tags::GrabHistoryEntry,
        handlers::system::ClientLogForm,
        handlers::library::AddSeriesForm,
        handlers::library::LibraryContains,
        handlers::library::LibraryEntry,
        handlers::library::RemoveSeriesForm,
        handlers::library::SetFolderForm,
        handlers::library::RefreshSeriesForm,
        handlers::library::SetMonitoringForm,
        handlers::library::SetEpisodeMonitoringForm,
        handlers::library::SetAllowUpgradesForm,
        handlers::library::SetManualOverrideForm,
        handlers::library::BulkManualOverrideForm,
        handlers::library::ReclassifyEpisodeForm,
        handlers::library::MarkEpisodeFailedForm,
        handlers::library::episodes::EpisodeProgress,
        handlers::search::GrabForm,
        handlers::downloads::TorrentActionForm,
        handlers::downloads::TorrentDeleteForm,
        handlers::downloads::BlocklistRemoveForm,
        handlers::settings::JellyfinTestForm,
        handlers::settings::download_clients::DownloadClientUpsertForm,
        handlers::settings::download_clients::DownloadClientIdForm,
        handlers::settings::download_clients::DownloadClientTestForm,
        handlers::settings::indexers::NyaaSettingsForm,
        handlers::settings::custom_formats::CustomFormatUpsertForm,
        handlers::settings::custom_formats::CfTestRequest,
        handlers::settings::custom_formats::CustomFormatDeleteForm,
        handlers::settings::custom_formats::CustomFormatImportForm,
        handlers::grab::GrabPreviewForm,
        handlers::grab::GrabPreviewCreated,
        handlers::grab::GrabPreviewStatus,
        handlers::grab::PreviewFile,
        handlers::grab::GrabConfirmForm,
        handlers::grab::GrabConfirmResult,
        handlers::grab::GrabCancelForm,
    )),
    tags(
        (name = "Library", description = "Anime library management: add, remove, search, and monitor series"),
        (name = "Search", description = "Nyaa torrent search and grabbing"),
        (name = "Downloads", description = "Download queue management across the configured download clients"),
        (name = "System", description = "Health checks, logs, RSS sync, and background tasks"),
        (name = "Settings", description = "Settings management: Custom Formats CRUD, import/export, and scoring thresholds"),
        (name = "Grab", description = "Interactive file-picker grab flow (#83): preview, heartbeat, confirm, cancel"),
        (name = "Backup", description = "Backup and restore of the database, encryption key, and artwork (#126)"),
        (name = "Calendar", description = "Airing calendar feed for scoped API keys (#116)"),
        (name = "Webhook", description = "Inbound push receivers such as autobrr"),
    ),
)]
struct ApiDoc;

/// The OpenAPI document with the version stamped from `Cargo.toml`
/// (utoipa's `info(version = ...)` only takes a literal).
fn api_doc() -> utoipa::openapi::OpenApi {
    let mut doc = ApiDoc::openapi();
    doc.info.version = env!("CARGO_PKG_VERSION").to_string();
    doc
}

/// One handler at several paths, for the shims' case variants
/// (`qualityprofile` / `qualityProfile`: Seerr versions differ).
fn aliased(paths: &[&str], handler: axum::routing::MethodRouter<AppState>) -> Router<AppState> {
    let mut router = Router::new();
    for path in paths {
        router = router.route(path, handler.clone());
    }
    router
}

/// Run a background task forever. Each run of `make_fut()` gets its own
/// `tokio::spawn`, so a panic ends that run, not the task: it is logged
/// and the task restarts after a backoff.
async fn supervise<F, Fut>(
    registry: &services::task_registry::TaskRegistry,
    name: &'static str,
    mut make_fut: F,
) -> !
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    // A run shorter than HEALTHY_RUNTIME doubles the backoff (capped), so
    // a task failing at startup can't spam the log. A longer run resets it.
    const MIN_BACKOFF: Duration = Duration::from_secs(5);
    const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
    const HEALTHY_RUNTIME: Duration = Duration::from_secs(60);

    let task_state = registry.register(name).await;

    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        task_state.mark_started(unix_now());
        let handle = tokio::spawn(make_fut());
        let exit_kind = match handle.await {
            Err(e) if e.is_panic() => {
                tracing::error!("Background task '{}' panicked: {:?}", name, e);
                services::task_registry::ExitKind::Panic
            }
            Err(e) => {
                tracing::error!("Background task '{}' join error: {:?}", name, e);
                services::task_registry::ExitKind::JoinError
            }
            Ok(()) => {
                tracing::warn!("Background task '{}' exited normally", name);
                services::task_registry::ExitKind::Normal
            }
        };
        task_state.mark_exited(unix_now(), exit_kind);

        if started.elapsed() >= HEALTHY_RUNTIME {
            backoff = MIN_BACKOFF;
        } else {
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
        tracing::warn!("supervise '{}': restarting in {:?}", name, backoff);
        task_state.mark_backoff(backoff.as_millis() as u64);
        tokio::time::sleep(backoff).await;
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `--sanitize-db-for-debug`: copy the live database
/// (`services::paths::live_db_path`) with every secret blanked, for a bug
/// report, and print a summary.
async fn run_sanitize_cli() {
    let live = resolve_live_db_path();
    // Written to the current directory, not beside the live database,
    // which may sit somewhere a system backup sweeps.
    let stem = live
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("ryokan");
    let out = std::path::PathBuf::from(format!("{stem}-sanitized.db"));

    match services::sanitize::run_sanitize(&live, &out).await {
        Ok(summary) => {
            println!("{summary}");
        }
        Err(e) => {
            eprintln!("sanitize failed: {e}");
            std::process::exit(1);
        }
    }
}

fn resolve_live_db_path() -> std::path::PathBuf {
    services::paths::live_db_path()
}

fn main() {
    tune_malloc();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads(
            std::env::var("TOKIO_WORKER_THREADS").ok().as_deref(),
            std::thread::available_parallelism().ok().map(|n| n.get()),
        ))
        .enable_all()
        .build()
        .expect("Failed building the Runtime")
        .block_on(async_main());
}

/// Tokio workers when `TOKIO_WORKER_THREADS` doesn't say: one per CPU, at
/// most this many. Under glibc each allocating thread gets an arena that
/// keeps its peak, so more workers held more memory, and on 16 cores they
/// were also slower (107 ms of CPU per large compressed page against 69).
const MAX_DEFAULT_WORKERS: usize = 4;

/// What `RYOKAN_RESET_AUTH` asks for.
#[derive(Debug, PartialEq, Eq)]
enum ResetAuthFlag {
    On,
    Off,
    /// Neither: warned about, so a typo isn't silently no reset.
    Unreadable,
}

/// `RYOKAN_RESET_AUTH` read like the other boolean variables
/// (`RYOKAN_TRUSTED_PROXY`, `RYOKAN_COOKIE_SECURE`): 1 / true / yes / on,
/// in any case. Blank counts as unset.
fn reset_auth_flag(value: Option<&str>) -> ResetAuthFlag {
    match value.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => ResetAuthFlag::On,
        "" | "0" | "false" | "no" | "off" => ResetAuthFlag::Off,
        _ => ResetAuthFlag::Unreadable,
    }
}

/// The worker count: `TOKIO_WORKER_THREADS` when it is a positive number,
/// else one per CPU up to [`MAX_DEFAULT_WORKERS`] (that many when the CPU
/// count is unknown). Read here because the builder ignores the variable
/// once a count is set.
fn worker_threads(env: Option<&str>, cpus: Option<usize>) -> usize {
    env.and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            cpus.unwrap_or(MAX_DEFAULT_WORKERS)
                .clamp(1, MAX_DEFAULT_WORKERS)
        })
}

/// Fixed glibc malloc thresholds, set before any other thread exists; a
/// value the environment sets is left alone. A block of 1 MiB or more gets
/// its own mmap and goes back to the OS when freed (brotli's window, a
/// large JSON body). glibc's default threshold rises to the largest such
/// block freed so far, after which those buffers stay in the arenas. Fixing
/// it also fixes the trim threshold, and at glibc's 128 KiB every request
/// shrank and regrew its arena (8% more CPU), hence 8 MiB.
/// `release_free_memory` hands back the rest.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_malloc() {
    use nix::libc::{M_MMAP_THRESHOLD, M_TRIM_THRESHOLD, mallopt};
    let tunables = std::env::var("GLIBC_TUNABLES").unwrap_or_default();
    for (param, value, env, tunable) in [
        (
            M_MMAP_THRESHOLD,
            1 << 20,
            "MALLOC_MMAP_THRESHOLD_",
            "glibc.malloc.mmap_threshold",
        ),
        (
            M_TRIM_THRESHOLD,
            8 << 20,
            "MALLOC_TRIM_THRESHOLD_",
            "glibc.malloc.trim_threshold",
        ),
    ] {
        if std::env::var_os(env).is_none() && !tunables.contains(tunable) {
            // SAFETY: mallopt only sets a field of glibc's allocator,
            // under its own lock.
            unsafe { mallopt(param, value) };
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn tune_malloc() {}

/// Hands the memory glibc holds free in its arenas back to the OS; an
/// arena keeps its peak otherwise (the anibridge parse at boot leaves
/// about 170 MB). The first call takes 15 to 35 ms, hence the blocking
/// thread.
async fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let _ = tokio::task::spawn_blocking(|| {
        // SAFETY: malloc_trim takes each arena's lock itself.
        unsafe { nix::libc::malloc_trim(0) }
    })
    .await;
}

async fn async_main() {
    // One-shot CLI modes run before tracing init so their output isn't
    // mixed with log lines. Each exits the process.
    if std::env::args().any(|a| a == "--healthcheck") {
        // The container's HEALTHCHECK: ask the running Ryokan for
        // `/login` and answer with the exit code.
        let addr = std::env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8978".to_string());
        match services::healthcheck::run(&addr) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("unhealthy: {e}");
                std::process::exit(1);
            }
        }
    }
    if std::env::args().any(|a| a == "--sanitize-db-for-debug") {
        run_sanitize_cli().await;
        std::process::exit(0);
    }

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ryokan=debug,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Write-side floor for the `logs` table, separate from RUST_LOG.
    if let Ok(raw) = std::env::var("RYOKAN_DB_LOG_LEVEL") {
        let level = models::log::LogLevel::from_str(raw.trim());
        services::logger::set_min_db_log_level(level);
        tracing::info!(min_db_log_level = level.as_str(), "DB log floor set");
    }

    // `DATABASE_URL` wins when set; otherwise `<data dir>/ryokan.db`.
    let database_url = services::paths::database_url();
    if database_url.is_none() {
        let _ = std::fs::create_dir_all(services::paths::data_dir());
    }

    // A restore staged from System > Backup is applied here, before the
    // pool opens, by swapping the staged files into place. The previous
    // database stays beside it as `ryokan.db.pre-restore-<ts>`. A failure
    // leaves the staged directory for inspection and boots the current data.
    let backup_paths = services::backup::BackupPaths::from_env();
    let restore_applied = match services::backup::apply_pending_restore(&backup_paths) {
        Ok(applied) => applied,
        Err(e) => {
            tracing::error!(
                "Staged restore was NOT applied: {e}. The staged files stay in {} for inspection; \
                 cancel the restore from System → Backup or fix the directory and restart.",
                backup_paths.pending_dir().display()
            );
            None
        }
    };
    if let Some(applied) = &restore_applied {
        tracing::warn!(
            "Restore applied from a backup made {}: previous database kept at {}{}{}",
            applied.manifest.timestamp_label(),
            applied.previous_db.display(),
            if applied.key_replaced {
                "; encryption key replaced"
            } else {
                ""
            },
            if applied.artwork_replaced {
                "; artwork cache replaced"
            } else {
                ""
            },
        );
    }

    if let Some(applied) = &restore_applied {
        for warning in &applied.warnings {
            tracing::warn!("Restore: {warning}");
        }
    }
    // Whatever a crash left in the backup / upload work dirs is dead
    // weight now (a half-written multi-GB upload, a vacuum snapshot).
    for dir in services::backup::sweep_work_dirs(&backup_paths) {
        tracing::info!("Cleared stranded backup work dir {}", dir.display());
    }

    // 0600 before SQLite opens it (it would create the file, and its WAL,
    // with the umask's mode). Created here only when opening would create
    // it anyway, so an explicit `DATABASE_URL` naming a missing file
    // still fails the boot.
    services::paths::make_db_private(
        &services::paths::live_db_path(),
        services::paths::opening_creates_db(database_url.as_deref()),
    );

    // WAL lets the request path read while a background task writes; in
    // DELETE mode every write locks the whole database. `synchronous=NORMAL`
    // is safe under WAL except across OS power loss, as in Sonarr. No mmap:
    // each connection's mapping counted the file in RSS again. The six
    // connections stay open, so no request pays to reopen one.
    //
    // The default path goes in through `filename`, not a formatted URL:
    // sqlx percent-decodes a URL's path, so a data dir containing `%`
    // would open the wrong file.
    let connect_opts = match &database_url {
        Some(url) => SqliteConnectOptions::from_str(url).expect("Invalid DATABASE_URL"),
        None => SqliteConnectOptions::new()
            .filename(services::paths::default_db_path())
            .create_if_missing(true),
    }
    .journal_mode(SqliteJournalMode::Wal)
    .synchronous(SqliteSynchronous::Normal)
    .busy_timeout(Duration::from_secs(5))
    .pragma("cache_size", "-8192") // ~8MB page cache per connection (negative = KB)
    .pragma("temp_store", "MEMORY")
    .pragma("mmap_size", "0");

    let db = SqlitePoolOptions::new()
        .max_connections(6)
        .idle_timeout(None)
        .max_lifetime(None)
        .test_before_acquire(false)
        .connect_with(connect_opts)
        .await
        .expect("Failed to connect to database");

    models::migrate(&db)
        .await
        .expect("Failed to run migrations");

    if let Some(applied) = restore_applied {
        services::logger::info(
            &db,
            models::log::LogCategory::System,
            "Restore applied at startup",
            &format!(
                "backup from {} (Ryokan {}); previous database kept at {}",
                applied.manifest.timestamp_label(),
                applied.manifest.ryokan_version,
                applied.previous_db.display()
            ),
        )
        .await;
        for warning in &applied.warnings {
            services::logger::warn(
                &db,
                models::log::LogCategory::System,
                "Restore applied with a warning",
                warning,
            )
            .await;
        }
    }

    // One-shot genre backfill from the metadata cache, recorded in
    // `schema_migrations`.
    if let Err(e) = models::series_genres::backfill_from_metadata_cache_once(&db).await {
        tracing::warn!("series_genres backfill failed (filter dropdown may be empty): {e}");
    }

    // A `scheduled_task_runs` row still 'running' belongs to a previous
    // process: mark it failed so the System page stops showing it running.
    match models::scheduled_tasks::recover_stuck_running(&db).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            target: "ryokan::scheduled_tasks",
            "recovered {n} stuck 'running' scheduled-task row(s) at startup"
        ),
        Err(e) => tracing::warn!(
            target: "ryokan::scheduled_tasks",
            "stuck-task recovery failed (rows may stay at 'running'): {e}"
        ),
    }

    // Password recovery: with RYOKAN_RESET_AUTH (or --reset-auth) AND a
    // `.reset-auth` sentinel beside the database, wipe users and sessions
    // so `/setup` opens again. Config is not touched. The sentinel guards
    // against a variable left set in a compose file, and a successful wipe
    // deletes it, so the reset happens once.
    let reset_auth_env = std::env::var("RYOKAN_RESET_AUTH").ok();
    let reset_auth_flag = reset_auth_flag(reset_auth_env.as_deref());
    if reset_auth_flag == ResetAuthFlag::Unreadable {
        tracing::warn!(
            "RYOKAN_RESET_AUTH is set to a value Ryokan does not read as on or off; \
             not resetting auth. Use 1 to reset."
        );
    }
    let reset_auth_requested =
        reset_auth_flag == ResetAuthFlag::On || std::env::args().any(|a| a == "--reset-auth");
    if reset_auth_requested {
        let sentinel = services::paths::reset_auth_sentinel();
        if sentinel.exists() {
            tracing::warn!(
                "RYOKAN_RESET_AUTH is set and {} is present; wiping users and sessions.",
                sentinel.display()
            );
            match models::user::reset_all(&db).await {
                Ok(()) => match std::fs::remove_file(&sentinel) {
                    Ok(()) => tracing::warn!(
                        "Auth reset; removed {}. Create a new admin account at /setup, \
                         then unset RYOKAN_RESET_AUTH.",
                        sentinel.display()
                    ),
                    Err(e) => tracing::error!(
                        "Auth reset, but {} could not be removed ({e}). Delete it by hand: \
                         while it exists, every restart with RYOKAN_RESET_AUTH set wipes \
                         the admin account again.",
                        sentinel.display()
                    ),
                },
                Err(e) => tracing::error!("reset_all failed: {e}"),
            }
        } else {
            tracing::warn!(
                "RYOKAN_RESET_AUTH is set but {} is missing; refusing to reset auth. \
                 See /forgot-password for the recovery recipe.",
                sentinel.display()
            );
        }
    }

    // Warm the bcrypt dummy hash: a first unknown-username login paying an
    // extra ~50 ms would be a timing side channel.
    let _ = tokio::task::spawn_blocking(models::user::warm_timing_equalizer).await;

    // Load (or on first run create) the encryption key at boot. A key that
    // can't be loaded stops the boot: the panic would otherwise end only
    // the blocking task, and every OAuth token read would fail.
    if tokio::task::spawn_blocking(services::crypto::warm_key)
        .await
        .is_err()
    {
        tracing::error!("Encryption key failed to load (the reason is above); not starting");
        std::process::exit(1);
    }

    // A CF row that fails to parse is logged and skipped, never fatal.
    let cf_cache: CompiledCfCache = Arc::new(RwLock::new(Arc::new(
        custom_formats::load_compiled_cfs(&db).await,
    )));

    // So a restart doesn't ask releases.moe about every library series.
    services::auto_search::seadex_warm_cache_from_db(&db).await;

    services::theme::load(&db).await;

    let users_exist_initial = models::user::has_users(&db).await.unwrap_or(false);
    let users_exist = Arc::new(std::sync::atomic::AtomicBool::new(users_exist_initial));

    // An indexer that fails to build is logged and dropped; the rest work.
    let indexers = services::indexers::rebuild_cache(&db).await;

    let download_clients: ryokan::DownloadClientsCache =
        Arc::new(RwLock::new(Arc::new(ryokan::DownloadClientPool::default())));
    let state = AppState {
        db: db.clone(),
        download_clients: download_clients.clone(),
        jellyfin: Arc::new(RwLock::new(None)),
        custom_formats: cf_cache,
        indexers,
        progress: ProgressRegistry::new(),
        users_exist,
        interactive_search_cache: services::interactive_search_cache::new(),
        oauth_state: services::oauth_state::new(),
        start_time: services::datetime::now(),
        tasks: services::task_registry::TaskRegistry::new(),
        dc_status_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        notification_providers: services::notifications::empty_cache(),
        import_sessions: services::manual_import::session::new_store(),
    };

    services::download_client::rebuild_clients_cache(&state.download_clients, &db).await;
    // Read `RYOKAN_CUSTOM_SCRIPTS` now so its warning, if any, logs with
    // the rest of startup.
    let _ = services::notifications::script::enabled();
    services::notifications::rebuild_notification_providers_cache(
        &state.notification_providers,
        &db,
    )
    .await;
    handlers::settings::download_clients::log_refused_labels(&state).await;
    if let Ok(Some(config)) = models::config::get_config(&db).await
        && let Some(client) = JellyfinClient::from_config(&config)
    {
        *state.jellyfin.write().await = Some(client);
    }

    // No auth. `csrf_public` still refuses a cross-origin POST to /login
    // or /setup; safe methods pass it.
    let public_routes = Router::new()
        .route(
            "/login",
            get(handlers::auth::login_page).post(handlers::auth::login_submit),
        )
        // A custom theme from `<data dir>/themes`, public because the
        // sign-in page uses it too.
        .route("/themes/{file}", get(handlers::themes::custom_css))
        .route(
            "/setup",
            get(handlers::auth::setup_page).post(handlers::auth::setup_submit),
        )
        // The recovery recipe, readable by a locked-out user.
        .route(
            "/forgot-password",
            get(handlers::auth::forgot_password_page),
        )
        .layer(middleware::from_fn(handlers::auth::csrf_public));

    // Cookie auth.
    let protected_routes = Router::new()
        .route("/", get(handlers::library::pages::index))
        .route(
            "/library/review",
            get(handlers::library::pages::needs_review_page),
        )
        .route("/library/recycle", get(handlers::library::recycle::page))
        // Add New: the add-series search as a page under Library, and
        // the top bar search box's dropdown (an HTML fragment).
        .route("/library/add", get(handlers::library::shell::add_page))
        .route("/shell/search", get(handlers::library::shell::search))
        // Manual import wizard. Form posts and server render; a group's
        // controls swap its one card via htmx.
        .route(
            "/library/import",
            get(handlers::system::manual_import::page).post(handlers::system::manual_import::start),
        )
        // The wizard's old address, redirected for bookmarks.
        .route(
            "/system/import",
            get(handlers::system::manual_import::moved),
        )
        // The folder picker behind the start form's Browse button.
        .route(
            "/library/import/browse",
            post(handlers::system::manual_import::browse),
        )
        // Take a folder off the start page's "Scanned before" list.
        .route(
            "/library/import-folders/{id}/delete",
            post(handlers::system::manual_import::forget_folder),
        )
        .route(
            "/library/import/{session_id}/bulk",
            post(handlers::system::manual_import::bulk_action),
        )
        .route(
            "/library/import/{session_id}/group/{idx}",
            post(handlers::system::manual_import::group_action),
        )
        .route(
            "/library/import/{session_id}/group/{idx}/candidates",
            get(handlers::system::manual_import::picker_candidates),
        )
        .route(
            "/library/import/{session_id}/discard",
            post(handlers::system::manual_import::discard),
        )
        .route(
            "/library/import/{session_id}/confirm",
            post(handlers::system::manual_import::confirm),
        )
        .route(
            "/library/import/{session_id}/cancel",
            post(handlers::system::manual_import::cancel),
        )
        .route(
            "/api/library/recycle/empty",
            post(handlers::library::recycle::empty),
        )
        .route(
            "/api/library/recycle/{entry_id}/restore",
            post(handlers::library::recycle::restore),
        )
        .route(
            "/api/library/recycle/{entry_id}/purge",
            post(handlers::library::recycle::purge_entry),
        )
        .route(
            "/series/{anilist_id}",
            get(handlers::library::pages::series_detail),
        )
        .route("/search", get(handlers::search::search_page))
        .route(
            "/api/anilist/search",
            get(handlers::library::search::anilist_search),
        )
        // These three also answer a scoped API key
        // (`scoped_auth::KEYED_ROUTES`).
        .route("/api/library", get(handlers::library::crud::library_list))
        .route(
            "/api/library/add",
            post(handlers::library::crud::add_series),
        )
        .route(
            "/api/library/contains",
            get(handlers::library::crud::library_contains),
        )
        .route(
            "/api/library/remove",
            post(handlers::library::crud::remove_series),
        )
        .route(
            "/api/library/reconcile-fallbacks",
            post(handlers::library::crud::reconcile_fallbacks),
        )
        .route(
            "/api/series/{anilist_id}",
            get(handlers::library::search::api_series_detail),
        )
        .route(
            "/api/library/folder",
            post(handlers::library::crud::set_folder),
        )
        .route(
            "/api/library/refresh",
            post(handlers::library::crud::refresh_series),
        )
        .route(
            "/api/library/monitoring",
            post(handlers::library::crud::set_monitoring),
        )
        .route(
            "/api/library/episode-monitoring",
            post(handlers::library::crud::set_episode_monitoring),
        )
        .route(
            "/api/library/allow-upgrades",
            post(handlers::library::crud::set_allow_upgrades),
        )
        .route(
            "/api/library/allow-pt-upgrades",
            post(handlers::library::crud::set_allow_pt_upgrades),
        )
        .route(
            "/api/library/search-overrides",
            post(handlers::library::crud::set_search_overrides),
        )
        .route(
            "/api/library/manual-override",
            post(handlers::library::crud::set_manual_override),
        )
        .route(
            "/api/library/bulk-manual-override",
            post(handlers::library::crud::bulk_manual_override),
        )
        .route(
            "/api/library/reclassify-episode",
            post(handlers::library::crud::reclassify_episode),
        )
        .route(
            "/api/library/bulk/monitor",
            post(handlers::library::bulk::bulk_monitor),
        )
        .route(
            "/api/library/bulk/delete",
            post(handlers::library::bulk::bulk_delete),
        )
        .route(
            "/api/library/bulk/refresh",
            post(handlers::library::bulk::bulk_refresh),
        )
        // Scoped API keys, managed with a session only.
        .route(
            "/api/api-keys",
            get(handlers::api_keys::list).post(handlers::api_keys::create),
        )
        .route(
            "/api/api-keys/{id}/toggle",
            post(handlers::api_keys::toggle),
        )
        .route("/api/api-keys/{id}/reveal", get(handlers::api_keys::reveal))
        .route(
            "/api/api-keys/{id}/delete",
            post(handlers::api_keys::delete),
        )
        // The Settings tab's own actions: the same handlers, answered
        // as HTML (the cards partial) for htmx to swap in.
        .route(
            "/settings/api-keys/create",
            post(handlers::api_keys::ui_create),
        )
        .route(
            "/settings/api-keys/{id}/toggle",
            post(handlers::api_keys::ui_toggle),
        )
        .route(
            "/settings/api-keys/{id}/delete",
            post(handlers::api_keys::ui_delete),
        )
        .route(
            "/api/series/{anilist_id}/auto-search",
            post(handlers::library::search::auto_search_series),
        )
        .route(
            "/api/series/{anilist_id}/auto-search/{episode_number}",
            post(handlers::library::search::auto_search_episode),
        )
        .route(
            "/api/series/{anilist_id}/search-batch",
            post(handlers::library::search::search_batch_releases),
        )
        .route(
            "/api/series/{anilist_id}/interactive-search/{episode_number}",
            get(handlers::library::search::interactive_search_episode),
        )
        .route(
            "/api/series/{anilist_id}/interactive-search-batch",
            get(handlers::library::search::interactive_search_batches),
        )
        .route(
            "/api/series/{anilist_id}/interactive-search-episodes",
            get(handlers::library::search::interactive_search_episodes),
        )
        .route(
            "/api/series/{anilist_id}/grab/{episode_number}",
            post(handlers::library::search::grab_interactive_result),
        )
        .route(
            "/api/series/{anilist_id}/grab-batch",
            post(handlers::library::search::grab_batch_result),
        )
        .route(
            "/api/series/{anilist_id}/delete-file/{episode_number}",
            post(handlers::library::episodes::delete_episode_file),
        )
        .route(
            "/api/series/{anilist_id}/cancel-pending/{episode_number}",
            post(handlers::library::episodes::cancel_pending_episode),
        )
        .route(
            "/api/series/{anilist_id}/grab-history/{episode_number}",
            get(handlers::library::episodes::get_episode_grab_history),
        )
        .route(
            "/api/series/{anilist_id}/mark-failed/{episode_number}",
            post(handlers::library::episodes::mark_episode_failed),
        )
        .route(
            "/api/series/{anilist_id}/download-progress",
            get(handlers::library::episodes::episode_download_progress),
        )
        .route(
            "/api/series/{anilist_id}/episodes",
            get(handlers::library::episodes::series_episodes_json),
        )
        .route(
            "/api/library/folders",
            get(handlers::library::crud::list_folders),
        )
        .route("/api/grab", post(handlers::search::grab_release))
        // Interactive file picker.
        .route("/api/grab/preview", post(handlers::grab::grab_preview))
        .route(
            "/api/grab/preview/{preview_id}",
            get(handlers::grab::grab_preview_status),
        )
        .route(
            "/api/grab/heartbeat/{preview_id}",
            post(handlers::grab::grab_heartbeat),
        )
        .route(
            "/api/grab/selection/{preview_id}",
            post(handlers::grab::grab_selection),
        )
        .route("/api/grab/confirm", post(handlers::grab::grab_confirm))
        .route("/api/grab/cancel", post(handlers::grab::grab_cancel))
        // Answers a key with the `search` scope too.
        .route("/api/search/page", get(handlers::search::search_page_api))
        // The download queue as JSON; the Activity page uses
        // `/downloads/queue`.
        .route("/api/torrents", get(handlers::search::get_torrents))
        .route("/downloads", get(handlers::downloads::downloads_page))
        // The queue's rows, for the page's five-second poll.
        .route(
            "/downloads/queue",
            get(handlers::downloads::downloads_queue),
        )
        .route(
            "/api/downloads/pause",
            post(handlers::downloads::api_pause_torrent),
        )
        .route(
            "/api/downloads/resume",
            post(handlers::downloads::api_resume_torrent),
        )
        .route(
            "/api/downloads/delete",
            post(handlers::downloads::api_delete_torrent),
        )
        .route(
            "/api/downloads/blocklist/remove",
            post(handlers::downloads::api_blocklist_remove),
        )
        .route(
            "/api/library/misgrabs/{id}/restore",
            post(handlers::library::misgrabs::restore_misgrab),
        )
        .route(
            "/api/library/misgrabs/{id}/dismiss",
            post(handlers::library::misgrabs::dismiss_misgrab),
        )
        .route(
            "/settings",
            get(handlers::settings::settings_page).post(handlers::settings::settings_submit),
        )
        // First-run library step; `/setup` sends a new account here.
        .route(
            "/setup/library",
            get(handlers::settings::setup_library::setup_library_page)
                .post(handlers::settings::setup_library::setup_library_submit),
        )
        // Each Settings tab posts only its own fields to its own route.
        // The `/settings` POST above is the old all-fields endpoint.
        .route(
            "/settings/general",
            post(handlers::settings::settings_general_submit),
        )
        .route(
            "/settings/general/media-root/accept",
            post(handlers::settings::settings_media_root_accept),
        )
        // Naming template preview. Saves nothing.
        .route(
            "/api/settings/naming-preview",
            post(handlers::settings::naming::naming_preview),
        )
        // Backup and restore: session only, never a key, because a backup
        // holds the encryption key and every stored password. The upload
        // is a raw gzip body streamed to disk, so that one route lifts the
        // 2 MB body limit.
        .route(
            "/api/backup/download",
            get(handlers::system::backup::api_backup_download),
        )
        .route(
            "/api/backup/run",
            post(handlers::system::backup::api_backup_run),
        )
        .route(
            "/api/tasks/backup",
            post(handlers::system::backup::api_backup_run),
        )
        .route(
            "/system/backup/run",
            post(handlers::system::backup::backup_run_form),
        )
        .route(
            "/api/backup/files/{name}",
            get(handlers::system::backup::api_backup_file),
        )
        .route(
            "/api/backup/files/{name}/delete",
            post(handlers::system::backup::backup_file_delete),
        )
        .route(
            "/api/restore/upload",
            post(handlers::system::backup::api_restore_upload).layer(
                axum::extract::DefaultBodyLimit::max(services::backup::MAX_UPLOAD_BYTES as usize),
            ),
        )
        .route(
            "/api/restore/cancel",
            post(handlers::system::backup::restore_cancel),
        )
        .route(
            "/settings/quality",
            post(handlers::settings::settings_quality_submit),
        )
        .route(
            "/settings/integrations",
            post(handlers::settings::settings_integrations_submit),
        )
        // AniList and MAL linking: `start` sends the user to the
        // provider, `submit` takes the pasted token or code.
        .route(
            "/settings/oauth/anilist/start",
            get(handlers::oauth::anilist_start),
        )
        .route(
            "/settings/oauth/anilist/submit",
            post(handlers::oauth::anilist_submit),
        )
        .route("/settings/oauth/mal/start", get(handlers::oauth::mal_start))
        .route(
            "/settings/oauth/mal/submit",
            post(handlers::oauth::mal_submit),
        )
        .route("/settings/oauth/unlink", post(handlers::oauth::unlink))
        .route(
            "/settings/sync-exclusions/{id}/delete",
            post(handlers::settings::sync_exclusion_delete),
        )
        .route("/settings/oauth/sync-now", post(handlers::oauth::sync_now))
        .route(
            "/settings/groups",
            post(handlers::settings::settings_groups_upsert),
        )
        .route(
            "/settings/groups/delete",
            post(handlers::settings::settings_groups_delete),
        )
        .route(
            "/settings/custom-formats/upsert",
            post(handlers::settings::custom_formats::settings_custom_formats_upsert),
        )
        .route(
            "/settings/custom-formats/delete",
            post(handlers::settings::custom_formats::settings_custom_formats_delete),
        )
        .route(
            "/settings/indexers/upsert",
            post(handlers::settings::indexers::settings_indexers_upsert),
        )
        .route(
            "/settings/indexers/delete",
            post(handlers::settings::indexers::settings_indexers_delete),
        )
        .route(
            "/settings/indexers/section",
            get(handlers::settings::indexers::settings_indexers_section),
        )
        .route(
            "/settings/indexers/add-form",
            get(handlers::settings::indexers::settings_indexers_add_form),
        )
        .route(
            "/settings/indexers/{id}/edit-form",
            get(handlers::settings::indexers::settings_indexers_edit_form),
        )
        .route(
            "/settings/indexers/nyaa",
            post(handlers::settings::indexers::settings_indexers_nyaa_save),
        )
        .route(
            "/settings/indexers/nyaa/edit-form",
            get(handlers::settings::indexers::settings_indexers_nyaa_form),
        )
        .route(
            "/settings/indexers/test-rss",
            post(handlers::settings::indexers::settings_indexers_test_rss),
        )
        .route(
            "/api/indexers/test",
            post(handlers::settings::indexers::settings_indexers_test_stateless),
        )
        .route(
            "/settings/direct-rss-feeds/upsert",
            post(handlers::settings::direct_rss_feeds::settings_direct_rss_feeds_upsert),
        )
        .route(
            "/settings/direct-rss-feeds/delete",
            post(handlers::settings::direct_rss_feeds::settings_direct_rss_feeds_delete),
        )
        .route(
            "/settings/direct-rss-feeds/test",
            post(handlers::settings::direct_rss_feeds::settings_direct_rss_feeds_test),
        )
        .route(
            "/settings/download-clients/upsert",
            post(handlers::settings::download_clients::settings_download_clients_upsert),
        )
        .route(
            "/settings/download-clients/delete",
            post(handlers::settings::download_clients::settings_download_clients_delete),
        )
        .route(
            "/settings/download-clients/set-default",
            post(handlers::settings::download_clients::settings_download_clients_set_default),
        )
        .route(
            "/api/download-clients/test",
            post(handlers::settings::download_clients::settings_download_clients_test),
        )
        // Sends a test event to one provider and returns the receiver's
        // status and body.
        .route(
            "/api/notifications/{id}/test",
            post(handlers::notifications::test_provider),
        )
        // Notification providers. Upsert and delete rebuild the provider
        // cache themselves.
        .route(
            "/system/notifications/upsert",
            post(handlers::system::notifications::notifications_upsert),
        )
        .route(
            "/system/notifications/delete",
            post(handlers::system::notifications::notifications_delete),
        )
        .route(
            "/system/notifications/{id}/edit-form",
            get(handlers::system::notifications::notifications_edit_form),
        )
        .route(
            "/system/notifications/section",
            get(handlers::system::notifications::notifications_section),
        )
        .route(
            "/system/notifications/add-form",
            get(handlers::system::notifications::notifications_add_form),
        )
        .route(
            "/api/download-clients/section",
            get(handlers::settings::download_clients::settings_download_clients_section),
        )
        .route(
            "/settings/download-clients/{id}/edit-form",
            get(handlers::settings::download_clients::settings_download_clients_edit_form),
        )
        .route(
            "/api/download-clients/add-form",
            get(handlers::settings::download_clients::settings_download_clients_add_form),
        )
        .route(
            "/api/download-clients/{id}/status",
            get(handlers::settings::download_clients::settings_download_clients_status),
        )
        .route(
            "/settings/autobrr/regenerate-key",
            post(handlers::settings::autobrr_key::settings_autobrr_regenerate_key),
        )
        // 256 KiB is plenty for CF JSON (the whole TRaSH anime set is
        // ~70 KiB) and bounds the payload the collision review page echoes
        // back in a hidden field.
        .route(
            "/settings/custom-formats/import",
            post(handlers::settings::custom_formats::settings_custom_formats_import)
                .layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/settings/custom-formats/import-resolve",
            post(handlers::settings::custom_formats::settings_custom_formats_import_resolve)
                .layer(DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/settings/custom-formats/install-defaults",
            post(handlers::settings::custom_formats::settings_custom_formats_install_defaults),
        )
        .route(
            "/settings/custom-formats/reset-defaults",
            post(handlers::settings::custom_formats::settings_custom_formats_reset_defaults),
        )
        .route(
            "/settings/custom-formats/export",
            get(handlers::settings::custom_formats::settings_custom_formats_export),
        )
        .route(
            "/api/custom-formats/test",
            post(handlers::settings::custom_formats::settings_custom_formats_test),
        )
        .route(
            "/api/jellyfin/test",
            post(handlers::settings::jellyfin_test),
        )
        .route("/api/health", get(handlers::settings::api_health))
        .route(
            "/api/jellyfin/refresh",
            post(handlers::settings::jellyfin_refresh),
        )
        .route(
            "/system",
            get(handlers::system::system_page).post(handlers::system::debug_settings_submit),
        )
        .route(
            "/system/health/check",
            post(handlers::system::health_check_form),
        )
        .route("/api/rss/sync", post(handlers::system::api_rss_sync))
        .route(
            "/api/rss/clear-history",
            post(handlers::system::api_rss_clear_history),
        )
        .route(
            "/api/tasks/metadata-refresh",
            post(handlers::system::api_force_metadata_refresh),
        )
        .route(
            "/api/tasks/airing-refresh",
            post(handlers::system::api_force_airing_refresh),
        )
        .route(
            "/api/tasks/cleanup",
            post(handlers::system::api_force_cleanup),
        )
        .route(
            "/api/tasks/post-processing",
            post(handlers::system::api_force_post_processing),
        )
        .route(
            "/api/tasks/library-classify",
            post(handlers::system::api_force_library_classify),
        )
        .route(
            "/api/tasks/upgrade-search",
            post(handlers::system::api_force_upgrade_search),
        )
        .route(
            "/api/tasks/external-sync",
            post(handlers::system::api_force_external_sync),
        )
        .route(
            "/api/system/rebuild-anilist-cache",
            post(handlers::system::api_rebuild_cached_metadata),
        )
        .route(
            "/api/system/reload-anibridge",
            post(handlers::system::api_anibridge_reload),
        )
        .route("/api/system/tasks", get(handlers::system::api_system_tasks))
        // The calendar page; the iCal feed is in `calendar_routes`.
        .route("/calendar", get(handlers::calendar::page))
        .route("/wanted", get(handlers::wanted::page))
        .route("/wanted/search-menu", get(handlers::wanted::search_menu))
        .route("/api/wanted/search", post(handlers::wanted::search))
        .route("/api/logs/poll", get(handlers::system::api_logs_poll))
        // The same entries as table rows, for the Logs tab's live poll.
        .route("/system/logs/rows", get(handlers::system::logs_rows))
        .route("/api/logs/clear", post(handlers::system::api_logs_clear))
        .route("/api/logs/export", get(handlers::system::api_logs_export))
        .route("/api/logs/client", post(handlers::system::api_logs_client))
        .route(
            "/api/progress/{job_id}",
            get(handlers::progress::poll_progress),
        )
        .route(
            "/api/progress/{job_id}/stream",
            get(handlers::progress::stream_progress),
        )
        .route("/media/art/{cache_key}", get(handlers::media::artwork))
        // POST so `require_auth`'s same-origin check covers it: as a GET,
        // any site could log the user out with a link (SameSite=Lax sends
        // the cookie on top-level navigations).
        .route("/logout", post(handlers::auth::logout))
        // Behind auth: the OpenAPI document is a complete map of the
        // application for any scanner.
        .merge(SwaggerUi::new("/api-docs").url("/api-docs/openapi.json", api_doc()))
        .layer(middleware::from_fn(
            handlers::response_layers::health_after_settings,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::auth::require_auth,
        ));

    // Sonarr v3 shim for Seerr, authenticated by API key, not cookie.
    let sonarr_routes = Router::new()
        .route(
            "/api/v3/system/status",
            get(handlers::sonarr_compat::system_status),
        )
        .merge(aliased(
            &["/api/v3/qualityprofile", "/api/v3/qualityProfile"],
            get(handlers::sonarr_compat::quality_profiles),
        ))
        .merge(aliased(
            &["/api/v3/rootfolder", "/api/v3/rootFolder"],
            get(handlers::sonarr_compat::root_folders),
        ))
        .merge(aliased(
            &["/api/v3/languageprofile", "/api/v3/languageProfile"],
            get(handlers::sonarr_compat::language_profiles),
        ))
        .route(
            "/api/v3/tag",
            get(handlers::sonarr_compat::list_tags).post(handlers::sonarr_compat::create_tag),
        )
        .merge(aliased(
            &["/api/v3/downloadclient", "/api/v3/downloadClient"],
            get(handlers::sonarr_compat::list_download_clients),
        ))
        .route(
            "/api/v3/series",
            get(handlers::sonarr_compat::list_series)
                .post(handlers::sonarr_compat::add_series)
                .put(handlers::sonarr_compat::update_series),
        )
        .route(
            "/api/v3/series/{id}",
            get(handlers::sonarr_compat::get_series),
        )
        .route(
            "/api/v3/series/lookup",
            get(handlers::sonarr_compat::series_lookup),
        )
        .route(
            "/api/v3/command",
            post(handlers::sonarr_compat::execute_command),
        )
        // Seerr's download-sync job reads this every minute.
        .route("/api/v3/queue", get(handlers::sonarr_compat::queue))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::sonarr_compat::require_api_key,
        ));

    // Radarr v3 shim for anime movies, under the URL base `/radarr` that
    // Seerr is configured with.
    let radarr_routes = Router::new()
        .route(
            "/radarr/api/v3/system/status",
            get(handlers::radarr_compat::system_status),
        )
        .merge(aliased(
            &[
                "/radarr/api/v3/qualityprofile",
                "/radarr/api/v3/qualityProfile",
            ],
            get(handlers::radarr_compat::quality_profiles),
        ))
        .merge(aliased(
            &["/radarr/api/v3/rootfolder", "/radarr/api/v3/rootFolder"],
            get(handlers::radarr_compat::root_folders),
        ))
        .route(
            "/radarr/api/v3/tag",
            get(handlers::radarr_compat::list_tags).post(handlers::radarr_compat::create_tag),
        )
        .merge(aliased(
            &[
                "/radarr/api/v3/downloadclient",
                "/radarr/api/v3/downloadClient",
            ],
            get(handlers::radarr_compat::list_download_clients),
        ))
        .route(
            "/radarr/api/v3/movie",
            get(handlers::radarr_compat::list_movies)
                .post(handlers::radarr_compat::add_movie)
                .put(handlers::radarr_compat::update_movie),
        )
        .route(
            "/radarr/api/v3/movie/{id}",
            get(handlers::radarr_compat::get_movie),
        )
        .route(
            "/radarr/api/v3/movie/lookup",
            get(handlers::radarr_compat::movie_lookup),
        )
        .route(
            "/radarr/api/v3/command",
            post(handlers::radarr_compat::execute_command),
        )
        .route("/radarr/api/v3/queue", get(handlers::radarr_compat::queue))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::radarr_compat::require_api_key,
        ));

    // autobrr webhook, outside cookie auth: the handler checks its own key
    // (`X-Api-Key` or `?apikey=`) rather than a middleware.
    let webhook_routes = Router::new()
        .route(
            "/api/webhook/autobrr",
            post(handlers::webhook::autobrr::webhook_autobrr),
        )
        .with_state(state.clone());

    // iCal feed, authenticated by a scoped key: calendar apps can't carry
    // cookies.
    let calendar_routes = Router::new()
        .route("/api/calendar.ics", get(handlers::calendar::ical_feed))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::scoped_auth::require_calendar_scope,
        ))
        .with_state(state.clone());

    let compression = handlers::response_layers::compression();

    // An hour, for the favicon. `/static` gets a year (immutable) for a
    // URL with this process's `?v=` stamp and an hour otherwise
    // (`apply_static_cache_control`). With no header, browsers revalidate
    // on every navigation.
    let static_cache_control = SetResponseHeaderLayer::if_not_present(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    let static_service = handlers::response_layers::static_files("static");
    // For dashboards and bookmark tools that ask for `/favicon.ico`
    // without reading a page. No session, like `/static`.
    let favicon_service = ServeFile::new("static/icons/favicon.ico");

    let mut browser_routes = Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .route_service(
            "/favicon.ico",
            tower::ServiceBuilder::new()
                .layer(static_cache_control)
                .service(favicon_service),
        )
        .nest_service(
            "/static",
            tower::ServiceBuilder::new()
                .layer(axum::middleware::from_fn(
                    handlers::response_layers::apply_static_cache_control,
                ))
                .service(static_service),
        );
    // Opt-in DNS-rebinding defense (`handlers::host_check`). Browser
    // routes only: the API-key routes below are called by other services
    // by name and carry a key a rebinding page doesn't have.
    if let Some(check) = handlers::host_check::HostCheck::from_env() {
        browser_routes = browser_routes.layer(axum::middleware::from_fn_with_state(
            check,
            handlers::host_check::apply,
        ));
    }

    let app = Router::new()
        .merge(browser_routes)
        .merge(sonarr_routes)
        .merge(radarr_routes)
        .merge(calendar_routes)
        .merge(webhook_routes)
        .fallback(handlers::responses::not_found)
        .layer(compression)
        .layer(axum::middleware::from_fn_with_state(
            handlers::security_headers::SecurityHeaders::from_env(),
            handlers::security_headers::apply,
        ))
        .with_state(state.clone());

    let addr = std::env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8978".to_string());
    let listener = no_delay(
        tokio::net::TcpListener::bind(&addr)
            .await
            .expect("Failed to bind"),
    );

    tracing::info!("Ryokan listening on {}", addr);

    // Orderly stop (`services::shutdown`). Installed before anything
    // long-running starts, and fatal on failure: half-installed handlers
    // would swallow a stop signal.
    let stop_signals = StopSignals::install().expect("Failed to listen for stop signals");
    tokio::spawn(stop_signals.watch());
    let shutdown_db = state.db.clone();

    // Task definitions for the System page's Scheduled Tasks.
    let _ = models::scheduled_tasks::touch_definition(
        &db,
        "rss_sync",
        "RSS sync",
        "Every N minutes",
        false,
    )
    .await;
    let _ = models::scheduled_tasks::touch_definition(
        &db,
        "metadata_refresh",
        "Metadata refresh",
        "Every 12 hours",
        true,
    )
    .await;
    // Its own key, so a manual rebuild doesn't overwrite the periodic
    // refresh's history.
    let _ = models::scheduled_tasks::touch_definition(
        &db,
        "metadata_rebuild",
        "Metadata cache rebuild",
        "Manual",
        false,
    )
    .await;
    let _ =
        models::scheduled_tasks::touch_definition(&db, "cleanup", "Cleanup", "Every 1 hour", true)
            .await;
    let _ = models::scheduled_tasks::touch_definition(
        &db,
        "post_processing",
        "Post-processing",
        "Every 1 minute",
        false,
    )
    .await;
    let upgrade_enabled = models::config::get_config(&db)
        .await
        .ok()
        .flatten()
        .map(|c| c.upgrade_search_enabled)
        .unwrap_or(false);
    let _ = models::scheduled_tasks::touch_definition(
        &db,
        "upgrade_search",
        "Quality upgrade search",
        "Every 24 hours",
        upgrade_enabled,
    )
    .await;
    let _ = models::scheduled_tasks::touch_definition(
        &db,
        "anibridge_refresh",
        "Anibridge mappings refresh",
        "Every 24 hours",
        true,
    )
    .await;
    let _ = models::scheduled_tasks::touch_definition(
        &db,
        "airing_refresh",
        "Episode air-date refresh",
        "Every 12 hours",
        true,
    )
    .await;
    let _ = models::scheduled_tasks::touch_definition(
        &db,
        "library_classify",
        "Library classify sweep",
        "Every 6 hours",
        true,
    )
    .await;

    // Load the anibridge mappings now, so the first Seerr request doesn't
    // wait for the download; then store the split offset of any library
    // series that continues its MAL entry, and the TVDB season any other
    // series starts part-way into (cache only). Then finish the adds the
    // last stop cut short, which read the mappings. `expect_mappings`
    // runs before any task, so `services::own_season` treats the tables
    // as unknown, not empty, until they arrive.
    services::anibridge::expect_mappings();
    {
        let db = db.clone();
        let state = state.clone();
        tokio::spawn(async move {
            if services::anibridge::ensure_loaded().await {
                services::metadata_sync::apply_split_offsets(&db).await;
                services::metadata_sync::apply_tag_seasons(&db).await;
            }
            release_free_memory().await;
            drop(services::library_add::resume_hydration(&state).await);
        });
    }

    services::logger::info(
        &db,
        models::log::LogCategory::System,
        "Ryokan started",
        &format!("Listening on {}", addr),
    )
    .await;

    // RSS sync.
    {
        let rss_state = state.clone();
        tokio::spawn(async move {
            let registry = rss_state.tasks.clone();
            supervise(&registry, "rss_sync", move || {
                let inner_state = rss_state.clone();
                async move {
                    let mut interval = services::ticks::every(std::time::Duration::from_secs(60));
                    // From the last recorded run, so a restart doesn't sync
                    // at once. Never run: fire on the first tick.
                    let mut last_run = services::ticks::LastRun::minutes_ago(
                        models::scheduled_tasks::minutes_since_last_finished(
                            &inner_state.db,
                            "rss_sync",
                        )
                        .await
                        .unwrap_or(10_000),
                    );
                    let mut consecutive_errors: i64 = 0;
                    loop {
                        interval.tick().await;

                        let cfg = match models::config::get_config(&inner_state.db).await {
                            Ok(Some(cfg)) => cfg,
                            _ => continue,
                        };

                        let _ = models::scheduled_tasks::touch_definition(
                            &inner_state.db,
                            "rss_sync",
                            "RSS sync",
                            &format!("Every {} minutes", cfg.rss_interval_minutes.clamp(1, 60)),
                            services::rss::scheduled_sync_enabled(&cfg),
                        )
                        .await;
                        if !services::rss::scheduled_sync_enabled(&cfg) {
                            continue;
                        }

                        let every = (cfg.rss_interval_minutes as i64).clamp(1, 60);
                        // After consecutive errors, wait 2^errors intervals (at most 32).
                        let backoff = if consecutive_errors > 0 {
                            every * (1i64 << consecutive_errors.min(5))
                        } else {
                            every
                        };
                        if last_run.minutes() < backoff {
                            continue;
                        }
                        // A manual Sync now is running and stands for this one.
                        if services::rss::is_running() {
                            last_run.starts();
                            continue;
                        }

                        last_run.starts();
                        let _ = models::scheduled_tasks::mark_started(
                            &inner_state.db,
                            "rss_sync",
                            "Automatic RSS sync started",
                        )
                        .await;
                        match services::rss::sync_once(&inner_state, "auto").await {
                            Ok(summary) => {
                                consecutive_errors = 0;
                                let _ = models::scheduled_tasks::mark_finished(
                                    &inner_state.db,
                                    "rss_sync",
                                    "ok",
                                    &summary.detail,
                                )
                                .await;
                            }
                            Err(err) => {
                                consecutive_errors += 1;
                                let _ = models::scheduled_tasks::mark_finished(
                                    &inner_state.db,
                                    "rss_sync",
                                    "error",
                                    &err,
                                )
                                .await;
                                services::logger::error(
                                    &inner_state.db,
                                    models::log::LogCategory::System,
                                    "Auto RSS sync failed",
                                    &format!(
                                        "{} (backoff: {} consecutive errors)",
                                        err, consecutive_errors
                                    ),
                                )
                                .await;
                            }
                        }
                        last_run.ends(every);
                    }
                }
            })
            .await;
        });
    }

    // Metadata refresh, every 12 hours. The first run waits out the rest
    // of the window since the last recorded run, so a restart doesn't
    // repeat an expensive sweep.
    {
        let metadata_db = db.clone();
        let metadata_state = state.clone();
        let task_registry_metadata_refresh = state.tasks.clone();
        tokio::spawn(async move {
            supervise(
                &task_registry_metadata_refresh,
                "metadata_refresh",
                move || {
                    let db = metadata_db.clone();
                    let state = metadata_state.clone();
                    async move {
                        let period = std::time::Duration::from_secs(12 * 60 * 60);
                        let delay = models::scheduled_tasks::duration_until_next_run(
                            &db,
                            "metadata_refresh",
                            period,
                        )
                        .await;
                        tokio::time::sleep(delay).await;
                        loop {
                            let _ = models::scheduled_tasks::mark_started(
                                &db,
                                "metadata_refresh",
                                "Refreshing tracked series metadata",
                            )
                            .await;
                            // Err only when the manual rebuild holds
                            // `METADATA_SWEEP_LOCK`; that sweep covers
                            // this tick's work, so record and move on.
                            let (status, detail) =
                                match services::metadata_sync::refresh_all_series_metadata(&db)
                                    .await
                                {
                                    Ok((refreshed, failed)) => (
                                        if failed > 0 { "warn" } else { "ok" },
                                        format!("{refreshed} series refreshed, {failed} failed"),
                                    ),
                                    Err(busy) => ("warn", busy),
                                };
                            let _ = models::scheduled_tasks::mark_finished(
                                &db,
                                "metadata_refresh",
                                status,
                                &detail,
                            )
                            .await;
                            // The relation caches are fresh: add what
                            // Future Seasons series are waiting for.
                            services::future_seasons::check_all(&state).await;
                            tokio::time::sleep(period).await;
                        }
                    }
                },
            )
            .await;
        });
    }

    // Episode air dates for the calendar (`models::episode_airings`).
    // The first run waits out the window since the last recorded run.
    {
        let airing_db = db.clone();
        let task_registry_airing = state.tasks.clone();
        tokio::spawn(async move {
            supervise(&task_registry_airing, "airing_refresh", move || {
                let db = airing_db.clone();
                async move {
                    let period = services::airing_refresh::REFRESH_INTERVAL;
                    let delay = models::scheduled_tasks::duration_until_next_run(
                        &db,
                        "airing_refresh",
                        period,
                    )
                    .await;
                    tokio::time::sleep(delay).await;
                    loop {
                        // Shared with the manual trigger.
                        let _guard = services::airing_refresh::AIRING_REFRESH_LOCK.lock().await;
                        let _ = models::scheduled_tasks::mark_started(
                            &db,
                            "airing_refresh",
                            "Refreshing episode air dates",
                        )
                        .await;
                        match services::airing_refresh::refresh_all(&db).await {
                            Ok(summary) => {
                                let status = if summary.al_failures > 0 {
                                    "warn"
                                } else {
                                    "ok"
                                };
                                let _ = models::scheduled_tasks::mark_finished(
                                    &db,
                                    "airing_refresh",
                                    status,
                                    &summary.detail(),
                                )
                                .await;
                            }
                            Err(err) => {
                                let _ = models::scheduled_tasks::mark_finished(
                                    &db,
                                    "airing_refresh",
                                    "error",
                                    &err,
                                )
                                .await;
                            }
                        }
                        drop(_guard);
                        tokio::time::sleep(period).await;
                    }
                }
            })
            .await;
        });
    }

    // Scheduled backups. Hourly tick; a run happens when the newest
    // scheduled backup in the folder is older than the cadence, so a
    // restart never adds one and a missed day is caught up. The folder is
    // the state; nothing about the last backup is stored in the database.
    {
        let backup_db = db.clone();
        let task_registry_backup = state.tasks.clone();
        tokio::spawn(async move {
            supervise(&task_registry_backup, "backup", move || {
                let db = backup_db.clone();
                async move {
                    let touch = |db: sqlx::SqlitePool, enabled: bool| async move {
                        let _ = models::scheduled_tasks::touch_definition(
                            &db,
                            "backup",
                            "Backup",
                            "Daily or weekly",
                            enabled,
                        )
                        .await;
                    };
                    let initial = models::config::get_config(&db)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    touch(db.clone(), initial.backup_schedule != "disabled").await;
                    // Let boot settle before the first check.
                    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                    loop {
                        let cfg = models::config::get_config(&db)
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        touch(db.clone(), cfg.backup_schedule != "disabled").await;
                        if let Some(interval) =
                            services::backup::schedule_interval(&cfg.backup_schedule)
                        {
                            let paths = services::backup::BackupPaths::from_env();
                            let dir = paths.backup_dir(&cfg.backup_directory);
                            // Not while another backup runs: marking this
                            // one started and then failing on the lock
                            // would write an error over that run's row.
                            if services::backup::is_due(&dir, interval)
                                && !services::backup::is_running()
                            {
                                let _ = models::scheduled_tasks::mark_started(
                                    &db,
                                    "backup",
                                    "Scheduled backup",
                                )
                                .await;
                                match services::backup::run_to_folder(&db, &paths, &cfg).await {
                                    Ok(run) => {
                                        let detail = format!(
                                            "{} written to {}{}",
                                            run.file_name,
                                            run.dir.display(),
                                            if run.pruned.is_empty() {
                                                String::new()
                                            } else {
                                                format!(", pruned {}", run.pruned.join(", "))
                                            }
                                        );
                                        services::logger::info(
                                            &db,
                                            models::log::LogCategory::System,
                                            "Scheduled backup complete",
                                            &detail,
                                        )
                                        .await;
                                        let _ = models::scheduled_tasks::mark_finished(
                                            &db, "backup", "ok", &detail,
                                        )
                                        .await;
                                    }
                                    // Lost the lock to a backup that started
                                    // in between; that run owns the row.
                                    Err(services::backup::BackupError::Busy) => {}
                                    Err(e) => {
                                        let msg = e.to_string();
                                        services::logger::error(
                                            &db,
                                            models::log::LogCategory::System,
                                            "Scheduled backup failed",
                                            &msg,
                                        )
                                        .await;
                                        let _ = models::scheduled_tasks::mark_finished(
                                            &db, "backup", "error", &msg,
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    }
                }
            })
            .await;
        });
    }

    // Hourly cleanup: logs, RSS decisions, caches, sessions, artwork,
    // recycle bin, leftover temp files.
    {
        let cleanup_db = db.clone();
        let task_registry_cleanup = state.tasks.clone();
        tokio::spawn(async move {
            supervise(&task_registry_cleanup, "cleanup", move || {
                let cleanup_db = cleanup_db.clone();
                async move {
                    let period = std::time::Duration::from_secs(3600);
                    let delay = models::scheduled_tasks::duration_until_next_run(
                        &cleanup_db,
                        "cleanup",
                        period,
                    )
                    .await;
                    tokio::time::sleep(delay).await;
                    loop {
                        let _ = models::scheduled_tasks::mark_started(
                            &cleanup_db,
                            "cleanup",
                            "Pruning logs and RSS decision history",
                        )
                        .await;
                        let mut cleanup_errors = Vec::new();
                        match models::log::cleanup(&cleanup_db, 30).await {
                            Ok(deleted) if deleted > 0 => {
                                tracing::debug!("Cleaned up {} old log entries", deleted);
                            }
                            Err(e) => {
                                cleanup_errors.push(format!("logs: {}", e));
                                tracing::error!("Log cleanup failed: {}", e);
                            }
                            _ => {}
                        }
                        // Grabbed decisions are kept forever.
                        match models::rss::cleanup_old_decisions(&cleanup_db, 30).await {
                            Ok(deleted) if deleted > 0 => {
                                tracing::debug!("Cleaned up {} old RSS decisions", deleted);
                            }
                            Err(e) => {
                                cleanup_errors.push(format!("rss: {}", e));
                                tracing::error!("RSS decision cleanup failed: {}", e);
                            }
                            _ => {}
                        }
                        // `cached_at` moves only on a live fetch, so this drops rows
                        // not fetched in 90 days; a later need fetches again.
                        match models::nyaa_description_cache::cleanup(&cleanup_db, 90).await {
                            Ok(deleted) if deleted > 0 => {
                                tracing::debug!(
                                    "Cleaned up {} old nyaa description cache rows",
                                    deleted
                                );
                            }
                            Err(e) => {
                                cleanup_errors.push(format!("nyaa_description_cache: {}", e));
                                tracing::error!("Nyaa description cache cleanup failed: {}", e);
                            }
                            _ => {}
                        }
                        // Keyed by path, so a deleted or renamed file's row is only
                        // ever dropped here. A live file is probed again.
                        match models::media_probe_cache::cleanup(&cleanup_db, 90).await {
                            Ok(deleted) if deleted > 0 => {
                                tracing::debug!(
                                    "Cleaned up {} old media probe cache rows",
                                    deleted
                                );
                            }
                            Err(e) => {
                                cleanup_errors.push(format!("media_probe_cache: {}", e));
                                tracing::error!("Media probe cache cleanup failed: {}", e);
                            }
                            _ => {}
                        }
                        match models::artwork_cache::cleanup_orphans(&cleanup_db, 7).await {
                            Ok((refs, blobs)) if refs > 0 || blobs > 0 => {
                                tracing::debug!(
                                    "Cleaned up {} orphan artwork refs and {} orphan blobs",
                                    refs,
                                    blobs
                                );
                            }
                            Err(e) => {
                                cleanup_errors.push(format!("artwork_cache: {}", e));
                                tracing::error!("Artwork cleanup failed: {}", e);
                            }
                            _ => {}
                        }
                        // 7 days, the cookie's Max-Age; validation already refuses
                        // older rows, this only keeps the table bounded.
                        match models::session::cleanup(&cleanup_db, 7).await {
                            Ok(deleted) if deleted > 0 => {
                                tracing::debug!("Cleaned up {} expired session rows", deleted);
                            }
                            Err(e) => {
                                cleanup_errors.push(format!("sessions: {}", e));
                                tracing::error!("Session cleanup failed: {}", e);
                            }
                            _ => {}
                        }
                        // Login devices unused for 400 days (`models::login_device`).
                        if let Err(e) = models::login_device::cleanup(&cleanup_db).await {
                            cleanup_errors.push(format!("login devices: {}", e));
                            tracing::error!("Login device cleanup failed: {}", e);
                        }
                        // A login only prunes the keys it touches; this drops the
                        // idle ones.
                        handlers::auth::sweep_login_failures();
                        let cleanup_cfg = models::config::get_config(&cleanup_db)
                            .await
                            .ok()
                            .flatten();
                        // Date folders older than `recycle_bin_age_days` (0: never).
                        if let Some(cfg) = cleanup_cfg
                            .as_ref()
                            .filter(|c| !c.recycle_bin_path.trim().is_empty())
                        {
                            match services::recycle::purge_old(
                                &cfg.recycle_bin_path,
                                cfg.recycle_bin_age_days,
                            )
                            .await
                            {
                                Ok(report) => {
                                    if report.entries > 0 || report.date_dirs > 0 {
                                        services::logger::info(
                                            &cleanup_db,
                                            models::log::LogCategory::System,
                                            &format!(
                                                "Recycle bin purge removed {} entr{} ({})",
                                                report.entries,
                                                if report.entries == 1 { "y" } else { "ies" },
                                                services::recycle::human_bytes(report.bytes)
                                            ),
                                            &format!(
                                                "age_days={} date_dirs={} bytes={}",
                                                cfg.recycle_bin_age_days,
                                                report.date_dirs,
                                                report.bytes
                                            ),
                                        )
                                        .await;
                                    }
                                    if let Some(left) = report.left {
                                        tracing::warn!("Recycle bin purge could not delete {left}");
                                        cleanup_errors.push(format!(
                                            "recycle purge: could not delete {left}"
                                        ));
                                    }
                                }
                                Err(e) => {
                                    cleanup_errors.push(format!("recycle purge: {}", e));
                                    tracing::error!("Recycle bin purge failed: {}", e);
                                }
                            }
                        }
                        // An import that died mid-copy leaves `<dest>.ryokan-tmp`
                        // or `.<name>.ryokan-new` behind. The sweep runs under both
                        // import locks and skips the hour when an import is running.
                        if let Some(cfg) = cleanup_cfg
                            .as_ref()
                            .filter(|c| !c.media_root.trim().is_empty())
                        {
                            use services::post_processing::temp_sweep;
                            match temp_sweep::sweep_orphaned_temp_files(
                                &cleanup_db,
                                &cfg.media_root,
                                &cfg.recycle_bin_path,
                                temp_sweep::ORPHAN_MIN_AGE,
                            )
                            .await
                            {
                                Ok(report) => {
                                    if report.skipped_busy {
                                        tracing::debug!(
                                            "Temp-file sweep skipped: an import is running; next hour"
                                        );
                                    }
                                    if !report.removed.is_empty() {
                                        let listed: Vec<String> = report
                                            .removed
                                            .iter()
                                            .take(10)
                                            .map(|p| p.display().to_string())
                                            .collect();
                                        // `bytes` is space freed; a file moved to
                                        // the bin frees none.
                                        let mut notes = Vec::new();
                                        if report.bytes > 0 {
                                            notes.push(format!(
                                                "{} freed",
                                                services::recycle::human_bytes(report.bytes)
                                            ));
                                        }
                                        if report.recycled > 0 {
                                            notes.push(format!(
                                                "{} moved to the recycle bin",
                                                report.recycled
                                            ));
                                        }
                                        let notes = if notes.is_empty() {
                                            String::new()
                                        } else {
                                            format!(" ({})", notes.join(", "))
                                        };
                                        services::logger::info(
                                            &cleanup_db,
                                            models::log::LogCategory::PostProcess,
                                            &format!(
                                                "Removed {} leftover temporary file{} from the media library{}",
                                                report.removed.len(),
                                                if report.removed.len() == 1 { "" } else { "s" },
                                                notes
                                            ),
                                            &format!(
                                                "left by an import that stopped mid-copy; older than {}h; kept_recent={} files={}{}",
                                                temp_sweep::ORPHAN_MIN_AGE.as_secs() / 3600,
                                                report.kept_recent,
                                                listed.join(", "),
                                                if report.removed.len() > listed.len() {
                                                    ", ..."
                                                } else {
                                                    ""
                                                }
                                            ),
                                        )
                                        .await;
                                    }
                                    if !report.errors.is_empty() {
                                        let joined = report.errors.join("; ");
                                        cleanup_errors.push(format!("temp sweep: {joined}"));
                                        services::logger::warn(
                                            &cleanup_db,
                                            models::log::LogCategory::PostProcess,
                                            &format!(
                                                "Temp-file sweep hit {} error{}",
                                                report.errors.len(),
                                                if report.errors.len() == 1 { "" } else { "s" }
                                            ),
                                            &joined,
                                        )
                                        .await;
                                    }
                                }
                                Err(e) => {
                                    cleanup_errors.push(format!("temp sweep: {}", e));
                                    services::logger::error(
                                        &cleanup_db,
                                        models::log::LogCategory::PostProcess,
                                        "Temp-file sweep failed",
                                        &e,
                                    )
                                    .await;
                                }
                            }
                        }
                        let status = if cleanup_errors.is_empty() {
                            "ok"
                        } else {
                            "warn"
                        };
                        let detail = if cleanup_errors.is_empty() {
                            "Cleanup completed".to_string()
                        } else {
                            cleanup_errors.join("; ")
                        };
                        let _ = models::scheduled_tasks::mark_finished(
                            &cleanup_db,
                            "cleanup",
                            status,
                            &detail,
                        )
                        .await;
                        tokio::time::sleep(period).await;
                    }
                }
            })
            .await;
        });
    }

    // Post-processing, every minute.
    {
        let pp_state = state.clone();
        tokio::spawn(async move {
            let registry = pp_state.tasks.clone();
            supervise(&registry, "post_processing", move || {
                let pp_state = pp_state.clone();
                async move {
                    let mut interval = services::ticks::every(std::time::Duration::from_secs(60));
                    loop {
                        interval.tick().await;
                        let enabled = models::config::get_config(&pp_state.db)
                            .await
                            .ok()
                            .flatten()
                            .map(|c| c.post_processing_enabled)
                            .unwrap_or(false);
                        let _ = models::scheduled_tasks::touch_definition(
                            &pp_state.db,
                            "post_processing",
                            "Post-processing",
                            "Every 1 minute",
                            enabled,
                        )
                        .await;
                        // Runs even when post-processing is off: `run_once` then
                        // only advances grab states, without importing.
                        let _ = models::scheduled_tasks::mark_started(
                            &pp_state.db,
                            "post_processing",
                            "Checking for completed downloads",
                        )
                        .await;
                        services::post_processing::run_once(&pp_state).await;
                        // Removes imported downloads done seeding (throttled
                        // to every 5 minutes inside).
                        services::post_processing::sweep_finished_seeds(&pp_state).await;
                        let _ = models::scheduled_tasks::mark_finished(
                            &pp_state.db,
                            "post_processing",
                            "ok",
                            "",
                        )
                        .await;
                    }
                }
            })
            .await;
        });
    }

    // Library classify sweep, every 6 hours: classifies files still
    // tagged empty or unknown again, now with ffprobe. The first run
    // follows the last recorded one, so frequent restarts can't starve it.
    {
        let classify_state = state.clone();
        tokio::spawn(async move {
            let registry = classify_state.tasks.clone();
            supervise(&registry, "library_classify", move || {
                let classify_state = classify_state.clone();
                async move {
                    let period = std::time::Duration::from_secs(6 * 60 * 60);
                    // Even when overdue, wait a little after boot before a
                    // disk-heavy ffprobe sweep.
                    const MIN_STARTUP_DELAY: std::time::Duration =
                        std::time::Duration::from_secs(5 * 60);
                    let delay = models::scheduled_tasks::duration_until_next_run(
                        &classify_state.db,
                        "library_classify",
                        period,
                    )
                    .await
                    .max(MIN_STARTUP_DELAY);
                    tokio::time::sleep(delay).await;
                    loop {
                        let _ = models::scheduled_tasks::touch_definition(
                            &classify_state.db,
                            "library_classify",
                            "Library classify sweep",
                            "Every 6 hours",
                            true,
                        )
                        .await;
                        let _ = models::scheduled_tasks::mark_started(
                            &classify_state.db,
                            "library_classify",
                            "Re-classifying unknown / unclassified files",
                        )
                        .await;
                        // Shared with Run now, so two sweeps never
                        // interleave their status writes.
                        let _guard = services::post_processing::LIBRARY_CLASSIFY_LOCK
                            .lock()
                            .await;
                        let report = services::post_processing::scan_library_for_unclassified(
                            &classify_state,
                        )
                        .await;
                        drop(_guard);
                        let _ = models::scheduled_tasks::mark_finished(
                            &classify_state.db,
                            "library_classify",
                            "ok",
                            &report.summary(),
                        )
                        .await;
                        tokio::time::sleep(period).await;
                    }
                }
            })
            .await;
        });
    }

    // Quality upgrade search, every 24 hours when enabled. The first run
    // follows the last recorded one.
    {
        let upgrade_state = state.clone();
        tokio::spawn(async move {
            let registry = upgrade_state.tasks.clone();
            supervise(&registry, "upgrade_search", move || {
                let upgrade_state = upgrade_state.clone();
                async move {
                    let period = std::time::Duration::from_secs(24 * 60 * 60);
                    let delay = models::scheduled_tasks::duration_until_next_run(
                        &upgrade_state.db,
                        "upgrade_search",
                        period,
                    )
                    .await;
                    tokio::time::sleep(delay).await;
                    loop {
                        let enabled = models::config::get_config(&upgrade_state.db)
                            .await
                            .ok()
                            .flatten()
                            .map(|c| c.upgrade_search_enabled)
                            .unwrap_or(false);
                        let _ = models::scheduled_tasks::touch_definition(
                            &upgrade_state.db,
                            "upgrade_search",
                            "Quality upgrade search",
                            "Every 24 hours",
                            enabled,
                        )
                        .await;
                        if enabled {
                            services::upgrade::run_scheduled(&upgrade_state).await;
                        }
                        // Off still wakes each period to update the
                        // definition row and see the switch.
                        tokio::time::sleep(period).await;
                    }
                }
            })
            .await;
        });
    }

    // anibridge mappings refresh, every 24 hours, following the last
    // recorded run.
    {
        let anibridge_db = db.clone();
        let task_registry_anibridge_refresh = state.tasks.clone();
        tokio::spawn(async move {
            supervise(
                &task_registry_anibridge_refresh,
                "anibridge_refresh",
                move || {
                    let anibridge_db = anibridge_db.clone();
                    async move {
                        // The same constant as the disk cache's TTL.
                        let period = services::anibridge::REFRESH_INTERVAL;
                        let delay = models::scheduled_tasks::duration_until_next_run(
                            &anibridge_db,
                            "anibridge_refresh",
                            period,
                        )
                        .await;
                        tokio::time::sleep(delay).await;
                        loop {
                            let _ = models::scheduled_tasks::mark_started(
                                &anibridge_db,
                                "anibridge_refresh",
                                "Refreshing anibridge mappings",
                            )
                            .await;
                            if services::anibridge::reload().await {
                                let _ = models::scheduled_tasks::mark_finished(
                                    &anibridge_db,
                                    "anibridge_refresh",
                                    "ok",
                                    "Mappings refreshed",
                                )
                                .await;
                            } else {
                                let _ = models::scheduled_tasks::mark_finished(
                                    &anibridge_db,
                                    "anibridge_refresh",
                                    "error",
                                    "Failed to download mappings",
                                )
                                .await;
                            }
                            tokio::time::sleep(period).await;
                        }
                    }
                },
            )
            .await;
        });
    }

    // Every 30 s: drop progress jobs 60 s after they end (a poll in flight
    // still sees the end), stale interactive-search lists and idle Library
    // Import sessions, then hand freed memory back to the OS.
    {
        let progress_state = state.clone();
        tokio::spawn(async move {
            let registry = progress_state.tasks.clone();
            supervise(&registry, "progress_sweep", move || {
                let progress = progress_state.progress.clone();
                let searches = progress_state.interactive_search_cache.clone();
                let imports = progress_state.import_sessions.clone();
                async move {
                    let mut interval = services::ticks::every(std::time::Duration::from_secs(30));
                    loop {
                        interval.tick().await;
                        progress.sweep(std::time::Duration::from_secs(60)).await;
                        services::interactive_search_cache::purge_expired(&searches);
                        services::manual_import::session::sweep(&imports);
                        release_free_memory().await;
                    }
                }
            })
            .await;
        });
    }

    // Stale `pending_grabs` rows: a tab walked away from still meant the
    // download, so the sweep takes every file and resumes it
    // (`services::grab_sweep`).
    {
        let grab_sweep_state = state.clone();
        tokio::spawn(async move {
            let registry = grab_sweep_state.tasks.clone();
            supervise(&registry, "grab_sweep", move || {
                let state = grab_sweep_state.clone();
                async move {
                    let mut interval = services::ticks::every(services::grab_sweep::SWEEP_INTERVAL);
                    loop {
                        interval.tick().await;
                        if let Err(e) = services::grab_sweep::sweep_once(&state).await {
                            tracing::warn!(
                                target: "ryokan::grab_sweep",
                                error = %e,
                                "sweep_once failed; will retry on next tick"
                            );
                        }
                    }
                }
            })
            .await;
        });
    }

    // System, Health.
    {
        let health_state = state.clone();
        tokio::spawn(async move {
            let registry = health_state.tasks.clone();
            supervise(&registry, "health", move || {
                services::health::watch(health_state.clone())
            })
            .await;
        });
    }

    // Misgrab guardrails: check unchecked grabs against their file list
    // and remediate (`services::misgrab`).
    {
        let misgrab_state = state.clone();
        tokio::spawn(async move {
            let registry = misgrab_state.tasks.clone();
            supervise(&registry, "misgrab_sweep", move || {
                let state = misgrab_state.clone();
                async move {
                    let mut interval = services::ticks::every(services::misgrab::SWEEP_INTERVAL);
                    loop {
                        interval.tick().await;
                        match services::misgrab::sweep_once(&state).await {
                            Ok(summary) if summary.misgrabs > 0 || summary.remediated > 0 => {
                                tracing::info!(
                                    target: "ryokan::misgrab_sweep",
                                    verified = summary.verified,
                                    misgrabs = summary.misgrabs,
                                    unverifiable = summary.unverifiable,
                                    remediated = summary.remediated,
                                    "misgrab sweep tick"
                                );
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!(
                                    target: "ryokan::misgrab_sweep",
                                    error = %e,
                                    "sweep_once failed; will retry on next tick"
                                );
                            }
                        }
                    }
                }
            })
            .await;
        });
    }

    // Watch-list sync. Minute tick like rss_sync, counted from the last
    // recorded run; the interval is clamped to 15..=10080 minutes on read
    // too, against a hand-edited row.
    {
        let ext_sync_state = state.clone();
        tokio::spawn(async move {
            let registry = ext_sync_state.tasks.clone();
            supervise(&registry, "external_sync", move || {
                let state = ext_sync_state.clone();
                async move {
                    let mut interval = services::ticks::every(std::time::Duration::from_secs(60));
                    let mut last_run = services::ticks::LastRun::minutes_ago(
                        services::external_sync::minutes_since_last_run(&state.db).await,
                    );
                    let mut consecutive_errors: i64 = 0;
                    loop {
                        interval.tick().await;

                        let cfg = match models::config::get_config(&state.db).await {
                            Ok(Some(cfg)) => cfg,
                            _ => continue,
                        };

                        let every = (cfg.external_sync_interval_minutes as i64).clamp(15, 10080);

                        // With no linked account the task shows disabled,
                        // but the loop keeps ticking so a new link is
                        // picked up within a minute.
                        let has_linked =
                            services::external_sync::has_linked_account(&state.db).await;
                        let _ = models::scheduled_tasks::touch_definition(
                            &state.db,
                            "external_sync",
                            "External account sync",
                            &format!("Every {} minutes", every),
                            has_linked,
                        )
                        .await;

                        // After consecutive errors, wait 2^errors intervals
                        // (at most 32x), but never more than max(every, 24h):
                        // a 7-day cadence would otherwise retry months out.
                        const SUPERVISED_BACKOFF_CEILING_MIN: i64 = 24 * 60;
                        let backoff = if consecutive_errors > 0 {
                            (every.saturating_mul(1i64 << consecutive_errors.min(5)))
                                .min(SUPERVISED_BACKOFF_CEILING_MIN.max(every))
                        } else {
                            every
                        };
                        if last_run.minutes() < backoff {
                            continue;
                        }

                        // No account: write no run row, and leave the last
                        // run as it is, so a new link syncs on the next
                        // tick instead of a full interval later.
                        if !has_linked {
                            continue;
                        }

                        last_run.starts();
                        let _ = models::scheduled_tasks::mark_started(
                            &state.db,
                            "external_sync",
                            "Watch-list sync started",
                        )
                        .await;

                        match services::external_sync::tick_once(&state).await {
                            Ok(detail) => {
                                consecutive_errors = 0;
                                let _ = models::scheduled_tasks::mark_finished(
                                    &state.db,
                                    "external_sync",
                                    "ok",
                                    &detail,
                                )
                                .await;
                            }
                            Err(err) => {
                                consecutive_errors += 1;
                                let _ = models::scheduled_tasks::mark_finished(
                                    &state.db,
                                    "external_sync",
                                    "error",
                                    &err,
                                )
                                .await;
                                services::logger::error(
                                    &state.db,
                                    models::log::LogCategory::ExternalSync,
                                    "External sync failed",
                                    &format!(
                                        "{} (backoff: {} consecutive errors)",
                                        err, consecutive_errors
                                    ),
                                )
                                .await;
                            }
                        }
                        last_run.ends(every);
                    }
                }
            })
            .await;
        });
    }

    // `ConnectInfo<SocketAddr>` gives the login throttle the real peer IP,
    // its only source unless RYOKAN_TRUSTED_PROXY is set; the forwarding
    // headers can be spoofed.
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    // Once a stop is asked for: take no new request, finish the ones in
    // flight.
    .with_graceful_shutdown(services::shutdown::wait());
    tokio::select! {
        served = std::future::IntoFuture::into_future(server) => served.expect("Server error"),
        // A request that outlasts the drain (a backup download, a
        // browser holding a connection open) is cut off.
        _ = async {
            services::shutdown::wait().await;
            tokio::time::sleep(HTTP_DRAIN).await;
        } => {
            tracing::warn!(
                "Requests still open {}s after the stop was asked for were cut off",
                HTTP_DRAIN.as_secs()
            );
        }
    }
    // The server only returns once a stop has been asked for.
    shutdown_gently(&shutdown_db).await;
}

/// How long requests in flight get to finish once a stop is asked for.
const HTTP_DRAIN: Duration = Duration::from_secs(5);

/// The listener with TCP_NODELAY and keepalive on every accepted
/// connection. Without TCP_NODELAY a body written after its headers (every
/// `/static` file) waits for the browser's delayed ACK, about 40 ms a file.
/// Without keepalive a client that vanished with no FIN (a laptop asleep)
/// holds its socket and buffers for good. The concrete return type, not
/// `impl Listener`, keeps `ConnectInfo<SocketAddr>` working.
fn no_delay(
    listener: tokio::net::TcpListener,
) -> axum::serve::TapIo<tokio::net::TcpListener, fn(&mut tokio::net::TcpStream)> {
    use axum::serve::ListenerExt;
    fn set(tcp: &mut tokio::net::TcpStream) {
        if let Err(e) = tcp.set_nodelay(true) {
            tracing::trace!("TCP_NODELAY: {e}");
        }
        if let Err(e) = socket2::SockRef::from(&*tcp).set_tcp_keepalive(&TCP_KEEPALIVE) {
            tracing::trace!("TCP keepalive: {e}");
        }
    }
    listener.tap_io(set as fn(&mut tokio::net::TcpStream))
}

/// First probe after 60 s idle, then every 10 s; the sixth unanswered
/// one closes the connection.
const TCP_KEEPALIVE: socket2::TcpKeepalive = socket2::TcpKeepalive::new()
    .with_time(Duration::from_secs(60))
    .with_interval(Duration::from_secs(10))
    .with_retries(6);

/// SIGTERM and SIGINT, as streams. A handler is also what lets either
/// signal reach Ryokan as a container's PID 1: Linux drops a signal to
/// PID 1 that has no handler, and `docker stop` waits out its grace period.
struct StopSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

impl StopSignals {
    fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.interrupt.recv() => "Ctrl+C",
        }
    }

    /// The first signal asks for an orderly stop; a second exits at once.
    async fn watch(mut self) {
        let signal = self.next().await;
        tracing::info!("{signal} received, shutting down. A second signal exits at once.");
        services::shutdown::global().request();
        self.next().await;
        tracing::warn!("Second stop signal, exiting now");
        std::process::exit(1);
    }
}

/// What happens after the web server has stopped; see
/// `services::shutdown`. Never returns.
async fn shutdown_gently(db: &sqlx::SqlitePool) -> ! {
    use ryokan::models::log::LogCategory;
    use services::{logger, shutdown};
    let stop = shutdown::global();
    logger::info(
        db,
        LogCategory::System,
        "Shutting down",
        "A stop was requested",
    )
    .await;

    // Script runs still in the queue live in memory only.
    let dropped = services::notifications::script::waiting();
    if dropped > 0 {
        logger::warn(
            db,
            LogCategory::Notifications,
            "Script runs dropped",
            &format!("waiting={dropped} reason=Ryokan is shutting down"),
        )
        .await;
    }

    // Work that must not be cut. No limit of Ryokan's own: whoever asked
    // for the stop has theirs (Docker's stop grace period, systemd's
    // TimeoutStopSec, a second Ctrl+C).
    let mut said = false;
    loop {
        let busy = stop.in_progress();
        if busy.is_empty() {
            break;
        }
        let what = busy.join("; ");
        tracing::info!("Waiting before stopping for: {what}");
        if !said {
            logger::info(
                db,
                LogCategory::System,
                "Waiting for work in progress",
                &what,
            )
            .await;
            said = true;
        }
        if tokio::time::timeout(Duration::from_secs(15), stop.idle())
            .await
            .is_ok()
        {
            break;
        }
    }

    // Closing the pool checkpoints the write-ahead log, so the database
    // file on disk is whole by itself once Ryokan has stopped. Bounded:
    // a background loop caught mid-query must not hold the exit.
    if tokio::time::timeout(Duration::from_secs(5), db.close())
        .await
        .is_err()
    {
        tracing::warn!("The database was still in use after 5s; exiting anyway");
    }
    // Don't leave a cut backup's snapshot, or an archive holding the
    // encryption key, for the next start to clear.
    services::backup::clear_backup_work_dir(&services::backup::BackupPaths::from_env());
    tracing::info!("Ryokan stopped");
    std::process::exit(0);
}

#[cfg(test)]
mod reset_auth_flag_tests {
    use super::{ResetAuthFlag, reset_auth_flag};

    /// Read like the other boolean variables, so `yes` is not silently
    /// no reset.
    #[test]
    fn the_flag_reads_like_the_other_boolean_variables() {
        for on in ["1", "true", "TRUE", "yes", "On", " on "] {
            assert_eq!(reset_auth_flag(Some(on)), ResetAuthFlag::On, "{on:?}");
        }
        for off in [
            None,
            Some(""),
            Some("  "),
            Some("0"),
            Some("false"),
            Some("no"),
            Some("off"),
        ] {
            assert_eq!(reset_auth_flag(off), ResetAuthFlag::Off, "{off:?}");
        }
        assert_eq!(reset_auth_flag(Some("maybe")), ResetAuthFlag::Unreadable);
    }
}

#[cfg(test)]
mod worker_threads_tests {
    use super::worker_threads;

    #[test]
    fn unset_is_one_per_cpu_up_to_four() {
        assert_eq!(worker_threads(None, Some(16)), 4);
        assert_eq!(worker_threads(None, Some(4)), 4);
        assert_eq!(worker_threads(None, Some(2)), 2);
        assert_eq!(worker_threads(None, Some(1)), 1);
        assert_eq!(worker_threads(None, None), 4);
    }

    #[test]
    fn a_positive_count_wins_either_way() {
        assert_eq!(worker_threads(Some("2"), Some(16)), 2);
        assert_eq!(worker_threads(Some("12"), Some(16)), 12);
        assert_eq!(worker_threads(Some("12"), Some(2)), 12);
    }

    #[test]
    fn anything_else_is_the_default() {
        for bad in ["0", "", "x", "-3", "2.5"] {
            assert_eq!(worker_threads(Some(bad), Some(16)), 4, "{bad:?}");
            assert_eq!(worker_threads(Some(bad), Some(2)), 2, "{bad:?}");
        }
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod mmap_threshold_tests {
    /// Whether glibc served a block of `size` with its own mmap: such a
    /// block is whole pages, so it has most of a page to spare.
    fn mmapped(size: usize) -> bool {
        use nix::libc::{free, malloc, malloc_usable_size};
        // SAFETY: the pointer comes from malloc, is checked, and is freed once.
        unsafe {
            let p = malloc(size);
            assert!(!p.is_null());
            let spare = malloc_usable_size(p) - size;
            free(p);
            spare >= 2048
        }
    }

    #[test]
    fn a_freed_big_block_does_not_raise_the_threshold() {
        let tunables = std::env::var("GLIBC_TUNABLES").unwrap_or_default();
        if std::env::var_os("MALLOC_MMAP_THRESHOLD_").is_some()
            || tunables.contains("glibc.malloc.mmap_threshold")
        {
            return;
        }
        super::tune_malloc();
        // With glibc's sliding threshold, freeing an mmapped 8 MiB block
        // raises it, and a 2 MiB block then comes from an arena.
        assert!(mmapped(8 << 20));
        assert!(mmapped(2 << 20));
        assert!(!mmapped(64 << 10));
    }
}

#[cfg(test)]
mod no_delay_tests {
    #[tokio::test]
    async fn accepted_connections_have_tcp_nodelay() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut listener = super::no_delay(listener);
        let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (stream, peer) = axum::serve::Listener::accept(&mut listener).await;
        assert!(peer.ip().is_loopback());
        assert!(stream.nodelay().unwrap());
        let sock = socket2::SockRef::from(&stream);
        assert!(sock.keepalive().unwrap());
        assert_eq!(sock.tcp_keepalive_time().unwrap().as_secs(), 60);
        assert_eq!(sock.tcp_keepalive_interval().unwrap().as_secs(), 10);
        assert_eq!(sock.tcp_keepalive_retries().unwrap(), 6);
    }
}

#[cfg(test)]
mod api_doc_tests {
    use super::api_doc;

    #[test]
    fn version_follows_cargo_toml() {
        assert_eq!(api_doc().info.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn once_missing_routes_are_documented() {
        let doc = api_doc();
        for path in [
            "/api/backup/download",
            "/api/restore/upload",
            "/api/library/recycle/{entry_id}/restore",
            "/api/calendar.ics",
            "/api/notifications/{id}/test",
            "/api/settings/naming-preview",
            "/api/api-keys",
        ] {
            assert!(
                doc.paths.paths.contains_key(path),
                "{path} missing from the OpenAPI document"
            );
        }
    }
}
