//! Where SABnzbd leaves a finished job, and SABnzbd's own settings that
//! take it out of Ryokan's reach: a Sorter, a category without job folders,
//! a history that keeps nothing. The real `SabClient` against a scripted
//! SABnzbd.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::landed;
use super::run_once::{ImportFixture, state_and_reason};
use super::sabnzbd_failures::{JOB, RELEASE, Sab, grab_in};
use crate::models::download_clients::set_remove_completed;
use crate::services::post_processing;
use serde_json::{Value, json};
use std::path::Path;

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
