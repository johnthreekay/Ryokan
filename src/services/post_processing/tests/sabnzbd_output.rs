//! Where SABnzbd leaves a finished job, and SABnzbd's own settings that
//! take it out of Ryokan's reach: a Sorter, a category without job folders,
//! a history that keeps nothing. And what a Remove or a Cancel does with the
//! files. The real `SabClient` against a scripted SABnzbd.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::landed;
use super::run_once::{
    ImportFixture, RecordingClient, fake_torrent, install_pool, state_and_reason,
};
use super::sabnzbd_failures::{JOB, RELEASE, Sab, grab_in};
use crate::models::download_clients::{set_remove_completed, set_remove_misgrabs};
use crate::models::grabbed_torrents;
use crate::services::download_client::qbittorrent::QbitClient;
use crate::services::download_client::{DownloadItem, DownloadItemState};
use crate::services::{misgrab, post_processing};
use axum::extract::{Json, Path as UrlPath, Query, State};
use axum_htmx::HxRequest;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A release that has one name on usenet and on Nyaa, its video's.
const MIRRORED: &str = "[SubsPlease] Sousou no Frieren S2 - 06 (1080p) [31F231BC].mkv";
const TORRENT: &str = "9c55bde28d84cded9d46963efa9187b0331b5935";

/// A finished job as the history lists it.
fn finished(id: &str, name: &str, storage: &Path) -> Value {
    json!({
        "nzo_id": id, "name": name, "category": "anime", "status": "Completed",
        "report": "", "fail_message": "", "storage": storage.to_string_lossy(),
        "bytes": 13, "url": "http://indexer/5",
    })
}

fn write(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"video content").unwrap();
}

async fn set_config(fx: &ImportFixture, sql: &'static str) {
    sqlx::query(sql).execute(&fx.db).await.unwrap();
}

/// The details of the log rows whose message starts with `message`.
async fn details(fx: &ImportFixture, message: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT detail FROM logs WHERE message LIKE ? || '%'")
        .bind(message)
        .fetch_all(&fx.db)
        .await
        .unwrap()
}

/// SABnzbd's Series Sorter, on for the category, with its own page's string.
fn sorter() -> Value {
    json!([{
        "name": "Series Sorting", "order": 0, "min_size": "50M", "multipart_label": "",
        "sort_string": "%sn/Season %s/%sn - S%0sE%0e - %en.%ext",
        "sort_cats": ["anime"], "sort_type": [1], "is_active": true,
    }])
}

// ── No folder of its own ─────────────────────────────────────────────

/// The first job sorted into a season folder, or put straight into the
/// category's folder, is reported as its file. By the import another job's
/// files are beside it: they are not touched, nor is the folder.
#[tokio::test]
async fn a_job_reported_as_one_file_is_imported_and_its_neighbors_are_left() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (own, other) in [
        (
            "Show Title/Season 1/Show Title - S01E05 -.mkv".to_string(),
            "Show Title/Season 1/Show Title - S01E06 -",
        ),
        (format!("{RELEASE}.mkv"), "[Group] Show Title - 06 (1080p)"),
    ] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        set_config(
            &fx,
            "UPDATE config SET import_extra_files = 1, extra_file_extensions = 'srt'",
        )
        .await;
        set_remove_completed(&fx.db, 1, true).await.unwrap();
        let category = fx.source_dir.join("anime");
        let file = category.join(&own);
        let neighbors = ["mkv", "srt"].map(|ext| category.join(format!("{other}.{ext}")));
        write(&file);
        neighbors.iter().for_each(|path| write(path));
        sab.set(vec![], vec![finished(JOB, RELEASE, &file)]);

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv"]);
        let season = fx.media_root.path().join("Show Title/Season 01");
        let subtitles = std::fs::read_dir(season)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "srt"))
            .count();
        assert_eq!(subtitles, 0, "another download's subtitles");
        assert_eq!(sab.deleted(), vec![JOB]);
        assert!(!file.exists(), "the job's own file goes with the job");
        assert!(neighbors.iter().all(|path| path.exists()));
    }
}

/// The folder a single-file job was in is SABnzbd's to unpack the next job
/// into, and stays when the job was alone there.
#[tokio::test]
async fn the_category_folder_outlives_the_only_file_in_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    set_remove_completed(&fx.db, 1, true).await.unwrap();
    let file = fx.source_dir.join("anime").join(format!("{RELEASE}.mkv"));
    write(&file);
    sab.set(vec![], vec![finished(JOB, RELEASE, &file)]);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(!file.exists());
    assert!(file.parent().unwrap().is_dir());
}

