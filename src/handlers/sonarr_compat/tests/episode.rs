//! What Bazarr reads: a show's episodes with their files, the history a
//! subtitle search starts from, and the commands it sends.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::services::anibridge;
use crate::test_support::{
    ask_shim, build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series,
    seed_sonarr_enabled, sonarr_router,
};

const KEY: &str = "test-sonarr-key-01234567";

/// A library with one show in a folder of its own, of `count` episodes.
struct Library {
    app: axum::Router,
    db: SqlitePool,
    root: tempfile::TempDir,
    show: i64,
}

impl Library {
    async fn new(anilist_id: i64, title: &str, count: i32) -> Self {
        let db = in_memory_pool().await;
        seed_sonarr_enabled(&db, KEY).await;
        let root = tempfile::tempdir().unwrap();
        sqlx::query("UPDATE config SET media_root = ?")
            .bind(root.path().to_string_lossy())
            .execute(&db)
            .await
            .unwrap();
        let show = seed_series(&db, anilist_id, title).await;
        sqlx::query("UPDATE series SET episodes = ?, format = 'TV', tvdb_id = 4242, tvdb_season = 1 WHERE id = ?")
            .bind(count)
            .bind(show)
            .execute(&db)
            .await
            .unwrap();
        let app = sonarr_router(build_test_app_state(db.clone(), None));
        Self {
            app,
            db,
            root,
            show,
        }
    }

    fn add_file(&self, path: &str, bytes: usize) {
        let path = self.root.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0; bytes]).unwrap();
    }

    async fn get(&self, uri: &str) -> Value {
        let (status, _, body) = ask_shim(&self.app, KEY, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "GET {uri}: {body}");
        body
    }

    async fn episodes(&self) -> Vec<Value> {
        let uri = format!(
            "/api/v3/episode?seriesId={}&includeEpisodeFile=true",
            self.show
        );
        self.get(&uri).await.as_array().unwrap().clone()
    }
}

#[tokio::test]
async fn an_episode_with_a_file_says_where_it_is_and_one_without_says_so() {
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(100, 4242, 1, Some(12))]).await;
    let library = Library::new(100, "Show Part 2", 3).await;
    let file = "Show Part 2/Season 01/Show.Part.2.S01E02.1080p.WEB-DL.AAC2.0.H.264-Group.mkv";
    library.add_file(file, 2048);

    let episodes = library.episodes().await;
    assert_eq!(episodes.len(), 3, "{episodes:?}");
    // The second cour of a TVDB season goes by that season's numbers.
    let numbers: Vec<_> = episodes
        .iter()
        .map(|e| (e["seasonNumber"].clone(), e["episodeNumber"].clone()))
        .collect();
    assert_eq!(
        numbers,
        [
            (json!(1), json!(13)),
            (json!(1), json!(14)),
            (json!(1), json!(15))
        ]
    );
    let (missing, present) = (&episodes[0], &episodes[1]);
    assert_eq!(missing["hasFile"], false);
    assert_eq!(missing["episodeFileId"], 0);
    assert!(missing.get("episodeFile").is_none(), "{missing}");

    assert_eq!(present["hasFile"], true);
    assert_eq!(present["episodeFile"]["id"], present["episodeFileId"]);
    assert_eq!(
        present["episodeFile"]["path"],
        json!(library.root.path().join(file).to_string_lossy())
    );
    assert_eq!(present["episodeFile"]["size"], 2048);
    assert_eq!(
        present["episodeFile"]["quality"]["quality"]["name"],
        "WEBDL-1080p"
    );
    assert_eq!(present["episodeFile"]["releaseGroup"], "Group");

    // One episode by its id, and the files on their own.
    let id = present["id"].as_i64().unwrap();
    assert_eq!(
        library.get(&format!("/api/v3/episode/{id}")).await["id"],
        id
    );
    for route in ["episodeFile", "episodefile"] {
        let files = library
            .get(&format!("/api/v3/{route}?seriesId={}", library.show))
            .await;
        assert_eq!(files.as_array().unwrap().len(), 1, "{files}");
        assert_eq!(files[0]["id"], present["episodeFileId"]);
    }
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_file_of_two_episodes_is_one_file_on_both() {
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[]).await;
    let library = Library::new(100, "Show", 2).await;
    library.add_file("Show/Season 01/Show - S01E01-E02 [WEBDL-1080p].mkv", 10);

    let episodes = library.episodes().await;
    assert_eq!(episodes[0]["hasFile"], true);
    assert_eq!(episodes[0]["episodeFile"], episodes[1]["episodeFile"]);
    let files = library
        .get(&format!("/api/v3/episodefile?seriesId={}", library.show))
        .await;
    assert_eq!(files.as_array().unwrap().len(), 1, "{files}");
    anibridge::clear_cache_for_tests().await;
}

