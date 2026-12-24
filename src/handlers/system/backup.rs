//! System → Backup: download or save a backup, manage the backup folder,
//! upload and stage a restore, cancel a staged restore. The work is in
//! `services::backup`; this is the HTTP around it.
//!
//! Downloads stream from a temp dir removed when the body is dropped, or
//! by the backup's own task when the request left before there was a body
//! (`backup::create_download`). Uploads stream to a temp file, so a large
//! artwork backup never sits in memory. All of it stays cookie-only: a
//! backup carries the encryption key and every stored password, which no
//! API-key scope should hand out.

use askama::Template;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum_htmx::HxRequest;
use futures_util::StreamExt;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::handlers::responses::htmx_aware_redirect;
use crate::handlers::settings;
use crate::models::log::LogCategory;
use crate::models::{config, scheduled_tasks};
use crate::services::backup::{
    self, BackupError, BackupKind, BackupOptions, BackupPaths, MAX_UPLOAD_BYTES,
    RESTORE_WORK_DIR_NAME, RestoreError,
};
use crate::services::logger;

pub struct BackupTabView {
    pub backup_dir: String,
    pub files: Vec<BackupFileView>,
    pub pending: Option<PendingView>,
    pub free_space: Option<String>,
    pub config: config::Config,
}

pub struct BackupFileView {
    pub name: String,
    pub size: String,
    pub when: String,
    pub pre_restore: bool,
}

pub struct PendingView {
    pub when: String,
    pub version: String,
    pub includes_key: bool,
    pub includes_artwork: bool,
    pub sanitized: bool,
}

fn when_label(ts: i64) -> String {
    crate::services::datetime::minute_label(ts).unwrap_or_else(|| ts.to_string())
}

pub async fn backup_tab_view(state: &AppState) -> BackupTabView {
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let paths = BackupPaths::from_env();
    let dir = paths.backup_dir(&cfg.backup_directory);
    let dir_for_task = dir.clone();
    // Free space of the backup folder, as the page labels it. The work
    // dir is checked at backup time by `create_backup`.
    let (files, free) = tokio::task::spawn_blocking(move || {
        (
            backup::list_backups(&dir_for_task),
            backup::free_bytes(&dir_for_task),
        )
    })
    .await
    .unwrap_or_default();
    let pending = backup::pending_restore(&paths).map(|m| PendingView {
        when: m.timestamp_label(),
        version: m.ryokan_version.clone(),
        includes_key: m.includes_key,
        includes_artwork: m.includes_artwork,
        sanitized: m.sanitized,
    });
    BackupTabView {
        backup_dir: dir.display().to_string(),
        files: files
            .into_iter()
            .map(|f| BackupFileView {
                name: f.name,
                size: backup::human_bytes(f.size_bytes),
                when: when_label(f.timestamp),
                pre_restore: f.kind == BackupKind::PreRestore,
            })
            .collect(),
        pending,
        free_space: free.map(backup::human_bytes),
        config: cfg,
    }
}

/// The Scheduled backups card's form.
#[derive(Deserialize)]
pub struct BackupSettingsForm {
    #[serde(default)]
    backup_schedule: String,
    #[serde(default)]
    backup_directory: String,
    #[serde(default = "default_retention")]
    backup_retention_count: i64,
    #[serde(default)]
    backup_include_artwork: Option<String>,
}

fn default_retention() -> i64 {
    7
}

/// The form and the list of the folder's backups. Empty strings say
/// nothing; the page includes the partial with all three empty.
#[derive(Template)]
#[template(path = "partials/system/backup_settings.html")]
struct BackupSettingsPartial {
    b: BackupTabView,
    settings_saved: String,
    settings_warning: String,
    settings_refused: String,
}