/// With a second file in the season folder SABnzbd reports the folder.
/// Whose file is whose can't be told: nothing is imported, and the log
/// names the Sorter, once.
#[tokio::test]
async fn a_job_in_a_shared_folder_waits_and_the_log_names_the_sorter() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let sab = Sab::default();
    sab.configure(json!({"sorters": sorter()}));
    let (fx, _server) = grab_in(&sab).await;
    let season = fx.source_dir.join("Show Title/Season 1");
    write(&season.join("Show Title - S01E04 -.mkv"));
    write(&season.join("Show Title - S01E05 -.mkv"));
    sab.set(vec![], vec![finished(JOB, RELEASE, &season)]);

    for _ in 0..2 {
        post_processing::run_once(&fx.state).await;
    }

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert_eq!(landed(&fx), Vec::<String>::new());
    let said = details(&fx, "Import waiting for").await;
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("Sorter 'Series Sorting'"), "{said:?}");
    assert!(said[0].contains(&season.display().to_string()), "{said:?}");
}

// ── A history that keeps nothing ─────────────────────────────────────

/// History Retention "Delete all completed jobs": the job is in the queue,
/// then nowhere. The line that ends the grab says why.
#[tokio::test]
async fn the_log_says_when_sabnzbd_forgets_every_finished_job() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (retention, named) in [("all-delete", true), ("all-archive", true), ("all", false)] {
        let sab = Sab::default();
        sab.configure(json!({"misc": {"history_retention_option": retention}}));
        let (fx, _server) = grab_in(&sab).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "removed");
        let said = details(&fx, "Item removed from download client").await;
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(
            said[0].contains("Set History Retention to Keep all jobs"),
            named,
            "{retention}: {said:?}"
        );
    }
}

// ── SABnzbd's own file list ──────────────────────────────────────────

/// SABnzbd lists what was posted, the par2 first and its numbers as text.
/// The import goes by the unpacked folder.
#[tokio::test]
async fn an_import_never_goes_by_sabnzbds_list_of_posted_files() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let sab = Sab::default();
    let posted = |name: &str| json!({"filename": name, "mb": "0.05", "mbleft": "0.00"});
    sab.list_files(vec![posted("show.par2"), posted("show.part01.rar")]);
    let (fx, _server) = grab_in(&sab).await;
    let folder = fx.source_dir.join(RELEASE);
    write(&folder.join(format!("{RELEASE}.mkv")));
    sab.set(vec![], vec![finished(JOB, RELEASE, &folder)]);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx).len(), 1);
}

// ── Remove and Cancel, with the files ────────────────────────────────

