//! Routes that answer the same on both shims: posters, disk space,
//! folders, and the commands that are waiting or running.

use std::collections::HashSet;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{LazyLock, Mutex};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::models::{config, series};
use crate::services::{backup, datetime, post_processing};

// ── Posters ────────────────────────────────────────────────────────────────

/// GET /api/v3/MediaCover/{id}/{file}: a library row's poster, whatever
/// size the file name asks for. From the cache, else at the provider's.
pub async fn media_cover(
    State(state): State<AppState>,
    Path((id, _file)): Path<(i64, String)>,
) -> Response {
    let cached = super::media::artwork(State(state.clone()), Path(format!("series-{id}-cover")));
    if let Ok(mut response) = cached.await {
        // The address names the row, not the picture, which can change.
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=86400"),
        );
        return response;
    }
    match series::get_by_id(&state.db, id).await {
        Ok(Some(row)) if row.cover_url.starts_with("http") => {
            Redirect::temporary(&row.cover_url).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

// ── Disk space ─────────────────────────────────────────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskSpace {
    pub path: String,
    pub label: String,
    pub free_space: u64,
    pub total_space: u64,
}

/// GET /api/v3/diskspace: the disk the library is on.
pub async fn disk_space(State(state): State<AppState>) -> Json<Vec<DiskSpace>> {
    let root = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|cfg| cfg.media_root)
        .unwrap_or_default();
    if root.is_empty() {
        return Json(Vec::new());
    }
    // A share that is down can hold up the call.
    let measured = tokio::task::spawn_blocking(move || {
        backup::disk_space(FsPath::new(&root)).map(|(free, total)| DiskSpace {
            path: root,
            label: String::new(),
            free_space: free,
            total_space: total,
        })
    });
    Json(measured.await.ok().flatten().into_iter().collect())
}

// ── Folders ────────────────────────────────────────────────────────────────

#[derive(Default, Deserialize)]
pub struct FilesystemQuery {
    path: Option<String>,
}

#[derive(Serialize, Default)]
pub struct Listing {
    pub parent: String,
    pub directories: Vec<Folder>,
    /// Always empty: only folders are picked through this.
    pub files: Vec<Folder>,
}

#[derive(Serialize)]
pub struct Folder {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub name: String,
    pub path: String,
}

/// GET /api/v3/filesystem: the folders in one, for Bazarr's path mapping
/// page. A path still being typed lists the folder it is in.
pub async fn filesystem(Query(query): Query<FilesystemQuery>) -> Json<Listing> {
    let path = query.path.unwrap_or_default();
    let listed = tokio::task::spawn_blocking(move || list_folders(&path));
    Json(listed.await.unwrap_or_default())
}

fn list_folders(path: &str) -> Listing {
    let asked = match path.trim() {
        "" => PathBuf::from("/"),
        path => PathBuf::from(path),
    };
    if !asked.is_absolute() {
        return Listing::default();
    }
    let folder = if asked.is_dir() {
        asked
    } else {
        asked.parent().map(FsPath::to_path_buf).unwrap_or_default()
    };
    let shown = |path: &FsPath| path.to_string_lossy().into_owned();
    let mut directories: Vec<Folder> = std::fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| Folder {
            kind: "folder",
            name: entry.file_name().to_string_lossy().into_owned(),
            path: shown(&entry.path()),
        })
        .filter(|folder| !folder.name.starts_with('.'))
        .collect();
    directories.sort_by_key(|folder| folder.name.to_lowercase());
    Listing {
        parent: folder.parent().map(shown).unwrap_or_default(),
        directories,
        files: Vec::new(),
    }
}

// ── Commands ───────────────────────────────────────────────────────────────

/// Series being read again for another tool.
static RESCANS: LazyLock<Mutex<HashSet<i64>>> = LazyLock::new(Default::default);

struct Rescan(i64);

impl Drop for Rescan {
    fn drop(&mut self) {
        RESCANS.lock().unwrap().remove(&self.0);
    }
}

/// Read a series' folder again in the background, once at a time.
pub(crate) fn rescan(state: &AppState, series_id: i64) {
    if !RESCANS.lock().unwrap().insert(series_id) {
        return;
    }
    let (state, under_way) = (state.clone(), Rescan(series_id));
    tokio::spawn(async move {
        let _ = post_processing::scan_series_for_unclassified(&state, under_way.0).await;
    });
}

/// The answer to a command that was sent.
pub(crate) fn queued_command(name: &str) -> Value {
    json!({
        "id": 1,
        "name": name,
        "commandName": name,
        "status": "queued",
        "queued": datetime::rfc3339(datetime::now()),
    })
}

/// GET /api/v3/command: what other tools started that isn't done.
pub async fn list_commands() -> Json<Vec<Value>> {
    let searches = super::library::search::shim_searches();
    let rescans: Vec<i64> = RESCANS.lock().unwrap().iter().copied().collect();
    let commands = searches
        .into_iter()
        .map(|series_id| ("SeriesSearch", series_id))
        .chain(rescans.into_iter().map(|id| ("RescanSeries", id)));
    let list = commands.enumerate().map(|(i, (name, series_id))| {
        json!({
            "id": i + 1,
            "name": name,
            "commandName": name,
            "status": "started",
            "body": { "seriesId": series_id },
        })
    });
    Json(list.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_listed_and_files_are_not() {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["beta", "Alpha", ".hidden"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
        }
        std::fs::write(dir.path().join("file.mkv"), "x").unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let names = |path: &str| {
            let listed = list_folders(path).directories;
            listed.into_iter().map(|f| f.name).collect::<Vec<_>>()
        };
        assert_eq!(names(&root), ["Alpha", "beta"]);
        assert_eq!(names(&format!("{root}/Al")), ["Alpha", "beta"]);
        assert_eq!(names("relative/path"), [""; 0]);
        let listed = list_folders(&root);
        assert_eq!(listed.directories[0].path, format!("{root}/Alpha"));
        assert_eq!(
            listed.parent,
            dir.path().parent().unwrap().to_string_lossy()
        );
    }
}