/// `POST /system/backup/settings`.
pub async fn settings_submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    axum::Form(form): axum::Form<BackupSettingsForm>,
) -> Response {
    let (saved, warning, refused) = match save_settings(&state, form).await {
        Ok((saved, warning)) => (saved, warning.unwrap_or_default(), String::new()),
        Err(e) => (String::new(), String::new(), e),
    };
    if !is_htmx {
        let problem = if refused.is_empty() { warning } else { refused };
        return htmx_aware_redirect(
            false,
            &format!(
                "/system?tab=backup&message={}&error={}",
                urlencoding::encode(&saved),
                urlencoding::encode(&problem)
            ),
        );
    }
    let partial = BackupSettingsPartial {
        b: backup_tab_view(&state).await,
        settings_saved: saved,
        settings_warning: warning,
        settings_refused: refused,
    };
    Html(partial.render().unwrap_or_default()).into_response()
}

/// The confirmation and what is wrong beside it, or why nothing was saved.
async fn save_settings(
    state: &AppState,
    form: BackupSettingsForm,
) -> Result<(String, Option<String>), String> {
    // See `CONFIG_WRITE_LOCK`.
    let guard = settings::CONFIG_WRITE_LOCK.lock().await;
    let Ok(Some(existing)) = config::get_config(&state.db).await else {
        return Err("No config row found. Run /setup first.".to_string());
    };
    let cfg = config::Config {
        backup_schedule: match form.backup_schedule.as_str() {
            "daily" | "weekly" => form.backup_schedule,
            _ => "disabled".to_string(),
        },
        backup_directory: form
            .backup_directory
            .trim()
            .trim_end_matches('/')
            .to_string(),
        backup_retention_count: form.backup_retention_count.clamp(1, 365),
        backup_include_artwork: form.backup_include_artwork.is_some(),
        ..existing
    };
    settings::save_section(state, "Backup", &cfg).await?;
    drop(guard);
    let saved = "Settings saved.".to_string();
    if cfg.backup_schedule == "disabled" {
        return Ok((saved, None));
    }

    let dir = BackupPaths::from_env().backup_dir(&cfg.backup_directory);
    let probe = dir.clone();
    let writable = tokio::task::spawn_blocking(move || -> Result<(), String> {
        backup::make_backup_dir(&probe, &cfg.media_root)?;
        let marker = probe.join(".ryokan-write-probe");
        std::fs::write(&marker, b"").map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&marker);
        Ok(())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    let warning = writable.err().map(|e| {
        format!(
            "The backup folder '{}' is not writable ({e}). Scheduled backups will fail until this is fixed.",
            dir.display()
        )
    });
    Ok((saved, warning))
}

/// Name for a downloaded archive. A sanitized one gets `-sanitized` so it
/// can't be mistaken for the key-bearing kind beside it. Downloads never
/// go through `parse_backup_name`, so the marker is free.
fn download_file_name(sanitize: bool, timestamp: i64) -> String {
    if sanitize {
        format!("ryokan-backup-{timestamp}-sanitized.tar.gz")
    } else {
        backup::backup_file_name(BackupKind::Scheduled, timestamp)
    }
}

/// The file's bytes in 64 KiB chunks, with `guard` (the download's own
/// folder, `backup::create_download`) held in the stream state so the
/// folder goes when the body is done or dropped.
///
/// Fused on purpose: the compression layer polls once more after the end
/// while it finishes its encoder, and a bare `unfold` panics there,
/// cutting the download off for every browser that sends
/// `Accept-Encoding`.
fn file_stream(
    file: tokio::fs::File,
    guard: Option<backup::WorkDirGuard>,
) -> futures_util::stream::Fuse<
    impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
> {
    use futures_util::StreamExt;
    futures_util::stream::unfold((file, guard), |(mut file, guard)| async move {
        let mut buf = vec![0u8; 64 * 1024];
        match tokio::io::AsyncReadExt::read(&mut file, &mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<Bytes, std::io::Error>(Bytes::from(buf)), (file, guard)))
            }
            Err(e) => Some((Err(e), (file, guard))),
        }
    })
    .fuse()
}