/// The queue's Remove.
async fn answer_to_remove(fx: &ImportFixture, delete_files: bool) -> Value {
    let form = json!({"hash": JOB, "client_id": 1, "delete_files": delete_files});
    let Json(answer) = crate::handlers::downloads::api_delete_torrent(
        State(fx.state.clone()),
        Json(serde_json::from_value(form).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(answer["ok"], true);
    answer
}

/// The queue's Remove. The path files were left at, if any.
async fn remove(fx: &ImportFixture, delete_files: bool) -> Option<String> {
    let answer = answer_to_remove(fx, delete_files).await;
    assert_eq!(answer["files_not_found"], Value::Null, "{answer}");
    answer["files_left"].as_str().map(str::to_string)
}

/// Rid of the job with its files, by the queue's Remove or by Cancel
/// download: (where files were left, where they were not found).
async fn rid_of(fx: &ImportFixture, cancel: bool) -> (Option<String>, Option<String>) {
    let (left, missing) = if cancel {
        let (_, Json(answer)) = crate::handlers::library::episodes::cancel_pending_episode(
            State(fx.state.clone()),
            UrlPath((fx.series_id, 5)),
            Query(Default::default()),
        )
        .await;
        assert_eq!(answer["cancelled"], 1, "{answer}");
        assert_eq!(answer["torrent_failures"], json!([]));
        (
            answer["files_left"][0].clone(),
            answer["files_not_found"][0].clone(),
        )
    } else {
        let answer = answer_to_remove(fx, true).await;
        (
            answer["files_left"].clone(),
            answer["files_not_found"].clone(),
        )
    };
    let text = |value: Value| value.as_str().map(str::to_string);
    (text(left), text(missing))
}

async fn set_download_path(fx: &ImportFixture, client_id: i64, path: &Path) {
    sqlx::query("UPDATE download_clients SET download_path = ? WHERE id = ?")
        .bind(path.display().to_string())
        .bind(client_id)
        .execute(&fx.db)
        .await
        .unwrap();
}

/// A torrent client beside SABnzbd, with the folder Ryokan sees its files
/// in. `None` is one that is switched off.
async fn add_torrent_client(
    fx: &ImportFixture,
    download_path: &Path,
    client: Option<RecordingClient>,
) {
    sqlx::query(
        "INSERT INTO download_clients (id, name, kind, url, enabled) \
         VALUES (2, 'Torrents', 'qbittorrent', 'http://127.0.0.1:9', ?)",
    )
    .bind(client.is_some())
    .execute(&fx.db)
    .await
    .unwrap();
    set_download_path(fx, 2, download_path).await;
    if let Some(client) = client {
        let sab = fx.state.client_by_id(1).await.unwrap();
        install_pool(
            &fx.state,
            vec![(1, sab, false), (2, Arc::new(client), true)],
        )
        .await;
    }
}

/// A torrent as its client lists it.
fn seeding(save_path: &str, content_path: &str) -> DownloadItem {
    DownloadItem {
        save_path: save_path.to_string(),
        content_path: content_path.to_string(),
        ..fake_torrent(TORRENT, DownloadItemState::Seeding)
    }
}

/// `complete/anime` with the job's folder, and another job's beside it.
fn two_jobs(fx: &ImportFixture) -> (PathBuf, PathBuf) {
    let category = fx.source_dir.join("complete/anime");
    let own = category.join(RELEASE);
    let other = category.join("[Group] Show Title - 06 (1080p)");
    write(&own.join(format!("{RELEASE}.mkv")));
    write(&other.join("06.mkv"));
    (own, other)
}

#[tokio::test]
async fn removing_a_finished_job_with_its_files_takes_its_folder_and_nothing_else() {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let (own, other) = two_jobs(&fx);
    // As SABnzbd reports a job of one file.
    sab.set(
        vec![],
        vec![
            finished(JOB, RELEASE, &own.join(format!("{RELEASE}.mkv"))),
            finished("other", "[Group] Show Title - 06 (1080p)", &other),
        ],
    );

    assert_eq!(remove(&fx, true).await, None);

    assert_eq!(sab.deleted(), vec![JOB]);
    assert!(!own.exists());
    assert!(other.join("06.mkv").exists());
}

#[tokio::test]
async fn removing_a_finished_job_without_its_files_keeps_them() {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let (own, _) = two_jobs(&fx);
    sab.set(vec![], vec![finished(JOB, RELEASE, &own)]);

    assert_eq!(remove(&fx, false).await, None);

    assert_eq!(sab.deleted(), vec![JOB]);
    assert!(own.join(format!("{RELEASE}.mkv")).exists());
}

/// SABnzbd in a container of its own: its path is found through the
/// client row's Download path.
#[tokio::test]
async fn the_job_folder_is_looked_for_where_ryokan_sees_it() {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let (own, other) = two_jobs(&fx);
    sqlx::query("UPDATE download_clients SET download_path = ? WHERE id = 1")
        .bind(fx.source_dir.join("complete").display().to_string())
        .execute(&fx.db)
        .await
        .unwrap();
    let inside = Path::new("/sab/complete/anime").join(RELEASE);
    sab.set(vec![], vec![finished(JOB, RELEASE, &inside)]);

    assert_eq!(remove(&fx, true).await, None);

    assert!(!own.exists());
    assert!(other.exists());
}

/// Cancel download, for a finished job the import still waits on.
#[tokio::test]
async fn cancelling_a_finished_job_takes_its_folder() {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let (own, other) = two_jobs(&fx);
    sab.set(vec![], vec![finished(JOB, RELEASE, &own)]);

    let (_, Json(answer)) = crate::handlers::library::episodes::cancel_pending_episode(
        State(fx.state.clone()),
        UrlPath((fx.series_id, 5)),
        Query(Default::default()),
    )
    .await;

    assert_eq!(answer["cancelled"], 1, "{answer}");
    assert_eq!(answer["files_left"], json!([]));
    assert_eq!(sab.deleted(), vec![JOB]);
    assert!(!own.exists());
    assert!(other.exists());
}

/// What is not shown to be the job's alone is left, and the answer says
/// where it is. The job itself always goes.
#[tokio::test]
async fn files_that_may_be_someone_elses_are_left_and_named() {
    type Arrange = fn(&ImportFixture) -> (PathBuf, Vec<Value>);
    let cases: [(&str, Arrange); 5] = [
        ("another job saved in the same folder", |fx| {
            let (own, _) = two_jobs(fx);
            let again = finished("again", RELEASE, &own);
            (own, vec![again])
        }),
        ("another job saved inside it", |fx| {
            let (own, _) = two_jobs(fx);
            let inner = finished("inner", "Extras", &own.join("Extras"));
            (own, vec![inner])
        }),
        ("a link", |fx| {
            let real = fx.source_dir.join("elsewhere");
            write(&real.join("kept.mkv"));
            let link = fx.source_dir.join(RELEASE);
            std::os::unix::fs::symlink(&real, &link).unwrap();
            (link, vec![])
        }),
        ("in the library", |fx| {
            let folder = fx.media_root.path().join(RELEASE);
            write(&folder.join("05.mkv"));
            (folder, vec![])
        }),
        ("another client's whole download folder", |fx| {
            let folder = fx.source_dir.join(RELEASE);
            write(&folder.join("complete/06.mkv"));
            (folder, vec![])
        }),
    ];
    for (case, arrange) in cases {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        let (path, others) = arrange(&fx);
        if case.contains("download folder") {
            let none = RecordingClient::new(vec![]);
            add_torrent_client(&fx, &path.join("complete"), Some(none)).await;
        }
        let mut history = vec![finished(JOB, RELEASE, &path)];
        history.extend(others);
        sab.set(vec![], history);

        let left = remove(&fx, true).await;

        assert!(path.exists(), "{case}");
        assert_eq!(sab.deleted(), vec![JOB], "{case}");
        assert_eq!(left.as_deref(), path.to_str(), "{case}");
    }
}

/// No media root: nothing shows the folder is outside the library.
#[tokio::test]
async fn with_no_media_root_the_files_are_left() {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let (own, _) = two_jobs(&fx);
    set_config(&fx, "UPDATE config SET media_root = ''").await;
    sab.set(vec![], vec![finished(JOB, RELEASE, &own)]);

    assert_eq!(remove(&fx, true).await.as_deref(), own.to_str());

    assert!(own.exists());
}

/// Files the user deleted by hand are not said to be left.
#[tokio::test]
async fn a_job_whose_files_are_gone_leaves_nothing_to_say() {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let (own, _) = two_jobs(&fx);
    std::fs::remove_dir_all(&own).unwrap();
    sab.set(vec![], vec![finished(JOB, RELEASE, &own)]);

    assert_eq!(remove(&fx, true).await, None);
    assert_eq!(sab.deleted(), vec![JOB]);
    assert_eq!(
        grabbed_torrents::client_removed_at(&fx.db, fx.grab_id).await,
        None
    );
}

// ── A misgrab, with the files ────────────────────────────────────────

/// The job judged a misgrab, and removed by the sweep or by Dismiss.
async fn remove_as_misgrab(fx: &ImportFixture, dismiss: bool) -> (String, String) {
    grabbed_torrents::stamp_verification(&fx.db, fx.grab_id, "misgrab", "{}")
        .await
        .unwrap();
    let grab = || grabbed_torrents::get_by_id(&fx.db, fx.grab_id);
    if dismiss {
        crate::handlers::library::misgrabs::dismiss_misgrab(
            State(fx.state.clone()),
            HxRequest(true),
            UrlPath(fx.grab_id),
        )
        .await;
    } else {
        let grab = grab().await.unwrap().unwrap();
        misgrab::remediate(&fx.state, &grab, false).await.unwrap();
    }
    let grab = grab().await.unwrap().unwrap();
    (grab.state, grab.misgrab_action.unwrap())
}

/// The client's switch is about what Ryokan removes by itself. Off, SABnzbd
/// keeps the job and its files until a person dismisses it.
#[tokio::test]
async fn a_misgrab_leaves_sabnzbd_with_its_files_unless_the_client_keeps_them() {
    for (switch, dismiss, goes) in [
        (true, false, true),
        (false, false, false),
        (false, true, true),
    ] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        let (own, other) = two_jobs(&fx);
        set_remove_misgrabs(&fx.db, 1, switch).await.unwrap();
        sab.set(vec![], vec![finished(JOB, RELEASE, &own)]);

        let (state, action) = remove_as_misgrab(&fx, dismiss).await;

        let case = format!("switch {switch}, dismissed {dismiss}");
        assert_eq!(state, "failed", "{case}");
        let expected = if goes { "removed" } else { "removed_no_delete" };
        assert_eq!(action, expected, "{case}");
        assert_eq!(sab.deleted().len(), usize::from(goes), "{case}");
        assert_eq!(own.exists(), !goes, "{case}");
        assert!(other.join("06.mkv").exists(), "{case}");
    }
}

/// What another download has there, or the library links to, stays.
#[tokio::test]
async fn a_misgrabs_files_in_use_elsewhere_are_left() {
    for in_library in [false, true] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        let (own, _) = two_jobs(&fx);
        let mut history = vec![finished(JOB, RELEASE, &own)];
        if in_library {
            let season = fx.media_root.path().join("Show Title/Season 01");
            std::fs::create_dir_all(&season).unwrap();
            let episode = season.join("Show Title - S01E05.mkv");
            std::os::unix::fs::symlink(own.join(format!("{RELEASE}.mkv")), episode).unwrap();
        } else {
            history.push(finished("again", RELEASE, &own));
        }
        sab.set(vec![], history);

        let (_, action) = remove_as_misgrab(&fx, false).await;

        assert_eq!(action, "removed", "in library: {in_library}");
        assert_eq!(sab.deleted(), vec![JOB]);
        assert!(own.join(format!("{RELEASE}.mkv")).exists());
        let said = details(&fx, "Removed '").await;
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains(&own.display().to_string()), "{said:?}");
    }
}

