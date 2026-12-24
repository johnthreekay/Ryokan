//! Library Import and the import of a download, at once on one series. Each
//! looks for the episode's file and then places its own, so the second to
//! finish would put its file over the first one's.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::POST_PROC_TEST_SERIALIZER;
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::services::manual_import::import::{ImportOptions, ImportReport, run_import};
use crate::services::manual_import::{
    CandidateFile, DEFAULT_MONITOR, ImportMode, ImportSession, SeriesGroup, SessionStatus,
    parse::TitleSource, resolve_existing, session,
};
use crate::services::{anilist::AnimeEntry, post_processing, recycle};

const DOWNLOAD: [&str; 1] = ["[G] Show Title - 01 (1080p).mkv"];
const DOWNLOAD_TITLE: &str = "[G] Show Title - 01 (1080p)";
const USERS_BODY: &str = "the user's own remux";

/// The user's own copy of episode 1, reviewed and ready to be moved into
/// the fixture's series. Its file was renumbered, so it is filed under the
/// name a download of the episode gets.
async fn reviewed_import(fx: &ImportFixture, folder: &Path) -> (String, PathBuf) {
    let file_name = "Show Title - 14 [BD Remux].mkv";
    let path = folder.join(file_name);
    std::fs::create_dir_all(folder).unwrap();
    std::fs::write(&path, USERS_BODY).unwrap();
    let file = CandidateFile {
        path: path.clone(),
        rel_path: file_name.into(),
        file_name: file_name.into(),
        size_bytes: USERS_BODY.len() as u64,
        parsed_title: Some("Show Title".into()),
        title_source: TitleSource::Filename,
        season: None,
        episode: Some(1),
        year: None,
        group: None,
        quality_label: "Bluray-1080p Remux".into(),
        selected: true,
        unticked_for: None,
        episode_count: 1,
        special: false,
        special_by_place: false,
        source_episode: Some(14),
    };
    let entry = AnimeEntry {
        id: 1,
        id_mal: None,
        title_romaji: "Show Title".into(),
        title_english: "Show Title".into(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: String::new(),
        episodes: Some(12),
        season_year: Some(2020),
        source: "anilist".into(),
        average_score: None,
    };
    let mut group = SeriesGroup {
        key: "show title".into(),
        parsed_title: "Show Title".into(),
        season: None,
        tmdb_season: None,
        year: None,
        query: "Show Title".into(),
        files: vec![file],
        candidates: vec![entry],
        pick: Some(0),
        picked_by_hand: false,
        low_confidence: false,
        search_error: None,
        skipped: false,
        existing: None,
        resolved_by_id: false,
        mapping_note: None,
        search_results: Vec::new(),
        monitor: DEFAULT_MONITOR.to_string(),
    };
    resolve_existing(&fx.db, &mut group).await;
    assert_eq!(group.existing.as_ref().map(|s| s.id), Some(fx.series_id));
    let mut s = ImportSession::new(
        session::mint_id(),
        folder.to_path_buf(),
        ImportMode::Move,
        false,
        false,
    );
    s.status = SessionStatus::Ready;
    s.stats.files = 1;
    s.groups = vec![group];
    let id = s.id.clone();
    session::insert(&fx.state.import_sessions, s);
    (id, path)
}

fn start(
    fx: &ImportFixture,
    session_id: &str,
) -> tokio::task::JoinHandle<Result<ImportReport, String>> {
    let options = ImportOptions {
        hydrate_metadata: false,
    };
    tokio::spawn(run_import(
        fx.state.clone(),
        session_id.to_string(),
        options,
    ))
}

/// What the videos below `root` hold.
fn bodies(root: &Path) -> Vec<String> {
    let mut found: Vec<String> = walkdir::WalkDir::new(root)
        .into_iter()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "mkv"))
        .map(|e| {
            let body = std::fs::read(e.path()).unwrap();
            String::from_utf8_lossy(&body[..body.len().min(20)]).into_owned()
        })
        .collect();
    found.sort();
    found
}

/// Whether a copy into the library is under way.
fn copying(media: &Path) -> bool {
    walkdir::WalkDir::new(media)
        .into_iter()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with(".ryokan-tmp"))
}

async fn set_config(fx: &ImportFixture, column: &'static str, path: &Path) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE config SET {column} = ? WHERE id = 1"
    )))
    .bind(path.to_string_lossy().into_owned())
    .execute(&fx.db)
    .await
    .unwrap();
}

/// The download is being imported when Library Import is confirmed. It
/// waits, finds the episode has a file, and leaves the user's where it is.
#[tokio::test]
async fn library_import_waits_for_the_download_and_sees_its_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("atoncewaits", DOWNLOAD_TITLE, &[1], false, &DOWNLOAD).await;
    let old_library = tempfile::TempDir::new().unwrap();
    let (session_id, users) = reviewed_import(&fx, old_library.path()).await;

    let filing =
        post_processing::files_into(&fx.db, fx.series_id).expect("nothing else files here");
    let import = start(&fx, &session_id);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!import.is_finished(), "it waits for the download");
    assert!(users.exists());
    // The download lands where Library Import was going to file its own.
    let season = fx.media_root.path().join("Show Title/Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let landed = season.join("Show Title - S01E01.mkv");
    std::fs::write(&landed, "video content").unwrap();
    drop(filing);

    let report = import.await.unwrap().unwrap();
    assert_eq!(
        (report.files_written, report.files_replaced),
        (0, 0),
        "{report:?}"
    );
    assert_eq!(std::fs::read_to_string(&landed).unwrap(), "video content");
    assert_eq!(std::fs::read_to_string(&users).unwrap(), USERS_BODY);
}