/// Stream `path` as an attachment.
async fn file_response(
    path: &Path,
    download_name: &str,
    guard: Option<backup::WorkDirGuard>,
) -> Result<Response, String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let size = file.metadata().await.ok().map(|m| m.len());
    let stream = file_stream(file, guard);
    let mut resp = Response::new(Body::from_stream(stream));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/gzip"),
    );
    // Names come from `backup_file_name`: ASCII, no quotes.
    if let Ok(v) =
        header::HeaderValue::from_str(&format!("attachment; filename=\"{download_name}\""))
    {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    if let Some(size) = size
        && let Ok(v) = header::HeaderValue::from_str(&size.to_string())
    {
        headers.insert(header::CONTENT_LENGTH, v);
    }
    Ok(resp)
}

fn json_error(status: StatusCode, message: String) -> Response {
    (
        status,
        Json(serde_json::json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn backup_error_response(e: BackupError) -> Response {
    let status = match e {
        BackupError::Busy => StatusCode::SERVICE_UNAVAILABLE,
        BackupError::NoSpace { .. } => StatusCode::INSUFFICIENT_STORAGE,
        BackupError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    json_error(status, e.to_string())
}

fn flag(v: &Option<String>) -> bool {
    match v.as_deref().map(str::trim) {
        None => false,
        Some("") | Some("0") | Some("false") | Some("off") => false,
        Some(_) => true,
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct DownloadQuery {
    #[serde(default)]
    include_artwork: Option<String>,
    #[serde(default)]
    sanitize: Option<String>,
}

/// `GET /api/backup/download?include_artwork=1&sanitize=1`. Builds the
/// archive in a temp dir under the data dir and streams it; 503 while
/// another backup runs, 507 when the disk-space precheck fails.
#[utoipa::path(
    get,
    path = "/api/backup/download",
    tag = "Backup",
    summary = "Download a backup",
    description = "Builds a fresh backup archive (database, encryption key, optional artwork) and streams it as a tar.gz. Cookie auth only: the archive carries the encryption key.",
    params(DownloadQuery),
    responses(
        (status = 200, description = "Backup archive (application/gzip)"),
        (status = 503, description = "Another backup is already running"),
        (status = 507, description = "Not enough free disk space"),
    ),
)]
pub async fn api_backup_download(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<DownloadQuery>,
) -> Response {
    if let Some(refused) = crate::handlers::auth::refuse_cross_site_get(&headers) {
        return refused;
    }
    let opts = BackupOptions {
        include_artwork: flag(&q.include_artwork),
        sanitize: flag(&q.sanitize),
    };
    let paths = BackupPaths::from_env();
    let name = download_file_name(opts.sanitize, crate::services::datetime::now_unix());
    let archive = match backup::create_download(&state.db, &paths, opts, &name).await {
        Ok(archive) => archive,
        Err(e) => {
            logger::warn(
                &state.db,
                LogCategory::System,
                "Backup download failed",
                &e.to_string(),
            )
            .await;
            return backup_error_response(e);
        }
    };
    logger::info(
        &state.db,
        LogCategory::System,
        "Backup downloaded",
        &format!(
            "{} ({}{}{})",
            name,
            backup::human_bytes(archive.manifest.db_size_bytes),
            if archive.manifest.includes_artwork {
                " + artwork"
            } else {
                ""
            },
            if archive.manifest.sanitized {
                ", sanitized"
            } else {
                ""
            }
        ),
    )
    .await;
    match file_response(&archive.path, &name, Some(archive.dir)).await {
        Ok(resp) => resp,
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// One folder run with the scheduled-task bookkeeping the supervised loop
/// does, so a manual run shows in System → Scheduled Tasks too.
async fn run_to_folder_tracked(state: &AppState) -> Result<backup::FolderRun, BackupError> {
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let paths = BackupPaths::from_env();
    // Checked before touching the task row, so a second "Back up now"
    // can't write "already running" over the row of the run in progress.
    if backup::is_running() {
        return Err(BackupError::Busy);
    }
    let _ = scheduled_tasks::mark_started(&state.db, "backup", "Manual backup").await;
    match backup::run_to_folder(&state.db, &paths, &cfg).await {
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
            logger::info(&state.db, LogCategory::System, "Backup saved", &detail).await;
            let _ = scheduled_tasks::mark_finished(&state.db, "backup", "ok", &detail).await;
            Ok(run)
        }
        // Another backup took the lock since the check: the row is its.
        Err(BackupError::Busy) => Err(BackupError::Busy),
        Err(e) => {
            let msg = e.to_string();
            logger::error(&state.db, LogCategory::System, "Backup failed", &msg).await;
            let _ = scheduled_tasks::mark_finished(&state.db, "backup", "error", &msg).await;
            Err(e)
        }
    }
}

/// [`run_to_folder_tracked`] in its own task, so a request dropped before
/// the backup ends (the page left) doesn't cut it and leave the task row
/// `running` with no pruning or log line. The other Run now handlers
/// detach for the same reason (`super::detached_task`).
async fn run_to_folder_detached(state: AppState) -> Result<backup::FolderRun, BackupError> {
    match super::detached_task(async move { run_to_folder_tracked(&state).await }).await {
        Ok(result) => result,
        Err((_, e)) => Err(BackupError::Other(e)),
    }
}

/// `POST /api/tasks/backup`: the Scheduled Tasks tab's Run now.
#[utoipa::path(
    post,
    path = "/api/tasks/backup",
    tag = "Backup",
    summary = "Save a backup to the backup folder",
    description = "Writes a backup archive into the configured backup folder and prunes old ones.",
    responses(
        (status = 200, description = "Result envelope: ok, message, file", body = serde_json::Value),
        (status = 507, description = "Not enough free disk space"),
    ),
)]
pub async fn api_backup_run(State(state): State<AppState>) -> Response {
    match run_to_folder_detached(state).await {
        Ok(run) => Json(serde_json::json!({
            "ok": true,
            "message": format!("Backup saved as {} in {}.", run.file_name, run.dir.display()),
            "file": run.file_name,
        }))
        .into_response(),
        Err(e) => match e {
            BackupError::Busy => {
                Json(serde_json::json!({ "ok": false, "message": e.to_string() })).into_response()
            }
            other => backup_error_response(other),
        },
    }
}

/// `POST /system/backup/run`: the form button on the Backup tab.
pub async fn backup_run_form(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
) -> Response {
    let target = match run_to_folder_detached(state).await {
        Ok(run) => format!(
            "/system?tab=backup&message={}",
            urlencoding::encode(&format!("Backup saved as {}.", run.file_name))
        ),
        Err(e) => format!(
            "/system?tab=backup&error={}",
            urlencoding::encode(&e.to_string())
        ),
    };
    htmx_aware_redirect(is_htmx, &target)
}

fn named_backup(dir: &Path, name: &str) -> Option<PathBuf> {
    backup::parse_backup_name(name)?;
    let path = dir.join(name);
    path.is_file().then_some(path)
}

async fn configured_backup_dir(state: &AppState) -> PathBuf {
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    BackupPaths::from_env().backup_dir(&cfg.backup_directory)
}

/// `GET /api/backup/files/{name}`: download a backup from the folder.
/// The name must parse as one of ours, which is also the traversal
/// guard.
#[utoipa::path(
    get,
    path = "/api/backup/files/{name}",
    tag = "Backup",
    summary = "Download a saved backup",
    description = "Streams one archive from the backup folder. The name must match Ryokan's own backup naming, which also blocks path traversal.",
    params(("name" = String, Path, description = "Backup file name, e.g. ryokan-backup-20260901T120000Z.tar.gz")),
    responses(
        (status = 200, description = "Backup archive (application/gzip)"),
        (status = 404, description = "No such backup"),
    ),
)]
pub async fn api_backup_file(
    State(state): State<AppState>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let dir = configured_backup_dir(&state).await;
    let Some(path) = named_backup(&dir, &name) else {
        return json_error(StatusCode::NOT_FOUND, "No such backup.".to_string());
    };
    match file_response(&path, &name, None).await {
        Ok(resp) => resp,
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `POST /api/backup/files/{name}/delete` (form): remove one backup.
#[utoipa::path(
    post,
    path = "/api/backup/files/{name}/delete",
    tag = "Backup",
    summary = "Delete a saved backup",
    description = "Removes one archive from the backup folder, then redirects back to System > Backup with a message.",
    params(("name" = String, Path, description = "Backup file name")),
    responses(
        (status = 303, description = "Redirect to System > Backup"),
    ),
)]
pub async fn backup_file_delete(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let dir = configured_backup_dir(&state).await;
    let target = match named_backup(&dir, &name) {
        Some(path) => match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                logger::info(&state.db, LogCategory::System, "Backup deleted", &name).await;
                format!(
                    "/system?tab=backup&message={}",
                    urlencoding::encode(&format!("Deleted {name}."))
                )
            }
            Err(e) => format!(
                "/system?tab=backup&error={}",
                urlencoding::encode(&format!("Could not delete {name}: {e}"))
            ),
        },
        None => "/system?tab=backup&error=No+such+backup.".to_string(),
    };
    htmx_aware_redirect(is_htmx, &target)
}