/// How Ryokan can know of the torrent.
enum Known {
    /// Not at all: added by hand, or gone from its client.
    No,
    /// By where its own grab finished.
    ByGrab,
    /// Its client lists it, at (save path, content path).
    Listed(&'static str, &'static str),
    /// As `Listed`, and Ryokan reaches the client's folder by a link.
    Linked(&'static str, &'static str),
    /// Its client does not answer.
    NoAnswer,
    /// Its client is switched off.
    TurnedOff,
}

/// SABnzbd saves where Ryokan can't see (its image's default), and its
/// Download path is the folder the torrents are in. The torrent of the same
/// release looks like the job's files, and stays.
#[tokio::test]
async fn a_torrent_of_the_release_outlives_the_usenet_job() {
    const COMPLETE: &str = "/config/Downloads/complete";
    const PACK: &str = "anime/[Group] Show Title - 05 (1080p)";
    let one_file = format!("{MIRRORED}/{MIRRORED}");
    // (what SABnzbd reports, the job's name, the torrent's files, what is
    // at the job's place, how the torrent is known)
    let cases: [(String, &str, String, String, Known); 11] = [
        (
            format!("anime/{one_file}"),
            MIRRORED,
            format!("anime/{MIRRORED}"),
            format!("anime/{MIRRORED}"),
            Known::No,
        ),
        // Without the category's folder in common.
        (
            format!("tv/{one_file}"),
            MIRRORED,
            MIRRORED.to_string(),
            MIRRORED.to_string(),
            Known::No,
        ),
        // Several files, or a category without job folders: the path is
        // the video's either way.
        (
            format!("anime/{MIRRORED}"),
            MIRRORED,
            format!("anime/{MIRRORED}"),
            format!("anime/{MIRRORED}"),
            Known::No,
        ),
        (
            PACK.to_string(),
            RELEASE,
            format!("{PACK}/05.mkv"),
            PACK.to_string(),
            Known::ByGrab,
        ),
        (
            PACK.to_string(),
            RELEASE,
            format!("{PACK}/05.mkv"),
            PACK.to_string(),
            Known::Listed(
                "/downloads/anime",
                "/downloads/anime/[Group] Show Title - 05 (1080p)",
            ),
        ),
        (
            PACK.to_string(),
            RELEASE,
            format!("{PACK}/05.mkv"),
            PACK.to_string(),
            Known::Linked(
                "/downloads/anime",
                "/downloads/anime/[Group] Show Title - 05 (1080p)",
            ),
        ),
        // The torrent's one file, in a folder made for it.
        (
            PACK.to_string(),
            RELEASE,
            format!("{PACK}/05.mkv"),
            PACK.to_string(),
            Known::Listed(
                "/downloads/anime/[Group] Show Title - 05 (1080p)",
                "/downloads/anime/[Group] Show Title - 05 (1080p)/05.mkv",
            ),
        ),
        // One folder of the torrent's.
        (
            PACK.to_string(),
            RELEASE,
            format!("{PACK}/05.mkv"),
            PACK.to_string(),
            Known::Listed("/downloads", "/downloads/anime"),
        ),
        (
            PACK.to_string(),
            RELEASE,
            format!("{PACK}/05.mkv"),
            PACK.to_string(),
            Known::NoAnswer,
        ),
        (
            PACK.to_string(),
            RELEASE,
            format!("{PACK}/05.mkv"),
            PACK.to_string(),
            Known::TurnedOff,
        ),
        // The category makes no job folders.
        (
            format!("{PACK}.mkv"),
            RELEASE,
            format!("{PACK}.mkv"),
            format!("{PACK}.mkv"),
            Known::Listed(
                "/downloads/anime",
                "/downloads/anime/[Group] Show Title - 05 (1080p).mkv",
            ),
        ),
    ];
    for (case, (storage, job, files, at, known)) in cases.iter().enumerate() {
        for cancel in [false, true] {
            let sab = Sab::default();
            let (fx, _server) = grab_in(&sab).await;
            set_download_path(&fx, 1, &fx.source_dir).await;
            let torrent = fx.source_dir.join(files);
            write(&torrent);
            let links = tempfile::tempdir().unwrap();
            match known {
                Known::No => {
                    let none = RecordingClient::new(vec![]);
                    add_torrent_client(&fx, &fx.source_dir, Some(none)).await;
                }
                Known::ByGrab => {
                    let none = RecordingClient::new(vec![]);
                    add_torrent_client(&fx, &fx.source_dir, Some(none)).await;
                    let id = grabbed_torrents::record_grab(
                        &fx.db,
                        TORRENT,
                        job,
                        fx.series_id,
                        &[6],
                        false,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    let finished_at = fx.source_dir.join(at).display().to_string();
                    grabbed_torrents::stamp_client_content_path(&fx.db, id, &finished_at)
                        .await
                        .unwrap();
                }
                Known::Listed(save_path, content_path) => {
                    let lists = RecordingClient::new(vec![seeding(save_path, content_path)]);
                    add_torrent_client(&fx, &fx.source_dir, Some(lists)).await;
                }
                Known::Linked(save_path, content_path) => {
                    let link = links.path().join("torrents");
                    std::os::unix::fs::symlink(&fx.source_dir, &link).unwrap();
                    let lists = RecordingClient::new(vec![seeding(save_path, content_path)]);
                    add_torrent_client(&fx, &link, Some(lists)).await;
                }
                Known::NoAnswer => {
                    let fails = RecordingClient::failing();
                    add_torrent_client(&fx, &fx.source_dir, Some(fails)).await;
                }
                Known::TurnedOff => add_torrent_client(&fx, &fx.source_dir, None).await,
            }
            let storage = Path::new(COMPLETE).join(storage);
            sab.set(vec![], vec![finished(JOB, job, &storage)]);

            let (left, missing) = rid_of(&fx, cancel).await;

            let case = format!("case {case}, cancel {cancel}");
            assert!(torrent.exists(), "{case}: the torrent's files went");
            assert_eq!(sab.deleted(), vec![JOB], "{case}");
            assert_eq!(left.as_deref(), fx.source_dir.join(at).to_str(), "{case}");
            assert_eq!(missing, None, "{case}");
        }
    }
}

/// The torrent is one the user added to qBittorrent: no category, and saved
/// at the top of the folder. The real `QbitClient`, which lists Ryokan's
/// category for everything else.
#[tokio::test]
async fn a_torrent_added_by_hand_outlives_the_usenet_job() {
    for cancel in [false, true] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        set_download_path(&fx, 1, &fx.source_dir).await;
        let torrent = fx.source_dir.join(RELEASE).join("05.mkv");
        write(&torrent);
        let qbit = MockServer::start().await;
        let answer = |route: &str, body: ResponseTemplate| {
            Mock::given(path(route.to_string())).respond_with(body)
        };
        answer(
            "/api/v2/auth/login",
            ResponseTemplate::new(200).set_body_string("Ok."),
        )
        .mount(&qbit)
        .await;
        Mock::given(path("/api/v2/torrents/info"))
            .and(query_param("category", "anime"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .with_priority(1)
            .mount(&qbit)
            .await;
        answer(
            "/api/v2/torrents/info",
            ResponseTemplate::new(200).set_body_json(json!([{
                "hash": TORRENT, "name": RELEASE, "size": 13, "progress": 1.0,
                "dlspeed": 0, "state": "stalledUP", "category": "", "eta": 8640000,
                "save_path": "/downloads", "content_path": format!("/downloads/{RELEASE}"),
            }])),
        )
        .mount(&qbit)
        .await;
        // The row, then the real client in place of the mock.
        let none = RecordingClient::new(vec![]);
        add_torrent_client(&fx, &fx.source_dir, Some(none)).await;
        let sabnzbd = fx.state.client_by_id(1).await.unwrap();
        let real = QbitClient::new(&qbit.uri(), "admin", "pass", "anime");
        install_pool(
            &fx.state,
            vec![(1, sabnzbd, false), (2, Arc::new(real), true)],
        )
        .await;
        let storage = Path::new("/config/Downloads/complete/anime").join(RELEASE);
        sab.set(vec![], vec![finished(JOB, RELEASE, &storage)]);

        let (left, missing) = rid_of(&fx, cancel).await;

        assert!(
            torrent.exists(),
            "cancel {cancel}: the torrent's files went"
        );
        assert_eq!(sab.deleted(), vec![JOB]);
        assert_eq!(left.as_deref(), fx.source_dir.join(RELEASE).to_str());
        assert_eq!(missing, None);
    }
}

/// The same for a job the user added to SABnzbd, in its default category.
/// Ryokan's job is gone from disk, its category's folder with it.
#[tokio::test]
async fn a_job_added_by_hand_outlives_ryokans_of_the_same_release() {
    for cancel in [false, true] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        set_download_path(&fx, 1, &fx.source_dir).await;
        let by_hand = fx.source_dir.join(RELEASE).join("05.mkv");
        write(&by_hand);
        let complete = Path::new("/config/Downloads/complete");
        let mut other = finished("by-hand", RELEASE, &complete.join(RELEASE));
        other["category"] = json!("*");
        let own = finished(JOB, RELEASE, &complete.join("anime").join(RELEASE));
        sab.set(vec![], vec![own, other]);

        let (left, missing) = rid_of(&fx, cancel).await;

        assert!(
            by_hand.exists(),
            "cancel {cancel}: the other job's files went"
        );
        assert_eq!(sab.deleted(), vec![JOB]);
        assert_eq!(left.as_deref(), fx.source_dir.join(RELEASE).to_str());
        assert_eq!(missing, None);
    }
}

/// A torrent client with nothing at the job's place does not keep its files:
/// neither other torrents in the same folder, nor the same release in the
/// torrents' own folder.
#[tokio::test]
async fn a_torrent_somewhere_else_does_not_keep_the_jobs_files() {
    for cancel in [false, true] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        let (usenet, torrents) = (fx.source_dir.join("usenet"), fx.source_dir.join("torrents"));
        set_download_path(&fx, 1, &usenet).await;
        let own = usenet.join("anime").join(RELEASE);
        let torrent = torrents.join("anime").join(RELEASE).join("05.mkv");
        write(&own.join("05.mkv"));
        write(&torrent);
        let same = format!("/downloads/anime/{RELEASE}");
        let lists = RecordingClient::new(vec![
            seeding("/downloads/anime", &same),
            seeding(
                "/downloads/anime",
                "/downloads/anime/[Group] Show Title - 06",
            ),
        ]);
        add_torrent_client(&fx, &torrents, Some(lists)).await;
        let grab =
            grabbed_torrents::record_grab(&fx.db, TORRENT, RELEASE, fx.series_id, &[6], false)
                .await
                .unwrap()
                .unwrap();
        let finished_at = torrent.parent().unwrap().display().to_string();
        grabbed_torrents::stamp_client_content_path(&fx.db, grab, &finished_at)
            .await
            .unwrap();
        let storage = Path::new("/config/Downloads/complete/anime").join(RELEASE);
        sab.set(vec![], vec![finished(JOB, RELEASE, &storage)]);

        assert_eq!(rid_of(&fx, cancel).await, (None, None));

        assert!(!own.exists());
        assert!(own.parent().unwrap().is_dir());
        assert!(torrent.exists());
    }
}