/// The other way round: the download waits for Library Import, and is then
/// weighed against the file that brought.
#[tokio::test]
async fn a_download_waits_for_library_import() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("atonceheld", DOWNLOAD_TITLE, &[1], false, &DOWNLOAD).await;
    write_sources(&fx, &DOWNLOAD);

    let filing = post_processing::library_import_into(&fx.db, fx.series_id).await;
    post_processing::run_once(&fx.state).await;
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("pending", ""));
    assert_eq!(bodies(fx.media_root.path()), Vec::<String>::new());

    drop(filing);
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(bodies(fx.media_root.path()), vec!["video content"]);
}

/// Cancel is answered during the wait too.
#[tokio::test]
async fn library_import_can_be_canceled_while_it_waits() {
    let fx = seed_import_fixture("atoncecancel", DOWNLOAD_TITLE, &[1], false, &DOWNLOAD).await;
    let old_library = tempfile::TempDir::new().unwrap();
    let (session_id, users) = reviewed_import(&fx, old_library.path()).await;

    let _filing =
        post_processing::files_into(&fx.db, fx.series_id).expect("nothing else files here");
    let import = start(&fx, &session_id);
    tokio::time::sleep(Duration::from_millis(100)).await;
    session::get(&fx.state.import_sessions, &session_id)
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);

    let report = tokio::time::timeout(Duration::from_secs(10), import)
        .await
        .expect("the import ends")
        .unwrap()
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(report.files_written, 0);
    assert!(users.exists());
}

/// Both for real: a download copied to the library's disk, which takes a
/// while, and Library Import confirmed meanwhile. Whichever goes first,
/// the user's file is in one of the places it can be.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_users_file_survives_both_imports_at_once() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let Ok(library_disk) = tempfile::TempDir::new_in("/dev/shm") else {
        return;
    };
    let fx = seed_import_fixture("atonceboth", DOWNLOAD_TITLE, &[1], false, &DOWNLOAD).await;
    let media = library_disk.path().join("media");
    let bin = library_disk.path().join("recycled");
    std::fs::create_dir_all(&media).unwrap();
    set_config(&fx, "media_root", &media).await;
    set_config(&fx, "recycle_bin_path", &bin).await;
    let (session_id, _) = reviewed_import(&fx, &library_disk.path().join("old anime")).await;
    write_sources(&fx, &DOWNLOAD);
    let mut download = b"download of the show".to_vec();
    download.resize(96 * 1024 * 1024, 7);
    std::fs::write(fx.source_dir.join(DOWNLOAD[0]), &download).unwrap();

    // Library Import is confirmed as soon as the copy shows.
    let state = fx.state.clone();
    let pass = tokio::spawn(async move { post_processing::run_once(&state).await });
    while !copying(&media) && !pass.is_finished() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let import = start(&fx, &session_id);
    pass.await.unwrap();
    import.await.unwrap().unwrap();

    let found = bodies(library_disk.path());
    assert!(
        found.iter().any(|body| body == USERS_BODY),
        "the user's file is gone: {found:?}"
    );
}

/// Anything else can put a file there during the copy as well (the user's
/// own file manager). It is not written over: the next pass weighs it like
/// any file of the library, and what is replaced goes to the bin.
#[tokio::test]
async fn a_file_that_turns_up_during_the_copy_is_weighed_not_overwritten() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let Ok(library_disk) = tempfile::TempDir::new_in("/dev/shm") else {
        return;
    };
    let fx = seed_import_fixture("atoncemoved", DOWNLOAD_TITLE, &[1], false, &DOWNLOAD).await;
    let media = library_disk.path().join("media");
    let bin = library_disk.path().join("recycled");
    std::fs::create_dir_all(&media).unwrap();
    if recycle::same_filesystem(&media, fx.media_root.path()) != Some(false) {
        return;
    }
    set_config(&fx, "media_root", &media).await;
    set_config(&fx, "recycle_bin_path", &bin).await;
    write_sources(&fx, &DOWNLOAD);
    let mut download = b"download of the show".to_vec();
    download.resize(96 * 1024 * 1024, 7);
    std::fs::write(fx.source_dir.join(DOWNLOAD[0]), &download).unwrap();
    let users = library_disk.path().join("remux.mkv");
    std::fs::write(&users, USERS_BODY).unwrap();

    let watched = media.clone();
    let mover = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            for entry in walkdir::WalkDir::new(&watched).into_iter().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(name) = name.strip_suffix(".ryokan-tmp") {
                    let dest = entry.path().with_file_name(name);
                    std::fs::rename(&users, &dest).unwrap();
                    return Some(dest);
                }
            }
        }
        None
    });
    post_processing::run_once(&fx.state).await;
    let dest = mover.join().unwrap().expect("the copy was never seen");

    assert!(dest.exists());
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("pending", ""));
    assert_eq!(bodies(&media), vec![USERS_BODY]);
    assert!(!copying(&media), "no part of the copy is left");

    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(bodies(&media), vec!["download of the show"]);
    assert_eq!(bodies(&bin), vec![USERS_BODY]);
}