/// An episode that is in is no longer monitored in Ryokan. Bazarr skips
/// what isn't monitored, and has to get its subtitles all the same.
#[tokio::test]
async fn an_episode_that_is_in_still_counts_as_monitored() {
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[]).await;
    let library = Library::new(100, "Show", 2).await;
    library.add_file("Show/Season 01/Show - S01E01.mkv", 10);
    let monitored = |episodes: Vec<Value>| -> Vec<bool> {
        let one = |e: &Value| e["monitored"].as_bool().unwrap();
        episodes.iter().map(one).collect()
    };
    sqlx::query("UPDATE series SET monitor_mode = 'all' WHERE id = ?")
        .bind(library.show)
        .execute(&library.db)
        .await
        .unwrap();
    assert_eq!(monitored(library.episodes().await), [true, false]);
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
        .bind(library.show)
        .execute(&library.db)
        .await
        .unwrap();
    assert_eq!(monitored(library.episodes().await), [false, false]);
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn episodes_of_no_series_are_refused() {
    let library = Library::new(100, "Show", 2).await;
    for (uri, status) in [
        ("/api/v3/episode", StatusCode::BAD_REQUEST),
        ("/api/v3/episode?seriesId=999", StatusCode::NOT_FOUND),
        ("/api/v3/episode/9990001", StatusCode::NOT_FOUND),
        ("/api/v3/episodefile", StatusCode::BAD_REQUEST),
    ] {
        let answer = ask_shim(&library.app, KEY, "GET", uri, None).await;
        assert_eq!(answer.0, status, "{uri}");
    }
}

/// A film goes to Bazarr as a movie. Its file listed here as well would be
/// searched for twice.
#[tokio::test]
async fn a_film_the_radarr_side_lists_has_no_episodes_here() {
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[]).await;
    let library = Library::new(100, "Film", 1).await;
    library.add_file("Film/Film.mkv", 10);
    sqlx::query("UPDATE series SET format = 'MOVIE', tvdb_id = 0 WHERE id = ?")
        .bind(library.show)
        .execute(&library.db)
        .await
        .unwrap();
    // Without a TMDB id Bazarr has no other way to it.
    assert_eq!(library.episodes().await.len(), 1);
    anibridge::seed_tmdb_movies_for_tests(&[(777, Some(100), None)]).await;
    assert_eq!(library.episodes().await.len(), 0);
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn history_is_the_grabs_and_never_the_link() {
    let library = Library::new(100, "Show", 3).await;
    let db = &library.db;
    let one = seed_grabbed_torrent(db, library.show, "aa", "[Group] Show - 01", &[1]).await;
    let pack = seed_grabbed_torrent(db, library.show, "bb", "[Group] Show (01-03)", &[1, 2]).await;
    for (id, at) in [(one, "2026-11-26 10:00:00"), (pack, "2026-11-27 10:00:00")] {
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = ?, source_url = ? WHERE id = ?")
            .bind(at)
            .bind("https://tracker.invalid/dl?passkey=hunter2")
            .bind(id)
            .execute(db)
            .await
            .unwrap();
    }
    let episode = library.show * 10_000 + 1;
    let of_one = library
        .get(&format!("/api/v3/history?eventType=1&episodeId={episode}"))
        .await;
    let titles: Vec<_> = of_one["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["sourceTitle"].clone(), r["episodeId"].clone()))
        .collect();
    assert_eq!(
        titles,
        [
            (json!("[Group] Show (01-03)"), json!(episode)),
            (json!("[Group] Show - 01"), json!(episode))
        ]
    );
    let first = &of_one["records"][0];
    assert_eq!(first["eventType"], "grabbed");
    assert_eq!(first["date"], "2026-11-27T10:00:00Z");
    assert!(first["data"].is_object());
    assert!(!of_one.to_string().contains("hunter2"));

    let all = library.get("/api/v3/history?page=2&pageSize=2").await;
    assert_eq!(all["totalRecords"], 3);
    assert_eq!(all["records"].as_array().unwrap().len(), 1);
    // Sonarr's other events: an import, a failure, a deleted file.
    let imports = library.get("/api/v3/history?eventType=3").await;
    assert_eq!(imports["totalRecords"], 0);
}

#[tokio::test]
async fn bazarrs_rescan_reads_the_folder_again() {
    let library = Library::new(100, "Show", 1).await;
    library.add_file("Show/Season 01/Show - S01E01 [WEBDL-1080p].mkv", 10);
    let body = json!({"name": "RescanSeries", "seriesId": library.show});
    let (status, _, answer) =
        ask_shim(&library.app, KEY, "POST", "/api/v3/command", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["name"], "RescanSeries");
    for _ in 0..100 {
        let tagged: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags")
            .fetch_one(&library.db)
            .await
            .unwrap();
        if tagged == 1 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the file was never read");
}

#[tokio::test]
async fn folders_can_be_picked() {
    let library = Library::new(100, "Show", 1).await;
    library.add_file("Show/a.mkv", 1);
    let root = library.root.path().to_string_lossy().into_owned();
    let listed = library
        .get(&format!("/api/v3/filesystem?path={root}"))
        .await;
    assert_eq!(listed["directories"][0]["name"], "Show");
    assert_eq!(listed["directories"][0]["path"], format!("{root}/Show"));
}
