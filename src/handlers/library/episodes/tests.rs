use super::*;
use crate::services::download_client::DownloadClient;
use crate::services::download_client::qbittorrent::QbitClient;
use crate::services::download_client::test_helpers;
use crate::test_support;
use std::sync::Arc;

/// In hardlink mode the library and SABnzbd files share an inode, so the
/// source is found under the job's folder whatever SAB's `storage` says.
#[cfg(unix)]
#[tokio::test]
async fn remove_hardlinks_with_inode_finds_link_in_subdirectory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    // SAB's complete dir with a per-job subfolder.
    let job_dir = root.join("[Group].One.Piece-1159.HEVC");
    std::fs::create_dir(&job_dir).unwrap();
    let source = job_dir.join("[Group].One.Piece-1159.HEVC.mkv");
    std::fs::write(&source, b"fake mkv contents").unwrap();
    // The library hardlink, outside `root`.
    let media_dir = tmp.path().join("media");
    std::fs::create_dir(&media_dir).unwrap();
    let media = media_dir.join("ONE PIECE - S01E1159.mkv");
    std::fs::hard_link(&source, &media).unwrap();

    // Production order: take the inode, delete the library file, then walk.
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(&media).unwrap();
    let inode = (meta.dev(), meta.ino());
    std::fs::remove_file(&media).unwrap();

    let removed = remove_hardlinks_with_inode(root, inode).await;
    assert_eq!(removed.len(), 1, "expected one source hardlink removed");
    assert_eq!(removed[0], source);
    assert!(!source.exists(), "source file must be gone");
    assert!(!job_dir.exists(), "empty job dir must be cleaned");
    // Never rmdir the complete dir itself.
    assert!(root.exists(), "root must not be touched");
}

/// A copy import has different inodes: nothing is found or removed.
#[cfg(unix)]
#[tokio::test]
async fn remove_hardlinks_with_inode_skips_when_inode_does_not_match() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let source = root.join("show.mkv");
    std::fs::write(&source, b"contents").unwrap();

    let removed = remove_hardlinks_with_inode(root, (u64::MAX, u64::MAX)).await;
    assert!(removed.is_empty());
    assert!(source.exists(), "non-matching files must survive");

    // The same inode number on another device is another file: inode
    // numbers repeat across filesystems.
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(&source).unwrap();
    let removed = remove_hardlinks_with_inode(root, (meta.dev() ^ 1, meta.ino())).await;
    assert!(removed.is_empty());
    assert!(
        source.exists(),
        "an inode match on another device must survive"
    );
}

/// Removes the stamped paths and prunes their parent (the job folder) once
/// empty.
#[tokio::test]
async fn remove_stamped_source_paths_removes_files_and_immediate_parent() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let job_dir = tmp.path().join("job-folder");
    std::fs::create_dir(&job_dir).unwrap();
    let f1 = job_dir.join("ep01.mkv");
    let f2 = job_dir.join("ep02.mkv");
    std::fs::write(&f1, b"a").unwrap();
    std::fs::write(&f2, b"b").unwrap();
    let stamps = vec![f1.display().to_string(), f2.display().to_string()];

    let removed = remove_stamped_source_paths(&test_support::in_memory_pool().await, &stamps).await;
    assert_eq!(removed.len(), 2);
    assert!(!f1.exists());
    assert!(!f2.exists());
    assert!(!job_dir.exists(), "empty job dir should be pruned");
    assert!(tmp.path().exists(), "tempdir root must NOT be pruned");
}

/// With one job in the complete dir, pruning stops at the job folder and
/// never removes the complete dir.
#[tokio::test]
async fn remove_stamped_source_paths_does_not_ascend_above_one_level() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // <tmp>/complete/[job-folder]/file.mkv
    let complete = tmp.path().join("complete");
    let job = complete.join("[job-folder]");
    std::fs::create_dir(&complete).unwrap();
    std::fs::create_dir(&job).unwrap();
    let f = job.join("file.mkv");
    std::fs::write(&f, b"data").unwrap();

    let removed = remove_stamped_source_paths(
        &test_support::in_memory_pool().await,
        &[f.display().to_string()],
    )
    .await;
    assert_eq!(removed.len(), 1);
    assert!(!f.exists(), "stamped file removed");
    assert!(!job.exists(), "empty job folder cleaned (one level up)");
    assert!(
        complete.exists(),
        "complete dir must NOT be rmdir'd just because the only job inside it was cleared"
    );
}

/// A move import's sources are already gone: nothing removed, no error.
#[tokio::test]
async fn remove_stamped_source_paths_silently_skips_missing_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let stamps = vec![tmp.path().join("does-not-exist.mkv").display().to_string()];
    let removed = remove_stamped_source_paths(&test_support::in_memory_pool().await, &stamps).await;
    assert!(removed.is_empty());
}

/// A parent dir with other files in it is kept.
#[tokio::test]
async fn remove_stamped_source_paths_preserves_non_empty_parent() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("shared");
    std::fs::create_dir(&dir).unwrap();
    let target = dir.join("target.mkv");
    let bystander = dir.join("bystander.mkv");
    std::fs::write(&target, b"a").unwrap();
    std::fs::write(&bystander, b"b").unwrap();

    let stamps = vec![target.display().to_string()];
    let removed = remove_stamped_source_paths(&test_support::in_memory_pool().await, &stamps).await;
    assert_eq!(removed.len(), 1);
    assert!(!target.exists());
    assert!(bystander.exists(), "unrelated sibling must survive");
    assert!(dir.exists(), "non-empty parent must not be pruned");
}

/// A download that was one file in a folder others share: SABnzbd can be
/// about to unpack the next job there, so the folder stays, empty or not.
#[tokio::test]
async fn remove_stamped_source_paths_keeps_the_folder_of_a_single_file_download() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let category = tmp.path().join("anime");
    std::fs::create_dir(&category).unwrap();
    let file = category.join("[G] Show Title - 01.mkv");
    std::fs::write(&file, b"a").unwrap();
    let file = file.display().to_string();
    let db = test_support::in_memory_pool().await;
    let series_id = test_support::seed_series(&db, 1, "Show Title").await;
    let grab_id =
        grabbed_torrents::record_grab(&db, "job1", "[G] Show Title - 01", series_id, &[1], false)
            .await
            .unwrap()
            .unwrap();
    grabbed_torrents::stamp_client_content_path(&db, grab_id, &file)
        .await
        .unwrap();

    let removed = remove_stamped_source_paths(&db, std::slice::from_ref(&file)).await;

    assert_eq!(removed, vec![std::path::PathBuf::from(&file)]);
    assert!(category.exists());
}