/// Two client rows can be one SABnzbd. The job in the other's list is this
/// one, not another download.
#[tokio::test]
async fn the_same_job_in_a_second_clients_list_does_not_keep_its_files() {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let (own, other) = two_jobs(&fx);
    let at = own.display().to_string();
    let itself = DownloadItem {
        hash: JOB.to_string(),
        ..seeding(&at, &at)
    };
    let lists = RecordingClient::new(vec![itself]);
    add_torrent_client(&fx, Path::new(""), Some(lists)).await;
    sab.set(vec![], vec![finished(JOB, RELEASE, &own)]);

    assert_eq!(remove(&fx, true).await, None);

    assert!(!own.exists());
    assert!(other.exists());
}

/// The job's folder is gone from the folder it was saved in. One of its name
/// higher up is not the job's, though no client and no grab knows of it.
#[tokio::test]
async fn a_folder_of_the_jobs_name_elsewhere_is_not_taken_for_it() {
    for (seen_as_reported, cancel) in [(false, false), (false, true), (true, false), (true, true)] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        set_download_path(&fx, 1, &fx.source_dir).await;
        let category = fx.source_dir.join("complete/anime");
        std::fs::create_dir_all(&category).unwrap();
        let torrent = fx.source_dir.join(RELEASE).join("05.mkv");
        write(&torrent);
        let saved_in = if seen_as_reported {
            category.clone()
        } else {
            PathBuf::from("/sab/complete/anime")
        };
        sab.set(
            vec![],
            vec![finished(JOB, RELEASE, &saved_in.join(RELEASE))],
        );

        let (left, missing) = rid_of(&fx, cancel).await;

        assert!(torrent.exists(), "the torrent's folder went");
        assert_eq!(left, None);
        let looked_for = category.join(RELEASE).display().to_string();
        assert_eq!(missing, (!seen_as_reported).then_some(looked_for));
    }
}