/// `POST /api/restore/upload`: raw `application/gzip` body. Streams to
/// a temp file, then validates and stages through
/// `backup::stage_restore`. Nothing is applied until the next restart.
#[utoipa::path(
    post,
    path = "/api/restore/upload",
    tag = "Backup",
    summary = "Stage a restore",
    description = "Accepts a raw application/gzip backup archive, validates it, takes a pre-restore backup, and stages it. The restore is applied on the next restart.",
    request_body(content = String, content_type = "application/gzip", description = "Backup archive bytes"),
    responses(
        (status = 200, description = "Restore staged; restart to apply", body = serde_json::Value),
        (status = 400, description = "Archive rejected (bad manifest, version mismatch, integrity check failed)"),
        (status = 409, description = "A restore is already staged"),
        (status = 413, description = "Archive exceeds the upload limit"),
    ),
)]
pub async fn api_restore_upload(State(state): State<AppState>, body: Body) -> Response {
    let paths = BackupPaths::from_env();
    if paths.pending_dir().exists() {
        return json_error(StatusCode::CONFLICT, RestoreError::Pending.to_string());
    }
    let work = paths.data_dir.join(RESTORE_WORK_DIR_NAME);
    if let Err(e) = tokio::fs::create_dir_all(&work).await {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("create {}: {e}", work.display()),
        );
    }
    let upload = work.join(format!(
        "upload-{}.tar.gz",
        hex::encode(rand::random::<[u8; 8]>())
    ));
    if let Err(e) = write_body_to_file(body, &upload).await {
        let _ = tokio::fs::remove_file(&upload).await;
        return json_error(StatusCode::BAD_REQUEST, e);
    }

    let dir = configured_backup_dir(&state).await;
    match backup::stage_restore(&state.db, &paths, &dir, &upload).await {
        Ok(staged) => {
            logger::info(
                &state.db,
                LogCategory::System,
                "Restore staged; restart to apply",
                &format!(
                    "backup from {} (Ryokan {}), pre-restore backup {}",
                    staged.manifest.timestamp_label(),
                    staged.manifest.ryokan_version,
                    staged.pre_restore_backup
                ),
            )
            .await;
            Json(serde_json::json!({
                "ok": true,
                "restart_required": true,
                "backup_time": staged.manifest.timestamp_label(),
                "version": staged.manifest.ryokan_version,
                "includes_key": staged.manifest.includes_key,
                "includes_artwork": staged.manifest.includes_artwork,
                "sanitized": staged.manifest.sanitized,
                "pre_restore_backup": staged.pre_restore_backup,
                "warnings": staged.warnings,
            }))
            .into_response()
        }
        Err(e) => {
            logger::warn(
                &state.db,
                LogCategory::System,
                "Restore upload rejected",
                &e.to_string(),
            )
            .await;
            let status = match e {
                RestoreError::Pending => StatusCode::CONFLICT,
                RestoreError::Invalid(_) => StatusCode::BAD_REQUEST,
                RestoreError::Incompatible(_) => StatusCode::UNPROCESSABLE_ENTITY,
                RestoreError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            json_error(status, e.to_string())
        }
    }
}