/// Live: cancelling a pending grab deletes the torrent from qBittorrent.
/// Mark failed's search needs AniList and Nyaa and is not covered.
#[tokio::test]
#[ignore = "requires live qBit + transmission-create"]
async fn d2_d3_cancel_pending_deletes_from_client() {
    if std::env::var("RYOKAN_QBIT_E2E").is_err() {
        eprintln!("skipping");
        return;
    }
    let Some((_tmp, torrent)) = test_helpers::build_named_torrent("d2-d3-cancel-pending") else {
        return;
    };
    let pass = std::env::var("QBIT_PASS").unwrap_or_else(|_| "adminadmin".to_string());
    let base_url = "http://localhost:8080";
    let category = "ryokan-e2e-d2d3";

    let hash =
        test_helpers::upload_torrent_file_qbit(base_url, "admin", &pass, category, &torrent).await;

    let pool = test_support::in_memory_pool().await;
    let qbit: Arc<dyn DownloadClient> =
        Arc::new(QbitClient::new(base_url, "admin", &pass, category));
    let state = test_support::build_test_app_state(pool.clone(), Some(qbit.clone()));

    // `seed_grabbed_torrent` writes a `pending` row for episode 1.
    let anilist_id: i64 = 54321;
    let series_id = test_support::seed_series(&pool, anilist_id, "D2/D3 Test Series").await;
    crate::test_support::seed_grabbed_torrent(&pool, series_id, &hash, "d2-d3-test.torrent", &[1])
        .await;
    assert_eq!(
        test_support::count_grabs_for_series(&pool, series_id).await,
        1,
        "precondition: 1 grab seeded"
    );

    let (status, body) = cancel_pending_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((anilist_id, 1)),
        axum::extract::Query(Default::default()),
    )
    .await;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "cancel_pending_episode returned non-OK: {status} body={}",
        body.0
    );

    let check_client = QbitClient::new(base_url, "admin", &pass, category);
    let list = check_client
        .list_scoped()
        .await
        .expect("list_scoped post-cancel");
    assert!(
        !list.iter().any(|t| t.hash.eq_ignore_ascii_case(&hash)),
        "D2/D3: cancelled torrent must be deleted from qBit (still in list: {list:?})"
    );
    eprintln!("D2/D3 integration verified");
}

// Handler tests that need no download client: the DB-only paths.
mod episodes_ci {
    use super::super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::Json as AxumJson;

    // get_episode_grab_history

    #[tokio::test]
    async fn get_episode_grab_history_returns_empty_for_series_without_grabs() {
        let db = in_memory_pool().await;
        let anilist_id: i64 = 100;
        let _ = seed_series(&db, anilist_id, "New Show").await;
        let state = build_test_app_state(db, None);
        let AxumJson(history) = get_episode_grab_history(State(state), Path((anilist_id, 1)))
            .await
            .expect("empty history should be Ok, not error");
        assert!(history.is_empty());
    }