/// A job added by hand and named like the category, with a folder of its own
/// and without one: its folder and the whole category's have one name.
#[tokio::test]
async fn a_job_named_like_a_folder_above_it_leaves_that_folder() {
    for file in ["anime/x.mkv", "x.mkv"] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        let category = fx.source_dir.join("complete/anime");
        let own = category.join(file);
        write(&own);
        let other = category.join("[Group] Show Title - 06 (1080p)/06.mkv");
        write(&other);
        sab.set(vec![], vec![finished(JOB, "anime", &own)]);

        assert_eq!(remove(&fx, true).await.as_deref(), category.to_str());

        assert!(own.exists() && other.exists(), "{file}");
        assert_eq!(sab.deleted(), vec![JOB]);
    }
}

/// Two jobs' files in one season folder: nothing says which is whose, and
/// the answer names the folder.
#[tokio::test]
async fn files_in_a_shared_folder_are_left_and_named() {
    let sab = Sab::default();
    let (fx, _server) = grab_in(&sab).await;
    let season = fx.source_dir.join("complete/anime/Show Title/Season 1");
    let files = ["04", "05"].map(|ep| season.join(format!("Show Title - S01E{ep} -.mkv")));
    files.iter().for_each(|file| write(file));
    sab.set(vec![], vec![finished(JOB, RELEASE, &season)]);

    assert_eq!(remove(&fx, true).await.as_deref(), season.to_str());

    assert!(files.iter().all(|file| file.exists()));
}