async fn write_body_to_file(body: Body, path: &Path) -> Result<(), String> {
    // Owner-only from the first byte: a full archive holds the key and
    // every stored credential. `create_new` so the mode always applies.
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .await
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    let mut stream = body.into_data_stream();
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("upload interrupted: {e}"))?;
        written += chunk.len() as u64;
        if written > MAX_UPLOAD_BYTES {
            return Err("The upload is larger than any Ryokan backup can be.".to_string());
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("write upload: {e}"))?;
    }
    file.flush()
        .await
        .map_err(|e| format!("flush upload: {e}"))?;
    if written == 0 {
        return Err("The upload is empty.".to_string());
    }
    Ok(())
}

/// `POST /api/restore/cancel` (form): drop the staged restore.
#[utoipa::path(
    post,
    path = "/api/restore/cancel",
    tag = "Backup",
    summary = "Cancel a staged restore",
    description = "Removes the staged restore so the next restart changes nothing. Redirects back to System > Backup.",
    responses(
        (status = 303, description = "Redirect to System > Backup"),
    ),
)]
pub async fn restore_cancel(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
) -> Response {
    let paths = BackupPaths::from_env();
    let target = match backup::cancel_pending_restore(&paths) {
        Ok(true) => {
            logger::info(
                &state.db,
                LogCategory::System,
                "Staged restore canceled",
                "",
            )
            .await;
            "/system?tab=backup&message=Restore+canceled.+Nothing+was+changed.".to_string()
        }
        Ok(false) => "/system?tab=backup&message=No+restore+was+staged.".to_string(),
        Err(e) => format!("/system?tab=backup&error={}", urlencoding::encode(&e)),
    };
    htmx_aware_redirect(is_htmx, &target)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second "Back up now" while one runs must not mark the task
    /// started again or write an error over the running row.
    #[tokio::test]
    async fn a_refused_run_now_leaves_the_running_backups_row_alone() {
        let db = crate::test_support::in_memory_pool().await;
        scheduled_tasks::touch_definition(&db, "backup", "Backup", "Daily or weekly", true)
            .await
            .unwrap();
        scheduled_tasks::mark_started(&db, "backup", "Scheduled backup")
            .await
            .unwrap();
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        // The running backup. Taken behind the backup tests' serializer:
        // under plain `cargo test` they share this process.
        let _serial = crate::services::backup::tests::SERIAL.lock().await;
        let _running = backup::BACKUP_LOCK.lock().await;

        let refused = run_to_folder_tracked(&state).await;
        assert!(matches!(refused, Err(BackupError::Busy)));
        let row: (String, String) = sqlx::query_as(
            "SELECT last_status, last_detail FROM scheduled_task_runs WHERE task_key = 'backup'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row, ("running".to_string(), "Scheduled backup".to_string()));
        let errors: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message = 'Backup failed'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(errors, 0);
    }

    #[test]
    fn sanitized_downloads_carry_a_marker_in_the_name() {
        assert_eq!(download_file_name(false, 5), "ryokan-backup-5.tar.gz");
        assert_eq!(
            download_file_name(true, 5),
            "ryokan-backup-5-sanitized.tar.gz"
        );
        assert!(backup::parse_backup_name(&download_file_name(true, 5)).is_none());
    }

    #[test]
    fn query_flags_read_checkbox_and_boolean_shapes() {
        assert!(!flag(&None));
        assert!(!flag(&Some(String::new())));
        assert!(!flag(&Some("0".to_string())));
        assert!(!flag(&Some("false".to_string())));
        assert!(flag(&Some("1".to_string())));
        assert!(flag(&Some("on".to_string())));
        assert!(flag(&Some("true".to_string())));
    }

    #[test]
    fn named_backup_only_resolves_files_this_module_produced() {
        let dir = std::env::temp_dir().join(format!("ryokan-named-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ryokan-backup-100.tar.gz"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        assert!(named_backup(&dir, "ryokan-backup-100.tar.gz").is_some());
        assert!(
            named_backup(&dir, "ryokan-backup-999.tar.gz").is_none(),
            "missing file"
        );
        assert!(
            named_backup(&dir, "notes.txt").is_none(),
            "not a backup name"
        );
        assert!(
            named_backup(&dir, "../ryokan-backup-100.tar.gz").is_none(),
            "traversal never parses as a backup name"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn body_writer_rejects_empty_uploads_and_keeps_bytes_otherwise() {
        let dir = std::env::temp_dir().join(format!("ryokan-body-writer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.bin");
        let err = write_body_to_file(Body::empty(), &empty).await.unwrap_err();
        assert!(err.contains("empty"), "{err}");
        let full = dir.join("full.bin");
        write_body_to_file(Body::from("gzip bytes"), &full)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&full).unwrap(), b"gzip bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&full).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "an upload can hold the key; owner only");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The compression layer polls the body once more after it ends; an
    /// unfused `unfold` panics there.
    #[tokio::test]
    async fn file_stream_yields_none_again_after_the_end() {
        use futures_util::StreamExt;
        let dir = std::env::temp_dir().join(format!("ryokan-file-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("payload.bin");
        std::fs::write(&path, vec![7u8; 70 * 1024]).unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let mut stream = std::pin::pin!(file_stream(file, None));
        let mut total = 0usize;
        while let Some(chunk) = stream.next().await {
            total += chunk.unwrap().len();
        }
        assert_eq!(total, 70 * 1024);
        assert!(
            stream.next().await.is_none(),
            "a second poll after the end must be None"
        );
        assert!(stream.next().await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn save(body: &str, cfg: config::Config) -> (String, config::Config) {
        use crate::handlers::settings::tests::{page_text, posted};
        let db = crate::test_support::in_memory_pool().await;
        config::save_config(&db, &cfg).await.unwrap();
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let answer = settings_submit(State(state), HxRequest(true), posted(body).await).await;
        let stored = config::get_config(&db).await.unwrap().unwrap();
        (page_text(answer).await, stored)
    }

    /// The Scheduled backups card saves its own settings, in range.
    #[tokio::test]
    async fn the_schedule_is_saved_from_its_card() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().display();
        let before = || config::Config {
            media_root: "/seed/media".to_string(),
            ..Default::default()
        };
        let body = format!(
            "backup_schedule=weekly&backup_directory={path}/&backup_retention_count=500\
             &backup_include_artwork=on"
        );
        let (answer, stored) = save(&body, before()).await;
        assert!(answer.contains("Settings saved."), "{answer}");
        assert!(!answer.contains("not writable"), "{answer}");
        assert_eq!(stored.backup_schedule, "weekly");
        assert_eq!(stored.backup_directory, path.to_string());
        assert_eq!(stored.backup_retention_count, 365);
        assert!(stored.backup_include_artwork);
        assert_eq!(stored.media_root, "/seed/media");
        assert!(folder.path().read_dir().unwrap().next().is_none());

        let (_, stored) = save("backup_schedule=hourly&backup_retention_count=0", before()).await;
        assert_eq!(stored.backup_schedule, "disabled");
        assert_eq!(stored.backup_retention_count, 1);
        assert!(!stored.backup_include_artwork);
    }

    /// A save while the library share is not mounted, with the backup
    /// folder inside the media root, creates neither.
    #[tokio::test]
    async fn a_backup_folder_never_creates_a_missing_media_root() {
        let disk = tempfile::tempdir().unwrap();
        let share = disk.path().join("nas");
        let media_root = share.join("anime").display().to_string();
        let body = format!("backup_schedule=daily&backup_directory={media_root}/backups");
        let cfg = config::Config {
            media_root,
            ..Default::default()
        };
        let (answer, stored) = save(&body, cfg).await;
        assert!(answer.contains("Scheduled backups will fail"), "{answer}");
        assert_eq!(stored.backup_schedule, "daily", "saved all the same");
        assert!(!share.exists());
    }
}