    #[tokio::test]
    async fn get_episode_grab_history_rejects_untracked_series_with_400() {
        // An untracked series is a 400, not an empty list that reads as
        // "no grabs yet".
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let err = get_episode_grab_history(State(state), Path((99_999, 1)))
            .await
            .expect_err("unknown series should 400");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.contains("not in library"));
    }

    #[tokio::test]
    async fn get_episode_grab_history_accepts_internal_id_and_anilist_id_equivalently() {
        // The id may be AniList or internal. A seeded row proves both
        // resolve to the same series, not merely that neither rejects.
        let db = in_memory_pool().await;
        let anilist_id: i64 = 101;
        let series_id = seed_series(&db, anilist_id, "Show").await;
        // Raw insert: only the round trip through the resolver matters.
        sqlx::query(
            "INSERT INTO episode_grab_history \
             (series_id, episode_number, quality_tag, release_title, release_group) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(series_id)
        .bind(5_i32)
        .bind("WEBDL-1080p")
        .bind("[Group] Show - 05 [WEB-DL 1080p].mkv")
        .bind("Group")
        .execute(&db)
        .await
        .unwrap();

        let state = build_test_app_state(db, None);
        let AxumJson(via_al) =
            get_episode_grab_history(State(state.clone()), Path((anilist_id, 5)))
                .await
                .expect("AL-id lookup should work");
        let AxumJson(via_internal) = get_episode_grab_history(State(state), Path((series_id, 5)))
            .await
            .expect("internal-id lookup should work");

        assert_eq!(via_al.len(), 1, "AL-id lookup must return the seeded grab");
        assert_eq!(
            via_internal.len(),
            1,
            "internal-id lookup must return the seeded grab"
        );
        assert_eq!(via_al[0].release_title, via_internal[0].release_title);
        assert_eq!(via_al[0].quality_tag, via_internal[0].quality_tag);
        assert_eq!(
            via_al[0].release_title,
            "[Group] Show - 05 [WEB-DL 1080p].mkv"
        );
    }

    // delete_episode_file, no client

    #[tokio::test]
    async fn delete_episode_file_on_unknown_series_returns_error_status() {
        // Offline, `resolve_series_context` fails before the "not in
        // library" branch (502). Either way the answer must be an error
        // with a structured body: success on an unknown id would be a
        // phantom delete. The non-htmx path gives JSON to check.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let resp = delete_episode_file(State(state), HxRequest(false), Path((99_999, 1))).await;
        assert!(
            resp.status().is_client_error() || resp.status().is_server_error(),
            "unknown series must be an error status, got {}",
            resp.status()
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("body collect");
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).expect("non-htmx error path returns JSON");
        assert_eq!(body["ok"], false);
    }

    #[tokio::test]
    async fn delete_episode_file_htmx_path_emits_empty_body_with_trigger() {
        // The htmx path: an empty body (the modal footer would reflow
        // around text) and the payload in `HX-Trigger`.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let resp = delete_episode_file(State(state), HxRequest(true), Path((99_999, 1))).await;
        assert!(
            resp.status().is_client_error() || resp.status().is_server_error(),
            "unknown series under htmx must still be an error status, got {}",
            resp.status()
        );
        let trigger = resp
            .headers()
            .get("HX-Trigger")
            .expect("htmx error path must carry HX-Trigger")
            .to_str()
            .unwrap()
            .to_string();
        let payload: serde_json::Value =
            serde_json::from_str(&trigger).expect("trigger header is JSON");
        assert_eq!(payload["ryokan-episode-deleted"]["ok"], false);
        assert_eq!(payload["ryokan-episode-deleted"]["episode_number"], 1);
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("body collect");
        assert!(bytes.is_empty(), "htmx response body must be empty");
    }

    // cancel_pending_episode, DB-only paths. The live-client case is
    // `d2_d3_cancel_pending_deletes_from_client`.

    #[tokio::test]
    async fn cancel_pending_episode_returns_400_for_unknown_series() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let (status, body) = cancel_pending_episode(
            State(state),
            Path((99_999, 1)),
            axum::extract::Query(Default::default()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body.0["ok"], false);
        assert!(
            body.0["message"]
                .as_str()
                .unwrap_or("")
                .contains("not in library"),
            "message must explain the missing-series cause: {body:?}",
            body = body.0
        );
    }

    #[tokio::test]
    async fn cancel_pending_episode_returns_404_when_no_pending_grab() {
        let db = in_memory_pool().await;
        let anilist_id: i64 = 200;
        let _ = seed_series(&db, anilist_id, "Tracked, no grabs").await;
        let state = build_test_app_state(db, None);

        let (status, body) = cancel_pending_episode(
            State(state),
            Path((anilist_id, 5)),
            axum::extract::Query(Default::default()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "tracked series with no pending grab + no stuck-grabbed tag must 404 — anything else means the no-op path silently \"succeeded\""
        );
        assert_eq!(body.0["ok"], false);
    }

    #[tokio::test]
    async fn cancel_pending_episode_flips_grab_state_to_removed_when_no_client() {
        // With no client nothing can be deleted, but the grab must still
        // become `removed` so the upgrade sweep doesn't grab it again.
        let db = in_memory_pool().await;
        let anilist_id: i64 = 300;
        let series_id = seed_series(&db, anilist_id, "Cancel-no-client").await;
        let test_hash = "deadbeef00000000000000000000000000000000";
        // `seed_grabbed_torrent`'s id comes from `last_insert_rowid()`,
        // which can read 0 on another pooled connection, so look the row
        // up by hash.
        let _ = crate::test_support::seed_grabbed_torrent(
            &db,
            series_id,
            test_hash,
            "[Group] Cancel-no-client - 03.mkv",
            &[3],
        )
        .await;
        let state = build_test_app_state(db.clone(), None);

        let (status, body) = cancel_pending_episode(
            State(state),
            Path((anilist_id, 3)),
            axum::extract::Query(Default::default()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "no-client path must still 200 + flip the grab state — got status={status} body={body}",
            body = body.0
        );
        assert_eq!(body.0["cancelled"], 1);

        let final_state: String =
            sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE hash = ?")
                .bind(test_hash)
                .fetch_one(&db)
                .await
                .expect("fetch grab state by hash");
        assert_eq!(
            final_state, "removed",
            "cancel must flip pending grab to 'removed' even when no client is configured"
        );
    }

    // episode_download_progress, DB-only

    #[tokio::test]
    async fn episode_download_progress_returns_400_for_unknown_series() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        // A match, since the Ok type doesn't derive Debug for `expect_err`.
        match episode_download_progress(State(state), Path(99_999)).await {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("unknown series must return Err, not Ok"),
        }
    }

    #[tokio::test]
    async fn episode_download_progress_returns_empty_for_tracked_series_with_no_pending_grabs() {
        let db = in_memory_pool().await;
        let anilist_id: i64 = 400;
        let _ = seed_series(&db, anilist_id, "Tracked, no pending").await;
        let state = build_test_app_state(db, None);

        let result = episode_download_progress(State(state), Path(anilist_id)).await;
        let AxumJson(progress) = result.expect("tracked series must succeed");
        assert!(
            progress.is_empty(),
            "no pending grabs → empty list (NOT a 500 — the polling loop in series.js calls this every 5s and a 500 would spam the console)"
        );
    }

    // series_episodes_json and mark_episode_failed: a seeded
    // `series_metadata_cache` row lets the resolver answer without the
    // network.

    fn detail_fixture(id: i64, romaji: &str) -> crate::services::anilist::AnimeDetail {
        crate::services::anilist::AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: romaji.into(),
            title_english: romaji.into(),
            title_native: romaji.into(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(3),
            duration: Some(24),
            season: String::new(),
            season_year: Some(2024),
            end_year: Some(2024),
            description: String::new(),
            genres: vec![],
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: vec![],
            streaming_episodes: vec![],
            relations: vec![],
        }
    }

    #[tokio::test]
    async fn series_episodes_json_returns_episodes_from_cached_metadata() {
        // A cache hit gives one row per `episodes` count.
        let db = in_memory_pool().await;
        let anilist_id: i64 = 500;
        let series_id = seed_series(&db, anilist_id, "Cached Show").await;
        crate::models::metadata_cache::upsert(
            &db,
            series_id,
            anilist_id,
            None,
            &detail_fixture(anilist_id, "Cached Show"),
        )
        .await
        .unwrap();

        let state = build_test_app_state(db, None);
        let AxumJson(episodes) = series_episodes_json(State(state), Path(anilist_id))
            .await
            .expect("cache-hit path must succeed without network");
        assert_eq!(
            episodes.len(),
            3,
            "build_episodes must synthesize one Episode row per `episodes` count"
        );
        // Newest first, as the template renders them.
        assert_eq!(episodes[0].number, 3);
        assert_eq!(episodes[2].number, 1);
    }

    #[tokio::test]
    async fn mark_episode_failed_returns_400_when_series_not_in_library() {
        // No row, no cache, no AniList: the resolver fails, a 502. A 400
        // needs the resolver to answer with no tracked row. Either is an
        // error; Ok would be wrong.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let result = mark_episode_failed(
            State(state),
            Path((99_999, 1)),
            AxumJson(MarkEpisodeFailedForm {
                history_id: 1,
                blocklist: false,
            }),
        )
        .await;
        match result {
            Err((status, _)) => {
                assert!(
                    status == StatusCode::BAD_GATEWAY || status == StatusCode::BAD_REQUEST,
                    "untracked series with no cache must surface as a 4xx/5xx error; got {status}"
                );
            }
            Ok(_) => panic!("untracked series must return Err, not Ok"),
        }
    }

    #[tokio::test]
    async fn mark_episode_failed_returns_500_when_history_id_does_not_exist() {
        // An unknown history id is a 500 with the model's error, not an
        // empty report that reads as "nothing found".
        let db = in_memory_pool().await;
        let anilist_id: i64 = 501;
        let series_id = seed_series(&db, anilist_id, "Tracked With Cache").await;
        crate::models::metadata_cache::upsert(
            &db,
            series_id,
            anilist_id,
            None,
            &detail_fixture(anilist_id, "Tracked With Cache"),
        )
        .await
        .unwrap();

        let state = build_test_app_state(db, None);
        let result = mark_episode_failed(
            State(state),
            Path((anilist_id, 1)),
            AxumJson(MarkEpisodeFailedForm {
                history_id: 99_999,
                blocklist: false,
            }),
        )
        .await;
        match result {
            Err((status, body)) => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert!(
                    !body.is_empty(),
                    "the mark-failed model error must propagate to the response body"
                );
            }
            Ok(_) => panic!("bogus history_id must return Err, not Ok"),
        }
    }

    // episode_download_progress, pending grab and no clients

    #[tokio::test]
    async fn episode_download_progress_returns_empty_when_pool_has_no_clients() {
        // With pending grabs but no client to ask, an empty list, not a
        // 500: the page polls this every 5 s.
        let db = in_memory_pool().await;
        let anilist_id: i64 = 502;
        let series_id = seed_series(&db, anilist_id, "Pending No Client").await;
        let _ = crate::test_support::seed_grabbed_torrent(
            &db,
            series_id,
            "abc123abc123abc123abc123abc123abc123abcd",
            "[Group] Pending No Client - 03.mkv",
            &[3],
        )
        .await;
        // No client argument: an empty pool.
        let state = build_test_app_state(db, None);

        let result = episode_download_progress(State(state), Path(anilist_id)).await;
        let AxumJson(progress) = result.expect("no-clients-with-pending-grab path must succeed");
        assert!(
            progress.is_empty(),
            "no configured clients → empty list, not 500 — the polling loop calls this every 5s"
        );
    }

    #[test]
    fn episode_progress_wire_shape_carries_both_state_fields() {
        // `series.js` reads `state_kind` for the "Importing…" step
        // (`isComplete`); skipped or renamed, the bar would stick at 100%.
        let p = super::super::EpisodeProgress {
            episode: 5,
            progress: 1.0,
            speed: 0,
            state: "stalledUP".to_string(),
            state_kind: crate::services::download_client::DownloadItemState::SeedingStalled,
            hash: "abc".to_string(),
            imported: true,
            seeding_done: false,
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["episode"], 5);
        assert_eq!(v["state"], "stalledUP");
        assert_eq!(v["state_kind"], "seeding-stalled");
        // The poller keys its seeding / paused labels off these two.
        assert_eq!(v["imported"], true);
        assert_eq!(v["seeding_done"], false);
    }

    // episode_download_progress, imported grab still in the client

    /// A client that reports a fixed list of items.
    struct ListingClient(Vec<crate::services::download_client::DownloadItem>);

    #[async_trait::async_trait]
    impl crate::services::download_client::DownloadClient for ListingClient {
        async fn test(&self) -> Result<String, String> {
            Ok("stub".into())
        }
        async fn settings_warning(&self) -> Option<String> {
            Some("Torrents are removed at a limit.".into())
        }
        async fn add_torrent(
            &self,
            _u: &str,
            _h: &str,
        ) -> Result<crate::services::download_client::AddOutcome, String> {
            Ok(crate::services::download_client::AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _u: &str,
            _h: &str,
            _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
            Ok(crate::services::download_client::SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(
            &self,
        ) -> Result<Vec<crate::services::download_client::DownloadItem>, String> {
            Ok(self.0.clone())
        }
        async fn list_all(
            &self,
        ) -> Result<Vec<crate::services::download_client::DownloadItem>, String> {
            self.list_scoped().await
        }
        async fn get_files(
            &self,
            _h: &str,
        ) -> Result<Vec<crate::services::download_client::DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _h: &str, _df: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(&self, _h: &str, _f: &[usize], _w: bool) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    fn client_item(
        hash: &str,
        progress: f64,
        state_kind: crate::services::download_client::DownloadItemState,
        seeding_done: bool,
    ) -> crate::services::download_client::DownloadItem {
        crate::services::download_client::DownloadItem {
            hash: hash.to_string(),
            name: "item".to_string(),
            size: 1_000,
            progress,
            dlspeed: 0,
            state: "native".to_string(),
            category: "ryokan".to_string(),
            eta: 0,
            save_path: String::new(),
            content_path: String::new(),
            state_kind,
            seeding_done,
        }
    }

    /// A client whose `list_scoped` fails, like qBittorrent mid-restart.
    struct FailingListClient;

    #[async_trait::async_trait]
    impl crate::services::download_client::DownloadClient for FailingListClient {
        async fn test(&self) -> Result<String, String> {
            Ok("stub".into())
        }
        async fn add_torrent(
            &self,
            _u: &str,
            _h: &str,
        ) -> Result<crate::services::download_client::AddOutcome, String> {
            Ok(crate::services::download_client::AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _u: &str,
            _h: &str,
            _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
            Ok(crate::services::download_client::SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(
            &self,
        ) -> Result<Vec<crate::services::download_client::DownloadItem>, String> {
            Err("connection refused".into())
        }
        async fn get_files(
            &self,
            _h: &str,
        ) -> Result<Vec<crate::services::download_client::DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _h: &str, _df: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(&self, _h: &str, _f: &[usize], _w: bool) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    async fn stale_pending_grab(db: &sqlx::SqlitePool, series_id: i64, hash: &str) -> i64 {
        let id = crate::test_support::seed_grabbed_torrent(db, series_id, hash, "pack", &[1]).await;
        sqlx::query(
            "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-1 hour') WHERE id = ?",
        )
        .bind(id)
        .execute(db)
        .await
        .unwrap();
        id
    }

    async fn grab_state(db: &sqlx::SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_failed_client_listing_leaves_its_grabs_pending() {
        // A failed listing (qBittorrent restarting) is not an empty one.
        let db = in_memory_pool().await;
        let anilist_id: i64 = 504;
        let series_id = seed_series(&db, anilist_id, "Client Restarting").await;
        let grab =
            stale_pending_grab(&db, series_id, "5555555555555555555555555555555555555555").await;
        let client: std::sync::Arc<dyn crate::services::download_client::DownloadClient> =
            std::sync::Arc::new(FailingListClient);
        let state = build_test_app_state(db.clone(), Some(client));

        let _ = episode_download_progress(State(state), Path(anilist_id))
            .await
            .expect("progress must succeed");

        assert_eq!(grab_state(&db, grab).await, "pending");
    }

    /// A client whose `list_scoped` never answers, like one that hangs.
    struct HangingListClient;

    #[async_trait::async_trait]
    impl crate::services::download_client::DownloadClient for HangingListClient {
        async fn test(&self) -> Result<String, String> {
            Ok("stub".into())
        }
        async fn add_torrent(
            &self,
            _u: &str,
            _h: &str,
        ) -> Result<crate::services::download_client::AddOutcome, String> {
            Ok(crate::services::download_client::AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _u: &str,
            _h: &str,
            _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
            Ok(crate::services::download_client::SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(
            &self,
        ) -> Result<Vec<crate::services::download_client::DownloadItem>, String> {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(vec![])
        }
        async fn get_files(
            &self,
            _h: &str,
        ) -> Result<Vec<crate::services::download_client::DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _h: &str, _df: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(&self, _h: &str, _f: &[usize], _w: bool) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    #[tokio::test]
    async fn a_client_that_never_answers_leaves_its_grabs_pending_and_the_rest_report() {
        // A hung client is cut off at the limit and counts as a failed
        // listing: its grab stays pending, and the other client reports.
        use crate::services::download_client::DownloadItemState;
        let db = in_memory_pool().await;
        let anilist_id: i64 = 509;
        let series_id = seed_series(&db, anilist_id, "One Client Hangs").await;
        let healthy_hash = "abababababababababababababababababababab";
        let hung_hash = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
        let healthy =
            crate::test_support::seed_grabbed_torrent(&db, series_id, healthy_hash, "a", &[3])
                .await;
        let hung =
            crate::test_support::seed_grabbed_torrent(&db, series_id, hung_hash, "b", &[4]).await;
        for (grab, client_id) in [(healthy, 1), (hung, 2)] {
            sqlx::query(
                "UPDATE grabbed_torrents SET download_client_id = ?, \
                 grabbed_at = datetime('now', '-1 hour') WHERE id = ?",
            )
            .bind(client_id)
            .bind(grab)
            .execute(&db)
            .await
            .unwrap();
        }
        let state = build_test_app_state(db.clone(), None);
        let mut clients: std::collections::HashMap<
            i64,
            std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
        > = std::collections::HashMap::new();
        clients.insert(
            1,
            std::sync::Arc::new(ListingClient(vec![client_item(
                healthy_hash,
                0.25,
                DownloadItemState::Downloading,
                false,
            )])),
        );
        clients.insert(2, std::sync::Arc::new(HangingListClient));
        *state.download_clients.write().await = std::sync::Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        });

        let started = std::time::Instant::now();
        let AxumJson(progress) =
            download_progress_within(state, anilist_id, std::time::Duration::from_millis(200))
                .await
                .expect("progress must succeed");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );

        let got: Vec<i32> = progress.iter().map(|p| p.episode).collect();
        assert_eq!(got, vec![3], "the healthy client's download is reported");
        assert!((progress[0].progress - 0.25).abs() < f64::EPSILON);
        assert_eq!(grab_state(&db, hung).await, "pending");
        assert_eq!(grab_state(&db, healthy).await, "pending");
    }

    #[tokio::test]
    async fn a_grab_missing_from_a_listing_that_came_back_is_removed() {
        // The client answered without the torrent: the user deleted it.
        let db = in_memory_pool().await;
        let anilist_id: i64 = 505;
        let series_id = seed_series(&db, anilist_id, "Deleted In Client").await;
        let grab =
            stale_pending_grab(&db, series_id, "6666666666666666666666666666666666666666").await;
        let client: std::sync::Arc<dyn crate::services::download_client::DownloadClient> =
            std::sync::Arc::new(ListingClient(vec![]));
        let state = build_test_app_state(db.clone(), Some(client));

        let _ = episode_download_progress(State(state), Path(anilist_id))
            .await
            .expect("progress must succeed");

        assert_eq!(grab_state(&db, grab).await, "removed");
    }

    /// The client's own limits are a possible reason only for a download
    /// that can have reached them.
    #[tokio::test]
    async fn a_removed_download_names_the_clients_limit_only_when_it_can_have_finished() {
        let hash = "8888888888888888888888888888888888888888";
        let downloading = crate::services::download_client::DownloadItemState::Downloading;
        // Deleted by hand at 0 %, 98 % with a second to go, and one that
        // came and went before the page or a pass looked.
        for (seen, named) in [
            (Some((0.0, 1)), false),
            (Some((0.98, 20)), true),
            (None, true),
        ] {
            let db = in_memory_pool().await;
            let anilist_id: i64 = 506;
            let series_id = seed_series(&db, anilist_id, "Gone From Client").await;
            let grab = stale_pending_grab(&db, series_id, hash).await;
            grabbed_torrents::set_download_client(&db, grab, Some(1))
                .await
                .unwrap();
            let last_look = seen.map(|(progress, speed)| {
                let mut item = client_item(hash, progress, downloading, false);
                item.dlspeed = speed;
                vec![item]
            });
            let state = build_test_app_state(db.clone(), None);
            for listed in last_look.into_iter().chain([vec![]]) {
                let client: std::sync::Arc<dyn crate::services::download_client::DownloadClient> =
                    std::sync::Arc::new(ListingClient(listed));
                *state.download_clients.write().await =
                    std::sync::Arc::new(crate::DownloadClientPool {
                        clients: [(1_i64, client)].into_iter().collect(),
                        default_torrent_id: Some(1),
                        default_usenet_id: None,
                    });
                let _ = episode_download_progress(State(state.clone()), Path(anilist_id))
                    .await
                    .expect("progress must succeed");
                // The page's next look comes seconds later.
                sqlx::query("UPDATE grabbed_torrents SET whole_by = whole_by - 5")
                    .execute(&db)
                    .await
                    .unwrap();
            }
            assert_eq!(grab_state(&db, grab).await, "removed");
            let detail: String = sqlx::query_scalar(
                "SELECT detail FROM logs WHERE message LIKE 'Torrent removed in%'",
            )
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!(detail.contains("at a limit"), named, "{seen:?}: {detail}");
        }
    }

    /// The page is left while qBittorrent is asked why the download may be
    /// gone. The grab has ended by then, so its episode must be free too:
    /// a tag left at "grabbed" keeps every search off it.
    #[tokio::test]
    async fn a_poll_cut_off_after_a_removal_leaves_no_tag_of_the_grab() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        const ASKED: &str = "/api/v2/app/preferences";
        let qbit = MockServer::start().await;
        for (verb, at, body, secs) in [
            ("POST", "/api/v2/auth/login", "Ok.", 0),
            ("GET", "/api/v2/torrents/info", "[]", 0),
            ("GET", ASKED, "{}", 60),
        ] {
            let answer = ResponseTemplate::new(200)
                .set_body_string(body)
                .set_delay(std::time::Duration::from_secs(secs));
            Mock::given(method(verb))
                .and(path(at))
                .respond_with(answer)
                .mount(&qbit)
                .await;
        }
        let db = in_memory_pool().await;
        let anilist_id: i64 = 59055;
        let series_id = seed_series(&db, anilist_id, "Page Left").await;
        let grab =
            stale_pending_grab(&db, series_id, "7777777777777777777777777777777777777777").await;
        sqlx::query("UPDATE grabbed_torrents SET download_client_id = 1 WHERE id = ?")
            .bind(grab)
            .execute(&db)
            .await
            .unwrap();
        crate::models::episode_tags::record_grab(
            &db,
            series_id,
            1,
            &crate::services::source::ClassificationResult::unknown(),
            "pack",
            "",
            0,
            false,
        )
        .await
        .unwrap();
        let client: std::sync::Arc<dyn crate::services::download_client::DownloadClient> =
            std::sync::Arc::new(
                crate::services::download_client::qbittorrent::QbitClient::new(
                    &qbit.uri(),
                    "admin",
                    "adminadmin",
                    "ryokan",
                ),
            );
        let state = build_test_app_state(db.clone(), None);
        *state.download_clients.write().await = std::sync::Arc::new(crate::DownloadClientPool {
            clients: [(1_i64, client)].into_iter().collect(),
            default_torrent_id: Some(1),
            default_usenet_id: None,
        });

        let poll = tokio::spawn(episode_download_progress(State(state), Path(anilist_id)));
        let mut asked = false;
        for _ in 0..200 {
            let requests = qbit.received_requests().await.unwrap();
            asked = requests.iter().any(|r| r.url.path() == ASKED);
            if asked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(asked, "the poll never asked qBittorrent");
        poll.abort();

        assert_eq!(grab_state(&db, grab).await, "removed");
        let tags: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
                .bind(series_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(tags, 0);
    }

    /// A `ListingClient` that counts its `list_scoped` calls.
    struct CountingClient {
        items: Vec<crate::services::download_client::DownloadItem>,
        lists: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl crate::services::download_client::DownloadClient for CountingClient {
        async fn test(&self) -> Result<String, String> {
            Ok("stub".into())
        }
        async fn add_torrent(
            &self,
            _u: &str,
            _h: &str,
        ) -> Result<crate::services::download_client::AddOutcome, String> {
            Ok(crate::services::download_client::AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _u: &str,
            _h: &str,
            _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
            Ok(crate::services::download_client::SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(
            &self,
        ) -> Result<Vec<crate::services::download_client::DownloadItem>, String> {
            self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.items.clone())
        }
        async fn get_files(
            &self,
            _h: &str,
        ) -> Result<Vec<crate::services::download_client::DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _h: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _h: &str, _df: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(&self, _h: &str, _f: &[usize], _w: bool) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    /// Two counting clients, ids 1 and 2, in the state's pool.
    async fn two_counting_clients(
        state: &crate::AppState,
        items_on_1: Vec<crate::services::download_client::DownloadItem>,
    ) -> [std::sync::Arc<std::sync::atomic::AtomicUsize>; 2] {
        let counts = [
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        ];
        let mut clients: std::collections::HashMap<
            i64,
            std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
        > = std::collections::HashMap::new();
        clients.insert(
            1,
            std::sync::Arc::new(CountingClient {
                items: items_on_1,
                lists: counts[0].clone(),
            }),
        );
        clients.insert(
            2,
            std::sync::Arc::new(CountingClient {
                items: vec![],
                lists: counts[1].clone(),
            }),
        );
        *state.download_clients.write().await = std::sync::Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        });
        counts
    }

    #[tokio::test]
    async fn progress_asks_no_client_when_only_other_series_have_grabs() {
        // The page polls this on every view: other series' grabs, even
        // unstamped ones that could be anywhere, cost no client listing.
        let db = in_memory_pool().await;
        let anilist_id: i64 = 506;
        let _ = seed_series(&db, anilist_id, "Nothing Downloading").await;
        let other = seed_series(&db, 507, "Something Downloading").await;
        let _ = crate::test_support::seed_grabbed_torrent(
            &db,
            other,
            "7777777777777777777777777777777777777777",
            "other",
            &[1],
        )
        .await;
        let seeding = crate::test_support::seed_grabbed_torrent(
            &db,
            other,
            "8888888888888888888888888888888888888888",
            "other seeding",
            &[2],
        )
        .await;
        crate::models::grabbed_torrents::mark_imported(&db, seeding)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        let counts = two_counting_clients(&state, vec![]).await;

        let AxumJson(progress) = episode_download_progress(State(state), Path(anilist_id))
            .await
            .expect("progress must succeed");

        assert!(progress.is_empty());
        let lists: Vec<usize> = counts
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
            .collect();
        assert_eq!(lists, vec![0, 0], "no client may be listed");
    }

    #[tokio::test]
    async fn progress_lists_only_the_client_a_grab_was_sent_to() {
        // A series with a grab in flight still gets its progress, from
        // the one client the grab names; the other client is not asked.
        use crate::services::download_client::DownloadItemState;
        let db = in_memory_pool().await;
        let anilist_id: i64 = 508;
        let series_id = seed_series(&db, anilist_id, "Downloading Here").await;
        let hash = "9999999999999999999999999999999999999999";
        let grab =
            crate::test_support::seed_grabbed_torrent(&db, series_id, hash, "pack", &[4]).await;
        sqlx::query("UPDATE grabbed_torrents SET download_client_id = 1 WHERE id = ?")
            .bind(grab)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db, None);
        let counts = two_counting_clients(
            &state,
            vec![client_item(
                hash,
                0.5,
                DownloadItemState::Downloading,
                false,
            )],
        )
        .await;

        let AxumJson(progress) = episode_download_progress(State(state), Path(anilist_id))
            .await
            .expect("progress must succeed");

        let got: Vec<(i32, bool)> = progress.iter().map(|p| (p.episode, p.imported)).collect();
        assert_eq!(got, vec![(4, false)]);
        assert!((progress[0].progress - 0.5).abs() < f64::EPSILON);
        let lists: Vec<usize> = counts
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
            .collect();
        assert_eq!(lists, vec![1, 0], "only the grab's own client is listed");
    }

    #[tokio::test]
    async fn episode_download_progress_reports_imported_grabs_still_in_the_client() {
        // Imported rows carry `imported: true` and the client's
        // `seeding_done` (SEEDING / PAUSED after the quality tag), pending
        // rows `imported: false`. An item gone from every client is not
        // reported, and a pending row for the same episode comes after the
        // imported one so the poller's episode map keeps the download.
        use crate::services::download_client::DownloadItemState;
        let db = in_memory_pool().await;
        let anilist_id: i64 = 503;
        let series_id = seed_series(&db, anilist_id, "Seeding After Import").await;
        let seeding_hash = "1111111111111111111111111111111111111111";
        let stopped_hash = "2222222222222222222222222222222222222222";
        let gone_hash = "3333333333333333333333333333333333333333";
        let paused_hash = "4444444444444444444444444444444444444444";
        for (hash, eps) in [
            (seeding_hash, &[1][..]),
            (stopped_hash, &[2][..]),
            (gone_hash, &[3][..]),
        ] {
            let id =
                crate::test_support::seed_grabbed_torrent(&db, series_id, hash, "pack", eps).await;
            crate::models::grabbed_torrents::mark_imported(&db, id)
                .await
                .expect("mark imported");
        }
        // Episode 1 also has an upgrade in flight, paused in the client.
        let _ =
            crate::test_support::seed_grabbed_torrent(&db, series_id, paused_hash, "upgrade", &[1])
                .await;

        let client: std::sync::Arc<dyn crate::services::download_client::DownloadClient> =
            std::sync::Arc::new(ListingClient(vec![
                client_item(seeding_hash, 1.0, DownloadItemState::Seeding, false),
                client_item(stopped_hash, 1.0, DownloadItemState::PausedComplete, true),
                client_item(paused_hash, 0.42, DownloadItemState::Paused, false),
            ]));
        let state = build_test_app_state(db, Some(client));

        let AxumJson(progress) = episode_download_progress(State(state), Path(anilist_id))
            .await
            .expect("progress must succeed");

        let by_ep_and_phase: Vec<(i32, bool, DownloadItemState, bool)> = progress
            .iter()
            .map(|p| (p.episode, p.imported, p.state_kind, p.seeding_done))
            .collect();
        assert_eq!(
            by_ep_and_phase,
            vec![
                (1, true, DownloadItemState::Seeding, false),
                (2, true, DownloadItemState::PausedComplete, true),
                (1, false, DownloadItemState::Paused, false),
            ],
            "imported rows first (seeding, then stopped at its limit), the gone item skipped, the in-flight upgrade last"
        );
        let paused = progress.iter().find(|p| !p.imported).unwrap();
        assert!((paused.progress - 0.42).abs() < f64::EPSILON);
        assert_eq!(
            paused.hash, paused_hash,
            "the modal matches history rows by hash"
        );
    }
}

// cancel-pending against a mocked SABnzbd, through `resolve_grab_client`
// and `SabClient::delete`. It pins two things. The queue delete comes
// first: SAB's history delete answers `status: true` whether or not it
// found the nzo_id, so history-first marked the grab removed while the
// queue job kept downloading (the history mock's `expect(0)` catches
// it). And routing goes by the stamped `download_client_id`, not only
// the nzo_id shape, which other clients' hashes don't have.
mod cancel_pending_sab_e2e {
    use super::super::cancel_pending_episode;
    use crate::services::download_client::DownloadClient;
    use crate::services::download_client::sabnzbd::SabClient;
    use crate::test_support::seed_series;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use sqlx::SqlitePool;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::sync::RwLock;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// One connection: each `:memory:` connection is its own database, and
    /// this test's seed, handler and read-back can land on different ones
    /// in the shared pool (`RowNotFound`).
    async fn single_connection_in_memory_pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await
            .expect("open :memory: SQLite");
        crate::models::migrations::migrate(&pool)
            .await
            .expect("run migrations");
        pool
    }

    /// An `AppState` with the SAB client at id 1, stamped on the grab below.
    /// It is also the torrent default, so a fallthrough still lands here.
    /// Inlined from `build_test_app_state` to keep hold of the client.
    fn app_state_with_sab(db: sqlx::SqlitePool, sab: Arc<dyn DownloadClient>) -> crate::AppState {
        let mut clients: HashMap<i64, Arc<dyn DownloadClient>> = HashMap::new();
        clients.insert(1, sab);
        let pool = crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        };
        crate::AppState {
            db,
            download_clients: Arc::new(RwLock::new(Arc::new(pool))),
            jellyfin: Arc::new(RwLock::new(None)),
            custom_formats: Arc::new(RwLock::new(Arc::new(Vec::new()))),
            indexers: Arc::new(RwLock::new(Arc::new(Vec::new()))),
            progress: crate::services::progress::ProgressRegistry::new(),
            users_exist: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            interactive_search_cache: crate::services::interactive_search_cache::new(),
            oauth_state: crate::services::oauth_state::new(),
            start_time: crate::services::datetime::from_unix(1_704_067_200).expect("epoch"),
            tasks: crate::services::task_registry::TaskRegistry::new(),
            dc_status_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            notification_providers: crate::services::notifications::empty_cache(),
            import_sessions: crate::services::manual_import::session::new_store(),
        }
    }

    /// A `pending` grab of episode 1 with a SAB nzo_id and the given client
    /// stamp.
    async fn seed_sab_grab(
        db: &sqlx::SqlitePool,
        series_id: i64,
        nzo_id: &str,
        download_client_id: i64,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO grabbed_torrents \
                 (series_id, hash, torrent_name, episode_numbers, state, download_client_id) \
             VALUES (?, ?, ?, '[1]', 'pending', ?)",
        )
        .bind(series_id)
        .bind(nzo_id)
        .bind("Test Show - 01.nzb")
        .bind(download_client_id)
        .execute(db)
        .await
        .expect("seed grab");
        sqlx::query_scalar::<_, i64>("SELECT last_insert_rowid()")
            .fetch_one(db)
            .await
            .expect("fetch grab id")
    }

    #[tokio::test]
    async fn cancel_pending_routes_through_sab_queue_delete_for_in_flight_nzb() {
        // Queue delete succeeds; history delete answers the live SAB's
        // phantom true and must never be called.
        let server = MockServer::start().await;
        let queue_delete_mock = Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("mode", "queue"))
            .and(query_param("name", "delete"))
            .and(query_param("value", "SABnzbd_nzo_test123"))
            .and(query_param("del_files", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": true,
            })))
            .expect(1);
        server.register(queue_delete_mock).await;
        let history_delete_mock = Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("mode", "history"))
            .and(query_param("name", "delete"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": true,
            })))
            .expect(0);
        server.register(history_delete_mock).await;

        let sab: Arc<dyn DownloadClient> = Arc::new(SabClient::new(
            &server.uri(),
            "",
            "test-api-key",
            "ryokan-test",
        ));
        let db = single_connection_in_memory_pool().await;
        let anilist_id: i64 = 12345;
        let series_id = seed_series(&db, anilist_id, "Cancel-Pending SAB E2E").await;
        let grab_id = seed_sab_grab(&db, series_id, "SABnzbd_nzo_test123", 1).await;
        let state = app_state_with_sab(db.clone(), sab);

        let (status, body) = cancel_pending_episode(
            State(state),
            Path((anilist_id, 1)),
            axum::extract::Query(Default::default()),
        )
        .await;

        assert_eq!(
            status,
            StatusCode::OK,
            "handler returned non-OK: {status} body={}",
            body.0
        );
        assert_eq!(
            body.0["ok"], true,
            "handler must report ok=true on successful cancel: body={}",
            body.0
        );
        assert_eq!(
            body.0["cancelled"], 1,
            "exactly one grab must be cancelled: body={}",
            body.0
        );
        // Verifies queue `expect(1)` and history `expect(0)`.
        server.verify().await;

        // The row is `removed`, so a later grab doesn't dedup against it.
        let new_state: String =
            sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
                .bind(grab_id)
                .fetch_one(&db)
                .await
                .expect("read grab state");
        assert_eq!(
            new_state, "removed",
            "grab row must transition to 'removed' after successful cancel; got {new_state}"
        );
    }

    #[tokio::test]
    async fn cancel_pending_falls_back_to_history_when_queue_reports_absent() {
        // After import the nzo_id is only in history: queue says false,
        // history true, and the cancel still succeeds. Queue-first must
        // not become queue-only.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("mode", "queue"))
            .and(query_param("name", "delete"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": false,
            })))
            .mount(&server)
            .await;
        // History delete with `del_files=1`, which removes the unpacked
        // output.
        let history_mock = Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("mode", "history"))
            .and(query_param("name", "delete"))
            .and(query_param("del_files", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": true,
            })))
            .expect(1);
        server.register(history_mock).await;

        let sab: Arc<dyn DownloadClient> = Arc::new(SabClient::new(
            &server.uri(),
            "",
            "test-api-key",
            "ryokan-test",
        ));
        let db = single_connection_in_memory_pool().await;
        let anilist_id: i64 = 12346;
        let series_id = seed_series(&db, anilist_id, "Cancel-Pending SAB Hist Fallback").await;
        seed_sab_grab(&db, series_id, "SABnzbd_nzo_imported456", 1).await;
        let state = app_state_with_sab(db.clone(), sab);

        let (status, body) = cancel_pending_episode(
            State(state),
            Path((anilist_id, 1)),
            axum::extract::Query(Default::default()),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body={}", body.0);
        assert_eq!(body.0["cancelled"], 1);
        server.verify().await;
    }
}