/// Files Ryokan can't find are not said to be deleted, and the answer says
/// where it looked: no Download path set, or one that is another folder.
#[tokio::test]
async fn files_ryokan_cannot_find_are_said_to_be_missing() {
    let saved_at = format!("/config/Downloads/complete/anime/{RELEASE}");
    for (download_path, category_there) in [(false, false), (true, false), (true, true)] {
        for cancel in [false, true] {
            let sab = Sab::default();
            let (fx, _server) = grab_in(&sab).await;
            let mut looked_for = PathBuf::from(&saved_at);
            if download_path {
                set_download_path(&fx, 1, &fx.source_dir).await;
                looked_for = fx.source_dir.join(RELEASE);
            }
            if category_there {
                std::fs::create_dir_all(fx.source_dir.join("anime")).unwrap();
                looked_for = fx.source_dir.join("anime").join(RELEASE);
            }
            sab.set(vec![], vec![finished(JOB, RELEASE, Path::new(&saved_at))]);

            let (left, missing) = rid_of(&fx, cancel).await;

            assert_eq!(left, None);
            assert_eq!(missing.as_deref(), looked_for.to_str());
            let said = details(&fx, "Removed '").await;
            assert_eq!(said.len(), 1, "{said:?}");
            assert!(said[0].contains(&saved_at), "{said:?}");
        }
    }
}

/// An episode in the library can be a link into the job's folder, and the
/// folder is all there is of it then.
#[tokio::test]
async fn a_job_the_library_links_to_keeps_its_files() {
    for cancel in [false, true] {
        let sab = Sab::default();
        let (fx, _server) = grab_in(&sab).await;
        let (own, _) = two_jobs(&fx);
        let season = fx.media_root.path().join("Show Title/Season 01");
        std::fs::create_dir_all(&season).unwrap();
        let episode = season.join("Show Title - S01E05.mkv");
        std::os::unix::fs::symlink(own.join(format!("{RELEASE}.mkv")), &episode).unwrap();
        sab.set(vec![], vec![finished(JOB, RELEASE, &own)]);

        let (left, missing) = rid_of(&fx, cancel).await;

        assert_eq!((left.as_deref(), missing), (own.to_str(), None));
        assert_eq!(sab.deleted(), vec![JOB]);
        assert!(episode.exists());
        let said = details(&fx, "Removed '").await;
        assert!(said[0].contains("the library uses them"), "{said:?}");
    }
}
