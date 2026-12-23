//! What Cancel download, Mark failed, the progress poll's reconcile and
//! an episode delete may touch: the grab the user chose and the rows it
//! wrote, never another download of the same episode.

use super::*;
use crate::services::download_client::{DownloadClient, DownloadItem, DownloadItemState};
use crate::services::notifications::NotificationEvent;
use crate::services::source::{ClassificationResult, Resolution, Source};
use crate::test_support::{
    build_test_app_state, in_memory_pool, record_notifications, seed_grabbed_torrent, seed_series,
};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use sqlx::SqlitePool;
use std::sync::{Arc, Mutex};

const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HASH_C: &str = "cccccccccccccccccccccccccccccccccccccccc";
const ON_DISK: &str = "[Web] Lifecycle Show - 720p";
const UPGRADE: &str = "[BD] Lifecycle Show - 1080p";
const PACK: &str = "[BD] Lifecycle Show (Batch)";

/// A client that lists fixed items and writes down every delete.
struct Recorder {
    items: Vec<DownloadItem>,
    /// Those it has outside Ryokan's category.
    elsewhere: Vec<DownloadItem>,
    deleted: Mutex<Vec<String>>,
    usenet: bool,
    /// A statement run when the listing is asked for, to stand in for
    /// work that finishes between the poll's read and its listing.
    on_list: Option<(SqlitePool, &'static str)>,
    /// Why it gives no list.
    unlisted: Option<&'static str>,
}

impl Recorder {
    fn listing(items: Vec<DownloadItem>) -> Arc<Self> {
        Arc::new(Self::holding(items))
    }

    fn holding(items: Vec<DownloadItem>) -> Self {
        Self {
            items,
            elsewhere: Vec::new(),
            deleted: Mutex::new(Vec::new()),
            usenet: false,
            on_list: None,
            unlisted: None,
        }
    }

    fn deleted(&self) -> Vec<String> {
        self.deleted.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl crate::test_support::FakeClient for Recorder {
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        if let Some(why) = self.unlisted {
            return Err(why.to_string());
        }
        if let Some((db, sql)) = &self.on_list {
            sqlx::query(*sql).execute(db).await.unwrap();
        }
        Ok(self.items.clone())
    }
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        if let Some(why) = self.unlisted {
            return Err(why.to_string());
        }
        Ok([&self.items[..], &self.elsewhere[..]].concat())
    }
    async fn delete(&self, hash: &str, _df: bool) -> Result<(), String> {
        self.deleted.lock().unwrap().push(hash.to_string());
        Ok(())
    }
    fn protocol(&self) -> &'static str {
        if self.usenet { "usenet" } else { "torrent" }
    }
}

fn item(hash: &str, name: &str) -> DownloadItem {
    DownloadItem {
        hash: hash.to_string(),
        name: name.to_string(),
        size: 1_000,
        progress: 0.5,
        dlspeed: 0,
        state: "native".to_string(),
        category: "ryokan".to_string(),
        eta: 0,
        save_path: String::new(),
        content_path: String::new(),
        state_kind: DownloadItemState::Downloading,
        seeding_done: false,
    }
}

fn class(source: Source, resolution: Resolution) -> ClassificationResult {
    ClassificationResult {
        source,
        resolution,
        is_remux: false,
        is_bdmv: false,
        web_kind: crate::services::source::WebKind::Unknown,
        confidence: 1.0,
        needs_review: false,
        evidence: Vec::new(),
        decision_rule: crate::services::source::DecisionRule::Empty,
    }
}

/// An episode whose file is in the library from a WEB 720p grab that
/// is still in the client: tag and history `completed`, grab `imported`.
async fn on_disk(db: &SqlitePool, series_id: i64, ep: i32, title: &str, hash: &str) -> i64 {
    episode_tags::record_grab(
        db,
        series_id,
        ep,
        &class(Source::Web, Resolution::R720p),
        title,
        "Web",
        100,
        false,
    )
    .await
    .unwrap();
    episode_tags::mark_completed(db, series_id, &[ep])
        .await
        .unwrap();
    episode_tags::mark_grab_history_completed(db, series_id, ep, "file.mkv", 100)
        .await
        .unwrap();
    let id = seed_grabbed_torrent(db, series_id, hash, title, &[ep]).await;
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'imported', imported_at = CURRENT_TIMESTAMP, \
         download_client_id = 1 WHERE id = ?",
    )
    .bind(id)
    .execute(db)
    .await
    .unwrap();
    id
}

/// A BD 1080p grab under way for `eps`, an hour old: the `grabbed` tag
/// and history rows a grab writes, and its `pending` row.
async fn in_flight(db: &SqlitePool, series_id: i64, eps: &[i32], title: &str, hash: &str) -> i64 {
    for ep in eps {
        grabbed_rows(db, series_id, *ep, title).await;
    }
    pending_grab(db, series_id, eps, title, hash).await
}

async fn grabbed_rows(db: &SqlitePool, series_id: i64, ep: i32, title: &str) -> i64 {
    episode_tags::record_grab(
        db,
        series_id,
        ep,
        &class(Source::BluRay, Resolution::R1080p),
        title,
        "BD",
        500,
        false,
    )
    .await
    .unwrap()
}

async fn pending_grab(
    db: &SqlitePool,
    series_id: i64,
    eps: &[i32],
    title: &str,
    hash: &str,
) -> i64 {
    let id = seed_grabbed_torrent(db, series_id, hash, title, eps).await;
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-1 hour'), \
         download_client_id = 1 WHERE id = ?",
    )
    .bind(id)
    .execute(db)
    .await
    .unwrap();
    id
}

async fn grab_state(db: &SqlitePool, id: i64) -> String {
    sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// The episode's tag row as (state, source, resolution, release).
async fn tag(db: &SqlitePool, series_id: i64, ep: i32) -> Option<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT state, source, resolution, release_title FROM episode_quality_tags \
         WHERE series_id = ? AND episode_number = ?",
    )
    .bind(series_id)
    .bind(ep)
    .fetch_optional(db)
    .await
    .unwrap()
}

fn file_tag() -> Option<(String, String, String, String)> {
    Some((
        "completed".to_string(),
        "Web".to_string(),
        "720p".to_string(),
        ON_DISK.to_string(),
    ))
}

/// The episode's history as (release, state), oldest first.
async fn history(db: &SqlitePool, series_id: i64, ep: i32) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT release_title, state FROM episode_grab_history \
         WHERE series_id = ? AND episode_number = ? ORDER BY id",
    )
    .bind(series_id)
    .bind(ep)
    .fetch_all(db)
    .await
    .unwrap()
}

fn row(title: &str, state: &str) -> (String, String) {
    (title.to_string(), state.to_string())
}

async fn cancel(
    state: &AppState,
    anilist_id: i64,
    ep: i32,
    whole_download: bool,
) -> (StatusCode, serde_json::Value) {
    let (status, body) = cancel_pending_episode(
        State(state.clone()),
        Path((anilist_id, ep)),
        Query(CancelPendingQuery {
            preview: false,
            whole_download,
        }),
    )
    .await;
    (status, body.0)
}

async fn mark_failed(
    state: &AppState,
    series_id: i64,
    ep: i32,
    history_id: i64,
    blocklist: bool,
) -> Result<(), StatusCode> {
    let failed = fail_chosen_grab(state, series_id, ep, history_id)
        .await
        .map_err(|(status, _)| status)?;
    settle_failed_grab(&state.db, &failed, blocklist).await;
    Ok(())
}

async fn poll(state: &AppState, anilist_id: i64) -> Vec<EpisodeProgress> {
    episode_download_progress(State(state.clone()), Path(anilist_id))
        .await
        .expect("progress must succeed")
        .0
}

/// The series page's poll, with SABnzbd the only client that is set up: its
/// list says nothing about a torrent whose client's entry was deleted.
#[tokio::test]
async fn the_poll_ends_no_torrent_grab_on_a_usenet_clients_word() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9050, "Lifecycle Show").await;
    let grab = pending_grab(&db, series_id, &[2], UPGRADE, HASH_B).await;
    grabbed_torrents::set_download_client(&db, grab, None)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    *state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
        clients: [(5, usenet_client() as Arc<dyn DownloadClient>)].into(),
        default_torrent_id: None,
        default_usenet_id: Some(5),
    });

    poll(&state, 9050).await;
    assert_eq!(grab_state(&db, grab).await, "pending");

    // A torrent client answers that it does not have it.
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![])));
    poll(&state, 9050).await;
    assert_eq!(grab_state(&db, grab).await, "removed");
}

/// The category in Ryokan's client settings was changed while the download
/// ran, or its label was in the client.
#[tokio::test]
async fn the_poll_shows_a_download_the_client_has_elsewhere_and_ends_nothing() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9051, "Lifecycle Show").await;
    let grab = in_flight(&db, series_id, &[2], UPGRADE, HASH_B).await;
    let client = Arc::new(Recorder {
        elsewhere: vec![item(HASH_B, UPGRADE)],
        ..Recorder::holding(vec![item(HASH_A, ON_DISK)])
    });
    let state = build_test_app_state(db.clone(), Some(client));

    let shown = poll(&state, 9051).await;

    assert_eq!(grab_state(&db, grab).await, "pending");
    let shown: Vec<_> = shown
        .iter()
        .map(|p| (p.episode, p.hash.as_str(), p.imported))
        .collect();
    assert_eq!(shown, [(2, HASH_B, false)]);
    assert_eq!(tag(&db, series_id, 2).await.unwrap().0, "grabbed");
}

// ─── Cancel download ────────────────────────────────────────────────

/// It may be somebody else's by now: the grab ends, and the person is told
/// that the torrent is still there.
#[tokio::test]
async fn cancel_leaves_a_torrent_the_client_has_elsewhere() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9052, "Lifecycle Show").await;
    let grab = in_flight(&db, series_id, &[2], UPGRADE, HASH_B).await;
    let client = Arc::new(Recorder {
        elsewhere: vec![item(HASH_B, UPGRADE)],
        ..Recorder::holding(vec![])
    });
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    let (status, body) = cancel(&state, 9052, 2, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 1);
    let told = body["torrent_failures"][0].as_str().unwrap_or_default();
    assert!(told.contains("left alone"), "{body}");
    assert!(client.deleted().is_empty(), "{:?}", client.deleted());
    assert_eq!(grab_state(&db, grab).await, "removed");
}

#[tokio::test]
async fn cancel_leaves_the_episodes_imported_download_alone() {
    // An upgrade in flight turns the tag `grabbed`. That is not an
    // import that forgot its tag: the imported grabs (the seeding file in
    // the library, a pack not yet fully imported) must not be deleted.
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9001, "Lifecycle Show").await;
    let kept = on_disk(&db, series_id, 2, ON_DISK, HASH_A).await;
    sqlx::query("UPDATE grabbed_torrents SET import_mode = 'partial' WHERE id = ?")
        .bind(kept)
        .execute(&db)
        .await
        .unwrap();
    let upgrade = in_flight(&db, series_id, &[2], UPGRADE, HASH_B).await;
    let client = Recorder::listing(vec![]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    let (status, body) = cancel(&state, 9001, 2, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(client.deleted(), vec![HASH_B.to_string()]);
    assert_eq!(grab_state(&db, kept).await, "imported");
    assert_eq!(grab_state(&db, upgrade).await, "removed");
    assert_eq!(tag(&db, series_id, 2).await, file_tag());
    assert_eq!(
        history(&db, series_id, 2).await,
        vec![row(ON_DISK, "completed"), row(UPGRADE, "removed")]
    );
}

#[tokio::test]
async fn cancel_with_nothing_downloading_deletes_no_download() {
    // The import landed and the tag still says `grabbed`: the tag is
    // put right and the imported download stays.
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9002, "Lifecycle Show").await;
    let imported = on_disk(&db, series_id, 4, ON_DISK, HASH_A).await;
    sqlx::query("UPDATE episode_quality_tags SET state = 'grabbed' WHERE series_id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let client = Recorder::listing(vec![]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    let (status, body) = cancel(&state, 9002, 4, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 0);
    assert!(client.deleted().is_empty(), "{:?}", client.deleted());
    assert_eq!(grab_state(&db, imported).await, "imported");
    assert_eq!(tag(&db, series_id, 4).await, file_tag());
    assert_eq!(
        history(&db, series_id, 4).await,
        vec![row(ON_DISK, "completed")]
    );
}

#[tokio::test]
async fn canceling_one_episode_of_a_pack_needs_the_whole_download_named() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9003, "Lifecycle Show").await;
    let pack = in_flight(&db, series_id, &[13, 14], PACK, HASH_A).await;
    let client = Recorder::listing(vec![]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    // Named by one episode, the pack is left as it is.
    let (status, body) = cancel(&state, 9003, 13, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["episodes"], serde_json::json!(["E13-E14"]));
    assert!(client.deleted().is_empty());
    assert_eq!(grab_state(&db, pack).await, "pending");
    assert_eq!(tag(&db, series_id, 14).await.unwrap().0, "grabbed");

    // Named whole, every episode of it goes back to missing.
    let (status, body) = cancel(&state, 9003, 13, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(client.deleted(), vec![HASH_A.to_string()]);
    assert_eq!(grab_state(&db, pack).await, "removed");
    for ep in [13, 14] {
        assert_eq!(tag(&db, series_id, ep).await, None, "episode {ep}");
        assert_eq!(
            history(&db, series_id, ep).await,
            vec![row(PACK, "removed")]
        );
    }
}

#[tokio::test]
async fn canceling_a_pack_clears_what_it_wrote_for_a_sibling_series() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9004, "Lifecycle Show").await;
    let sibling = seed_series(&db, 9005, "Lifecycle Show 2").await;
    let pack = in_flight(&db, series_id, &[1], PACK, HASH_A).await;
    grabbed_rows(&db, sibling, 1, PACK).await;
    grabbed_torrents::record_grab_series_routes(
        &db,
        &[grabbed_torrents::GrabSeriesRoute {
            grab_id: pack,
            series_id: sibling,
            file_indices: vec![1],
            episode_numbers: vec![1],
            matched_subtitle: String::new(),
            episode_offset: 0,
        }],
    )
    .await
    .unwrap();
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![])));

    let (status, body) = cancel(&state, 9004, 1, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["other_series"][0]["title"], "Lifecycle Show 2");

    let (status, body) = cancel(&state, 9004, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(tag(&db, sibling, 1).await, None);
    assert_eq!(history(&db, sibling, 1).await, vec![row(PACK, "removed")]);
}

#[tokio::test]
async fn a_cancel_preview_says_what_would_go_and_removes_nothing() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9006, "Lifecycle Show").await;
    let single = in_flight(&db, series_id, &[7], UPGRADE, HASH_B).await;
    let client = Recorder::listing(vec![]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    let (status, body) = cancel_pending_episode(
        State(state),
        Path((9006, 7)),
        Query(CancelPendingQuery {
            preview: true,
            whole_download: true,
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.0["preview"], true);
    assert_eq!(body.0["whole_download_needed"], false);
    assert_eq!(body.0["episodes"], serde_json::json!(["E07"]));
    assert!(client.deleted().is_empty());
    assert_eq!(grab_state(&db, single).await, "pending");
    assert_eq!(tag(&db, series_id, 7).await.unwrap().0, "grabbed");
}

#[tokio::test]
async fn cancel_leaves_a_download_alone_while_it_is_being_imported() {
    // The import has begun putting the upgrade's file in place: the
    // cancel changes nothing and says so, since the file lands anyway.
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9006, "Lifecycle Show").await;
    on_disk(&db, series_id, 2, ON_DISK, HASH_A).await;
    let upgrade = in_flight(&db, series_id, &[2], UPGRADE, HASH_B).await;
    let client = Recorder::listing(vec![]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));
    let filing = grabbed_torrents::begin_filing(&db, upgrade)
        .await
        .expect("the import takes a pending grab");

    let (status, body) = cancel(&state, 9006, 2, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 0);
    assert_eq!(
        body["note"],
        "The download has finished and is being imported."
    );
    assert!(client.deleted().is_empty(), "{:?}", client.deleted());
    assert_eq!(grab_state(&db, upgrade).await, "pending");
    assert_eq!(
        history(&db, series_id, 2).await,
        vec![row(ON_DISK, "completed"), row(UPGRADE, "grabbed")]
    );

    // Had the import not begun, the same cancel removes it.
    drop(filing);
    let (_, body) = cancel(&state, 9006, 2, false).await;
    assert_eq!(body["cancelled"], 1);
    assert_eq!(client.deleted(), vec![HASH_B.to_string()]);
    assert_eq!(grab_state(&db, upgrade).await, "removed");
}

// ─── Mark failed ────────────────────────────────────────────────────

#[tokio::test]
async fn mark_failed_touches_no_other_download() {
    // Only the pressed grab fails (and is not imported when it
    // finishes); no imported grab of the episode is deleted.
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9010, "Lifecycle Show").await;
    let kept = on_disk(&db, series_id, 3, ON_DISK, HASH_A).await;
    let history_id = grabbed_rows(&db, series_id, 3, UPGRADE).await;
    let chosen = pending_grab(&db, series_id, &[3], UPGRADE, HASH_B).await;
    let client = Recorder::listing(vec![]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    mark_failed(&state, series_id, 3, history_id, false)
        .await
        .unwrap();

    assert!(client.deleted().is_empty(), "{:?}", client.deleted());
    assert_eq!(grab_state(&db, kept).await, "imported");
    assert_eq!(grab_state(&db, chosen).await, "removed");
    assert_eq!(tag(&db, series_id, 3).await, file_tag());
    assert_eq!(
        history(&db, series_id, 3).await,
        vec![row(ON_DISK, "completed"), row(UPGRADE, "failed")]
    );
}

#[tokio::test]
async fn mark_failed_keeps_the_release_out_of_its_own_search() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9011, "Lifecycle Show").await;
    let history_id = grabbed_rows(&db, series_id, 5, UPGRADE).await;
    let chosen = pending_grab(&db, series_id, &[5], UPGRADE, HASH_B).await;
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![])));

    // Box unticked: blocked for the search that follows, then let go.
    let failed = fail_chosen_grab(&state, series_id, 5, history_id)
        .await
        .unwrap();
    assert!(
        grabbed_torrents::is_blocklisted_for(&db, HASH_B, Some(series_id))
            .await
            .unwrap()
    );
    settle_failed_grab(&db, &failed, false).await;
    assert!(
        !grabbed_torrents::is_blocklisted_for(&db, HASH_B, Some(series_id))
            .await
            .unwrap()
    );
    assert_eq!(grab_state(&db, chosen).await, "removed");
    assert_eq!(tag(&db, series_id, 5).await.unwrap().0, "failed");
}

#[tokio::test]
async fn mark_failed_on_a_pack_fails_every_episode_of_it() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9012, "Lifecycle Show").await;
    let history_id = grabbed_rows(&db, series_id, 19, PACK).await;
    grabbed_rows(&db, series_id, 20, PACK).await;
    let pack = pending_grab(&db, series_id, &[19, 20], PACK, HASH_A).await;
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![])));

    mark_failed(&state, series_id, 19, history_id, true)
        .await
        .unwrap();

    assert_eq!(grab_state(&db, pack).await, "failed");
    for ep in [19, 20] {
        assert_eq!(
            tag(&db, series_id, ep).await.unwrap().0,
            "failed",
            "episode {ep}"
        );
        assert_eq!(history(&db, series_id, ep).await, vec![row(PACK, "failed")]);
    }
}

#[tokio::test]
async fn mark_failed_refuses_a_grab_that_is_not_under_way() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9013, "Lifecycle Show").await;
    let imported = on_disk(&db, series_id, 6, ON_DISK, HASH_A).await;
    let history_id: i64 = sqlx::query_scalar("SELECT id FROM episode_grab_history")
        .fetch_one(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![])));

    let refused = mark_failed(&state, series_id, 6, history_id, true).await;

    assert_eq!(refused, Err(StatusCode::CONFLICT));
    assert_eq!(grab_state(&db, imported).await, "imported");
    assert_eq!(tag(&db, series_id, 6).await, file_tag());
    assert_eq!(
        history(&db, series_id, 6).await,
        vec![row(ON_DISK, "completed")]
    );
}

#[tokio::test]
async fn mark_failed_refuses_a_grab_that_is_being_imported() {
    // Refused once the import has begun: its file lands anyway.
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9014, "Lifecycle Show").await;
    on_disk(&db, series_id, 3, ON_DISK, HASH_A).await;
    let history_id = grabbed_rows(&db, series_id, 3, UPGRADE).await;
    let chosen = pending_grab(&db, series_id, &[3], UPGRADE, HASH_B).await;
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![])));
    let filing = grabbed_torrents::begin_filing(&db, chosen).await.unwrap();

    let refused = mark_failed(&state, series_id, 3, history_id, true).await;

    assert_eq!(refused, Err(StatusCode::CONFLICT));
    assert_eq!(grab_state(&db, chosen).await, "pending");
    assert_eq!(
        history(&db, series_id, 3).await,
        vec![row(ON_DISK, "completed"), row(UPGRADE, "grabbed")]
    );

    drop(filing);
    mark_failed(&state, series_id, 3, history_id, true)
        .await
        .unwrap();
    assert_eq!(grab_state(&db, chosen).await, "failed");
}

// ─── The progress poll's reconcile ──────────────────────────────────

#[tokio::test]
async fn the_poll_leaves_a_grab_with_no_hash_pending() {
    // A grab with no hash is looked up by name, never marked removed
    // while it downloads.
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9020, "Lifecycle Show").await;
    let hashless = in_flight(&db, series_id, &[12], UPGRADE, "").await;
    let client = Recorder::listing(vec![item(HASH_C, &UPGRADE.to_uppercase())]);
    let state = build_test_app_state(db.clone(), Some(client));

    let progress = poll(&state, 9020).await;

    assert_eq!(grab_state(&db, hashless).await, "pending");
    assert_eq!(tag(&db, series_id, 12).await.unwrap().0, "grabbed");
    // Found by name, as post-processing finds it.
    assert_eq!(progress.len(), 1);
    assert_eq!(progress[0].episode, 12);

    // Not found at all, it is still post-processing's to judge.
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![])));
    assert!(poll(&state, 9020).await.is_empty());
    assert_eq!(grab_state(&db, hashless).await, "pending");
}

#[tokio::test]
async fn a_removed_pack_leaves_an_earlier_releases_rows_alone() {
    // Episode 27 is in the library from a single. A pack for 27 and 28
    // is picked; the picker keeps 27's rows and writes 28's. The pack
    // is then removed in the client.
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9021, "Lifecycle Show").await;
    let single = on_disk(&db, series_id, 27, ON_DISK, HASH_A).await;
    grabbed_rows(&db, series_id, 28, PACK).await;
    let pack = pending_grab(&db, series_id, &[27, 28], PACK, HASH_B).await;
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![item(HASH_A, "a")])));

    poll(&state, 9021).await;

    assert_eq!(grab_state(&db, pack).await, "removed");
    assert_eq!(grab_state(&db, single).await, "imported");
    assert_eq!(tag(&db, series_id, 27).await, file_tag());
    assert_eq!(
        history(&db, series_id, 27).await,
        vec![row(ON_DISK, "completed")]
    );
    assert_eq!(tag(&db, series_id, 28).await, None);
    assert_eq!(
        history(&db, series_id, 28).await,
        vec![row(PACK, "removed")]
    );
}

#[tokio::test]
async fn a_removed_pack_leaves_another_download_of_its_episode_alone() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9022, "Lifecycle Show").await;
    let pack = in_flight(&db, series_id, &[29, 30], PACK, HASH_A).await;
    let single = in_flight(&db, series_id, &[29], UPGRADE, HASH_B).await;
    let client = Recorder::listing(vec![item(HASH_B, "single")]);
    let state = build_test_app_state(db.clone(), Some(client));

    let progress = poll(&state, 9022).await;

    assert_eq!(grab_state(&db, pack).await, "removed");
    assert_eq!(grab_state(&db, single).await, "pending");
    assert_eq!(progress.len(), 1);
    let (tag_state, _, _, release) = tag(&db, series_id, 29).await.unwrap();
    assert_eq!((tag_state.as_str(), release.as_str()), ("grabbed", UPGRADE));
    assert_eq!(
        history(&db, series_id, 29).await,
        vec![row(PACK, "removed"), row(UPGRADE, "grabbed")]
    );
    assert_eq!(tag(&db, series_id, 30).await, None);
}

#[tokio::test]
async fn a_removed_upgrade_gives_the_file_its_tag_back() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9023, "Lifecycle Show").await;
    on_disk(&db, series_id, 11, ON_DISK, HASH_A).await;
    let upgrade = in_flight(&db, series_id, &[11], UPGRADE, HASH_B).await;
    let state = build_test_app_state(db.clone(), Some(Recorder::listing(vec![item(HASH_A, "a")])));

    poll(&state, 9023).await;

    assert_eq!(grab_state(&db, upgrade).await, "removed");
    assert_eq!(tag(&db, series_id, 11).await, file_tag());
    assert_eq!(
        history(&db, series_id, 11).await,
        vec![row(ON_DISK, "completed"), row(UPGRADE, "removed")]
    );
}

#[tokio::test]
async fn a_grab_imported_while_the_poll_listed_stays_imported() {
    // An import that finishes between the poll's read and its listing
    // (and removes the item, as usenet and move imports do) must not be
    // marked removed from the stale `pending`.
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9024, "Lifecycle Show").await;
    let grab = in_flight(&db, series_id, &[1], UPGRADE, HASH_B).await;
    let client = Arc::new(Recorder {
        elsewhere: Vec::new(),
        items: vec![],
        deleted: Mutex::new(Vec::new()),
        usenet: false,
        on_list: Some((
            db.clone(),
            "UPDATE grabbed_torrents SET state = 'imported'; \
             UPDATE episode_quality_tags SET state = 'completed'; \
             UPDATE episode_grab_history SET state = 'completed'",
        )),
        unlisted: None,
    });
    let state = build_test_app_state(db.clone(), Some(client));

    poll(&state, 9024).await;

    assert_eq!(grab_state(&db, grab).await, "imported");
    assert_eq!(tag(&db, series_id, 1).await.unwrap().0, "completed");
    assert_eq!(
        history(&db, series_id, 1).await,
        vec![row(UPGRADE, "completed")]
    );
}

/// SABnzbd's Retry runs a job again under a new id. The episode's
/// download is that job now, not one the user removed.
#[tokio::test]
async fn the_poll_follows_a_job_that_was_retried_under_a_new_id() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9025, "Lifecycle Show").await;
    let grab = in_flight(&db, series_id, &[1], UPGRADE, "nzo-first").await;
    let client = Arc::new(Recorder {
        elsewhere: Vec::new(),
        items: vec![item("nzo-retried", UPGRADE)],
        deleted: Mutex::new(Vec::new()),
        usenet: true,
        on_list: None,
        unlisted: None,
    });
    let state = build_test_app_state(db.clone(), Some(client));

    poll(&state, 9025).await;

    assert_eq!(grab_state(&db, grab).await, "pending");
    let shown = poll(&state, 9025).await;
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].episode, 1);
    assert_eq!(tag(&db, series_id, 1).await.unwrap().0, "grabbed");
}

/// The indexer named the NZB otherwise than its title. The poll keeps the
/// job's name from before the Retry and knows it by that after.
#[tokio::test]
async fn the_poll_knows_a_retried_job_by_the_name_the_client_gave_it() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9026, "Lifecycle Show").await;
    let grab = in_flight(&db, series_id, &[1], UPGRADE, "nzo-first").await;
    let named = "lifecycle.show.e01.repost";
    let listing = |id: &str| {
        Arc::new(Recorder {
            elsewhere: Vec::new(),
            items: vec![item(id, named)],
            deleted: Mutex::new(Vec::new()),
            usenet: true,
            on_list: None,
            unlisted: None,
        })
    };

    poll(
        &build_test_app_state(db.clone(), Some(listing("nzo-first"))),
        9026,
    )
    .await;
    let retried = build_test_app_state(db.clone(), Some(listing("nzo-retried")));
    poll(&retried, 9026).await;

    assert_eq!(grab_state(&db, grab).await, "pending");
    assert_eq!(poll(&retried, 9026).await.len(), 1);
}

// ─── Deleting an episode's file ─────────────────────────────────────

/// A library with one series and episode 5 on disk, and a folder that
/// stands in for a download client's.
struct Library {
    db: SqlitePool,
    series_id: i64,
    anilist_id: i64,
    file: std::path::PathBuf,
    downloads: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}

async fn library(anilist_id: i64) -> Library {
    let tmp = tempfile::TempDir::new().unwrap();
    let media_root = tmp.path().join("media");
    let downloads = tmp.path().join("downloads");
    let folder = media_root.join("Lifecycle Show");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::create_dir_all(&downloads).unwrap();
    let file = folder.join("Lifecycle Show - S01E05.mkv");
    std::fs::write(&file, b"the library's episode five").unwrap();

    let db = in_memory_pool().await;
    let series_id = seed_series(&db, anilist_id, "Lifecycle Show").await;
    config::save_config(
        &db,
        &config::Config {
            media_root: media_root.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let detail = crate::services::anilist::AnimeDetail {
        is_adult: false,
        id: anilist_id,
        id_mal: None,
        title_romaji: "Lifecycle Show".into(),
        title_english: "Lifecycle Show".into(),
        title_native: "Lifecycle Show".into(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: "Finished".into(),
        episodes: Some(12),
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
    };
    crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
        .await
        .unwrap();
    Library {
        db,
        series_id,
        anilist_id,
        file,
        downloads,
        _tmp: tmp,
    }
}

impl Library {
    async fn stamp(&self, grab_id: i64, paths: &[&std::path::Path]) {
        let paths: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        grabbed_torrents::stamp_imported_source_paths(&self.db, grab_id, &paths)
            .await
            .unwrap();
    }

    async fn delete_episode(&self, client: Arc<Recorder>) -> StatusCode {
        let state = build_test_app_state(self.db.clone(), Some(client));
        delete_episode_file(State(state), HxRequest(false), Path((self.anilist_id, 5)))
            .await
            .status()
    }
}

#[tokio::test]
async fn deleting_an_episodes_file_is_told_once() {
    let library = library(9060).await;
    let state = build_test_app_state(library.db.clone(), None);
    let events = record_notifications(&state).await;
    for expected in [StatusCode::OK, StatusCode::NOT_FOUND] {
        let request = Path((library.anilist_id, 5));
        let resp = delete_episode_file(State(state.clone()), HxRequest(false), request).await;
        assert_eq!(resp.status(), expected);
    }
    let sent = events.wait_for(1).await;
    assert!(
        matches!(
            &sent[..],
            [NotificationEvent::Deleted { series_id, episode_number: Some(5), path, change, .. }]
                if *series_id == library.series_id
                    && *path == library.file.display().to_string()
                    && change.anilist_id == library.anilist_id
                    && change.file_gone
        ),
        "{sent:?}"
    );
}

fn usenet_client() -> Arc<Recorder> {
    Arc::new(Recorder {
        elsewhere: Vec::new(),
        items: vec![],
        deleted: Mutex::new(Vec::new()),
        usenet: true,
        on_list: None,
        unlisted: None,
    })
}

/// SABnzbd leaves the file a hard link was made from, and a grab from
/// before source paths were stamped has only the job folder to look in.
/// The client names it by its own path, which the client's Download path
/// turns into Ryokan's.
#[cfg(unix)]
#[tokio::test]
async fn deleting_a_usenet_episode_finds_its_source_below_the_clients_download_path() {
    let lib = library(9031).await;
    on_disk(&lib.db, lib.series_id, 5, ON_DISK, "nzo-done").await;
    let job = lib.downloads.join("the.job");
    std::fs::create_dir(&job).unwrap();
    let source = job.join("episode.mkv");
    std::fs::hard_link(&lib.file, &source).unwrap();
    // The same file under another job is not this download's to remove.
    let elsewhere = lib.downloads.join("another.job");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::hard_link(&lib.file, elsewhere.join("episode.mkv")).unwrap();
    sqlx::query(
        "INSERT INTO download_clients (id, name, kind, url, download_path, enabled) \
         VALUES (1, 'SABnzbd', 'sabnzbd', 'http://sab', ?, 1)",
    )
    .bind(lib.downloads.to_string_lossy())
    .execute(&lib.db)
    .await
    .unwrap();
    let on_the_client = "/config/Downloads/complete/the.job".to_string();
    let client = Arc::new(Recorder {
        usenet: true,
        ..Recorder::holding(vec![DownloadItem {
            save_path: on_the_client.clone(),
            content_path: on_the_client,
            ..item("nzo-done", ON_DISK)
        }])
    });

    assert_eq!(lib.delete_episode(client).await, StatusCode::OK);

    assert!(!source.exists());
    assert!(elsewhere.join("episode.mkv").exists());
}

#[tokio::test]
async fn deleting_a_file_leaves_the_upgrade_in_flight_its_rows() {
    // The tag and the `grabbed` history row are the upgrade's: they
    // stay, and the deleted file's own `completed` row is marked removed.
    let lib = library(9030).await;
    on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
    let upgrade = in_flight(&lib.db, lib.series_id, &[5], UPGRADE, HASH_B).await;

    let status = lib.delete_episode(Recorder::listing(vec![])).await;

    assert_eq!(status, StatusCode::OK);
    assert!(!lib.file.exists());
    assert_eq!(grab_state(&lib.db, upgrade).await, "pending");
    let (tag_state, _, _, release) = tag(&lib.db, lib.series_id, 5).await.unwrap();
    assert_eq!((tag_state.as_str(), release.as_str()), ("grabbed", UPGRADE));
    assert_eq!(
        history(&lib.db, lib.series_id, 5).await,
        vec![row(ON_DISK, "removed"), row(UPGRADE, "grabbed")]
    );
    // The file the grab's tag had displaced is gone, so a failure of
    // the upgrade now leaves the episode failed, not on disk.
    episode_tags::mark_grab_failed_for_release(&lib.db, lib.series_id, UPGRADE)
        .await
        .unwrap();
    assert_eq!(tag(&lib.db, lib.series_id, 5).await.unwrap().0, "failed");
}

/// A client whose daemon was just restarted won't give its list, so the
/// torrent stays in it. The file goes, and the answer says what did not.
#[tokio::test]
async fn deleting_a_file_says_when_its_download_stays_in_the_client() {
    const WHY: &str = "Deluge daemon still starting. Its list may still be missing torrents.";
    let trigger = async |id: i64, unlisted: Option<&'static str>| {
        let lib = library(id).await;
        let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
        let client = Arc::new(Recorder {
            unlisted,
            ..Recorder::holding(vec![item(HASH_A, ON_DISK)])
        });
        let state = build_test_app_state(lib.db.clone(), Some(client.clone()));
        let resp = delete_episode_file(State(state), HxRequest(true), Path((id, 5))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!lib.file.exists());
        assert_eq!(grab_state(&lib.db, grab).await, "removed");
        let header = resp.headers().get("HX-Trigger").unwrap().to_str().unwrap();
        let payload: serde_json::Value = serde_json::from_str(header).unwrap();
        (payload["ryokan-episode-deleted"].clone(), client.deleted())
    };

    let (said, deleted) = trigger(9032, Some(WHY)).await;
    assert_eq!(deleted, Vec::<String>::new());
    assert_eq!(
        (&said["ok"], &said["download_left"]),
        (&true.into(), &true.into())
    );
    let message = said["message"].as_str().unwrap();
    assert!(
        message.ends_with(
            "A download could not be removed from the download client: could not list the \
             client's downloads: Deluge daemon still starting. Its list may still be missing \
             torrents."
        ),
        "{message}"
    );

    let (said, deleted) = trigger(9033, None).await;
    assert_eq!(deleted, [HASH_A]);
    assert_eq!(said["download_left"], false);
    let message = said["message"].as_str().unwrap();
    assert!(!message.contains("could not be removed"), "{message}");
}

/// A pack in the client seeds its other episodes, and a download under its
/// indexer's seed rules goes when they are met.
#[tokio::test]
async fn deleting_an_episode_leaves_a_pack_or_a_download_under_seed_rules_seeding() {
    for (id, sql, state_after) in [
        (
            9046,
            "UPDATE grabbed_torrents SET is_batch = 1, episode_numbers = '[4,5]'",
            "imported",
        ),
        (
            9047,
            "UPDATE grabbed_torrents SET respect_seed_rules = 1",
            "removed",
        ),
    ] {
        let lib = library(id).await;
        let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
        sqlx::query(sql).execute(&lib.db).await.unwrap();
        let client = Recorder::listing(vec![item(HASH_A, ON_DISK)]);

        let status = lib.delete_episode(client.clone()).await;

        assert_eq!(status, StatusCode::OK);
        assert!(!lib.file.exists());
        assert_eq!(client.deleted(), Vec::<String>::new(), "{sql}");
        assert_eq!(grab_state(&lib.db, grab).await, state_after, "{sql}");
    }
}

/// The client is turned off. A torrent still in it is left behind; one
/// that had left it before, as after its seeding, is not.
#[tokio::test]
async fn a_download_that_had_left_a_turned_off_client_is_not_left_behind() {
    for (id, had_left) in [(9044, false), (9045, true)] {
        let lib = library(id).await;
        let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
        sqlx::query(
            "INSERT OR REPLACE INTO download_clients (id, name, kind, url, enabled) \
             VALUES (1, 'Old Deluge', 'deluge', 'http://127.0.0.1:9', 0)",
        )
        .execute(&lib.db)
        .await
        .unwrap();
        if had_left {
            grabbed_torrents::stamp_client_removed(&lib.db, grab)
                .await
                .unwrap();
        }
        let state = build_test_app_state(lib.db.clone(), None);

        let resp = delete_episode_file(State(state), HxRequest(true), Path((id, 5))).await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!lib.file.exists());
        assert_eq!(grab_state(&lib.db, grab).await, "removed");
        let header = resp.headers().get("HX-Trigger").unwrap().to_str().unwrap();
        let payload: serde_json::Value = serde_json::from_str(header).unwrap();
        let said = &payload["ryokan-episode-deleted"];
        assert_eq!(said["download_left"], !had_left, "{said}");
        let message = said["message"].as_str().unwrap();
        assert_eq!(
            message.contains("its download client (Old Deluge) is turned off"),
            !had_left,
            "{message}"
        );
        let logged: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE 'Leaving %'")
                .fetch_one(&lib.db)
                .await
                .unwrap();
        assert_eq!(logged, i64::from(!had_left));
    }
}

#[tokio::test]
async fn deleting_an_episode_leaves_a_torrents_source_path_alone() {
    // A torrent's files are the client's to delete, even the one the
    // import hardlinked from: unlinking it breaks the torrent. And a
    // stamped path can since hold another download.
    let lib = library(9031).await;
    let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
    let source = lib.downloads.join("Lifecycle Show - 05.mkv");
    std::fs::hard_link(&lib.file, &source).unwrap();
    let reused = lib.downloads.join("Lifecycle Show - 05 (again).mkv");
    std::fs::write(&reused, b"another torrent's file under the old name").unwrap();
    lib.stamp(grab, &[&source, &reused]).await;
    let client = Recorder::listing(vec![item(HASH_A, ON_DISK)]);

    let status = lib.delete_episode(client.clone()).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(client.deleted(), vec![HASH_A.to_string()]);
    assert!(source.exists(), "a torrent's own file was unlinked");
    assert!(reused.exists(), "a torrent's source path was unlinked");
}

/// A linked episode is deleted as the link. The file it names stays, inside
/// the media root or out of it, and so does a download that may own it.
#[cfg(unix)]
#[tokio::test]
async fn deleting_a_linked_episode_leaves_the_file_it_names() {
    for (anilist_id, inside) in [(9041, false), (9042, true)] {
        let lib = library(anilist_id).await;
        let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
        let holder = if inside {
            lib.file.parent().unwrap().with_file_name("originals")
        } else {
            lib.downloads.clone()
        };
        std::fs::create_dir_all(&holder).unwrap();
        let named = holder.join("Lifecycle Show - 05.mkv");
        std::fs::rename(&lib.file, &named).unwrap();
        std::os::unix::fs::symlink(&named, &lib.file).unwrap();
        lib.stamp(grab, &[&named]).await;
        let client = Recorder::listing(vec![]);

        let status = lib.delete_episode(client.clone()).await;

        assert_eq!(status, StatusCode::OK, "inside={inside}");
        assert!(!lib.file.is_symlink(), "the link is gone");
        assert_eq!(
            std::fs::read(&named).unwrap(),
            b"the library's episode five",
            "inside={inside}"
        );
        assert_eq!(client.deleted(), Vec::<String>::new());
        assert_eq!(grab_state(&lib.db, grab).await, "removed");
        assert!(tag(&lib.db, lib.series_id, 5).await.is_none());
    }
}

/// The same for a usenet job, whose files Ryokan unlinks itself.
#[cfg(unix)]
#[tokio::test]
async fn deleting_a_linked_episode_leaves_the_usenet_file_it_names() {
    let lib = library(9043).await;
    let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, "SABnzbd_nzo_link").await;
    let named = lib.downloads.join("job.mkv");
    std::fs::rename(&lib.file, &named).unwrap();
    std::os::unix::fs::symlink(&named, &lib.file).unwrap();
    lib.stamp(grab, &[&named]).await;

    let status = lib.delete_episode(usenet_client()).await;

    assert_eq!(status, StatusCode::OK);
    assert!(!lib.file.is_symlink());
    assert!(named.exists(), "the link's target was unlinked");
}

#[tokio::test]
async fn deleting_an_episode_leaves_a_usenet_path_written_since_the_import() {
    // A copy import shares no inode with the library file, so the
    // source is known by its size and by not having been written since
    // the import. A file of that size written afterwards is another
    // job's under the old name.
    let lib = library(9035).await;
    let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, "SABnzbd_nzo_copy").await;
    sqlx::query("UPDATE grabbed_torrents SET imported_at = datetime('now', '-1 hour')")
        .execute(&lib.db)
        .await
        .unwrap();
    let bytes = std::fs::read(&lib.file).unwrap();
    let copied_from = lib.downloads.join("copied.mkv");
    std::fs::write(&copied_from, &bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&copied_from)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
        .unwrap();
    let written_since = lib.downloads.join("later.mkv");
    std::fs::write(&written_since, vec![b'x'; bytes.len()]).unwrap();
    lib.stamp(grab, &[&copied_from, &written_since]).await;

    let status = lib.delete_episode(usenet_client()).await;

    assert_eq!(status, StatusCode::OK);
    assert!(!copied_from.exists(), "the imported source stayed");
    assert!(
        written_since.exists(),
        "a file written after the import was unlinked"
    );
}

#[tokio::test]
async fn deleting_an_episode_unlinks_only_the_usenet_source_it_imported() {
    let lib = library(9032).await;
    let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, "SABnzbd_nzo_one").await;
    // What the import hardlinked from, and a stamped path that now
    // holds something else.
    let source = lib.downloads.join("job").join("episode.mkv");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::hard_link(&lib.file, &source).unwrap();
    let reused = lib.downloads.join("other.mkv");
    std::fs::write(&reused, b"not what was imported").unwrap();
    lib.stamp(grab, &[&source, &reused]).await;

    let status = lib.delete_episode(usenet_client()).await;

    assert_eq!(status, StatusCode::OK);
    assert!(!source.exists(), "the imported source stayed");
    assert!(reused.exists(), "a file that was not imported was unlinked");
}

#[tokio::test]
async fn deleting_an_episode_leaves_the_path_of_a_job_ended_removed_or_moved() {
    // The grab has ended, its job has left the client, or its file was
    // moved into the library: what is at the path now is someone else's.
    for (anilist_id, stamp) in [
        (9033, "client_removed_at = CURRENT_TIMESTAMP"),
        (9043, "import_mode = 'move'"),
        (9044, "state = 'removed'"),
    ] {
        let lib = library(anilist_id).await;
        let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, "SABnzbd_nzo_two").await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE grabbed_torrents SET {stamp}"
        )))
        .execute(&lib.db)
        .await
        .unwrap();
        let source = lib.downloads.join("episode.mkv");
        std::fs::hard_link(&lib.file, &source).unwrap();
        lib.stamp(grab, &[&source]).await;

        let status = lib.delete_episode(usenet_client()).await;

        assert_eq!(status, StatusCode::OK);
        assert!(source.exists(), "{stamp}");
    }
}

#[tokio::test]
async fn deleting_an_episode_asks_no_client_for_a_download_that_had_left_it() {
    // A download Ryokan saw leave its client is not deleted: whatever
    // has that hash now was added by someone else. Nor is one the client
    // no longer lists as Ryokan's (moved to another category), seen or
    // not: a delete by hash would still take it. One still listed goes
    // with the file.
    for (anilist_id, seen_leaving, listed, goes) in [
        (9036, true, true, false),
        (9037, false, false, false),
        (9038, false, true, true),
    ] {
        let lib = library(anilist_id).await;
        let grab = on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
        if seen_leaving {
            grabbed_torrents::stamp_client_removed(&lib.db, grab)
                .await
                .unwrap();
        }
        let items = listed.then(|| item(HASH_A, ON_DISK));
        let client = Recorder::listing(items.into_iter().collect());

        let status = lib.delete_episode(client.clone()).await;

        assert_eq!(status, StatusCode::OK);
        assert!(!lib.file.exists());
        assert_eq!(grab_state(&lib.db, grab).await, "removed");
        assert_eq!(
            client.deleted() == [HASH_A],
            goes,
            "seen_leaving={seen_leaving} listed={listed}: {:?}",
            client.deleted()
        );
    }
}

#[tokio::test]
async fn removing_a_series_leaves_source_paths_it_cannot_show_are_its_own() {
    let lib = library(9034).await;
    // A torrent's path, a path of a grab that is no longer live, and a
    // usenet path now holding another file.
    let torrent = on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
    let torrent_path = lib.downloads.join("torrent.mkv");
    std::fs::write(&torrent_path, b"a torrent's").unwrap();
    lib.stamp(torrent, &[&torrent_path]).await;

    let ended = seed_grabbed_torrent(&lib.db, lib.series_id, "SABnzbd_nzo_old", "old", &[4]).await;
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'removed', download_client_id = 2 WHERE id = ?",
    )
    .bind(ended)
    .execute(&lib.db)
    .await
    .unwrap();
    let ended_path = lib.downloads.join("ended.mkv");
    std::fs::hard_link(&lib.file, &ended_path).unwrap();
    lib.stamp(ended, &[&ended_path]).await;

    let usenet = on_disk(
        &lib.db,
        lib.series_id,
        6,
        "[NZB] Lifecycle Show - 06",
        "SABnzbd_nzo_six",
    )
    .await;
    sqlx::query("UPDATE grabbed_torrents SET download_client_id = 2 WHERE id = ?")
        .bind(usenet)
        .execute(&lib.db)
        .await
        .unwrap();
    let imported = lib.downloads.join("imported.mkv");
    std::fs::hard_link(&lib.file, &imported).unwrap();
    let reused = lib.downloads.join("reused.mkv");
    std::fs::write(&reused, b"some other download").unwrap();
    lib.stamp(usenet, &[&imported, &reused]).await;

    let state = build_test_app_state(lib.db.clone(), Some(Recorder::listing(vec![])));
    {
        let mut pool = state.download_clients.write().await;
        let mut clients = pool.clients.clone();
        clients.insert(2, usenet_client() as Arc<dyn DownloadClient>);
        *pool = Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: pool.default_torrent_id,
            default_usenet_id: Some(2),
        });
    }
    let media_root = lib
        .file
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let report = super::super::cleanup::cleanup_series_files(
        &state,
        lib.series_id,
        "Lifecycle Show",
        "Lifecycle Show",
        Some(&media_root),
        "",
    )
    .await
    .unwrap();

    assert_eq!(report.folder_status, "removed", "{}", report.folder_detail);
    assert!(
        torrent_path.exists(),
        "a torrent's source path was unlinked"
    );
    assert!(
        ended_path.exists(),
        "an ended grab's source path was unlinked"
    );
    assert!(reused.exists(), "a file that was not imported was unlinked");
    assert!(!imported.exists(), "the imported usenet source stayed");
}

// ─── A download Ryokan cannot reach or cannot tell ──────────────────

/// A grab with no hash is found by name for the cancel, and the client is
/// asked to delete that download before the answer says it was removed.
#[tokio::test]
async fn cancel_of_a_grab_with_no_hash_removes_the_download_it_is() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9050, "Lifecycle Show").await;
    let hashless = in_flight(&db, series_id, &[12], UPGRADE, "").await;
    let client = Recorder::listing(vec![item(HASH_C, UPGRADE), item(HASH_B, "another show")]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));
    assert_eq!(poll(&state, 9050).await.len(), 1, "drawn as downloading");

    let (status, body) = cancel(&state, 9050, 12, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 1);
    assert_eq!(body["torrent_failures"], serde_json::json!([]));
    assert_eq!(grab_state(&db, hashless).await, "removed");
    assert_eq!(client.deleted(), vec![HASH_C.to_string()]);
}

/// The client names a torrent after its own metadata, so a grab with no
/// hash can only be told by the magnet it was added with.
#[tokio::test]
async fn cancel_of_a_grab_with_no_hash_goes_by_its_magnet() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9053, "Lifecycle Show").await;
    let hashless = in_flight(&db, series_id, &[12], UPGRADE, "").await;
    sqlx::query("UPDATE grabbed_torrents SET source_url = ? WHERE id = ?")
        .bind(format!("magnet:?xt=urn:btih:{HASH_C}"))
        .bind(hashless)
        .execute(&db)
        .await
        .unwrap();
    let client = Recorder::listing(vec![item(HASH_C, "Lifecycle.Show.12.mkv")]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    let (status, body) = cancel(&state, 9053, 12, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["torrent_failures"], serde_json::json!([]), "{body}");
    assert_eq!(client.deleted(), vec![HASH_C.to_string()]);
}

/// When the download can't be told apart (two of its name, or the one is
/// another grab's), none is deleted and the answer says it is still in
/// the client.
#[tokio::test]
async fn cancel_of_a_grab_it_cannot_find_says_the_download_is_still_there() {
    for another_grabs in [false, true] {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 9051, "Lifecycle Show").await;
        let hashless = in_flight(&db, series_id, &[12], UPGRADE, "").await;
        let listed = if another_grabs {
            // The same release, downloading for another series.
            let other = seed_series(&db, 9052, "Lifecycle Show 2").await;
            pending_grab(&db, other, &[1], UPGRADE, HASH_C).await;
            vec![item(HASH_C, UPGRADE)]
        } else {
            vec![item(HASH_C, UPGRADE), item(HASH_B, UPGRADE)]
        };
        let client = Recorder::listing(listed);
        let state = build_test_app_state(db.clone(), Some(client.clone()));

        let (status, body) = cancel(&state, 9051, 12, false).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(grab_state(&db, hashless).await, "removed");
        assert_eq!(client.deleted(), Vec::<String>::new(), "{another_grabs}");
        assert_eq!(
            body["torrent_failures"].as_array().map(Vec::len),
            Some(1),
            "{body}"
        );
    }
}

/// A grab on a client switched off in Settings is kept for when it is
/// back: the poll doesn't mark it removed, and a cancel doesn't ask the
/// default client (which answers a delete of a hash it lacks with
/// success).
#[tokio::test]
async fn a_grab_on_a_client_that_is_turned_off_is_not_judged_by_the_other_clients() {
    use crate::models::download_clients::{DownloadClientForm, insert};
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9053, "Lifecycle Show").await;
    let client_row = |name: &'static str, enabled: bool| DownloadClientForm {
        name,
        kind: "qbittorrent",
        url: "http://q",
        username: "",
        password: "",
        label: "",
        download_path: "",
        enabled,
        is_default: false,
    };
    assert_eq!(insert(&db, client_row("on", true)).await.unwrap(), 1);
    let off = insert(&db, client_row("off", false)).await.unwrap();
    let grab = in_flight(&db, series_id, &[12], UPGRADE, HASH_A).await;
    grabbed_torrents::set_download_client(&db, grab, Some(off))
        .await
        .unwrap();
    // A second grab whose client's row is gone altogether: that one can
    // be anywhere, and a clean listing of every client still settles it.
    let orphan = in_flight(&db, series_id, &[13], "[BD] Lifecycle Show - 13", HASH_B).await;
    grabbed_torrents::set_download_client(&db, orphan, Some(99))
        .await
        .unwrap();
    let client = Recorder::listing(vec![]);
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    poll(&state, 9053).await;

    assert_eq!(grab_state(&db, grab).await, "pending");
    assert_eq!(tag(&db, series_id, 12).await.unwrap().0, "grabbed");
    assert_eq!(grab_state(&db, orphan).await, "removed");

    let (status, body) = cancel(&state, 9053, 12, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(grab_state(&db, grab).await, "removed");
    assert_eq!(
        client.deleted(),
        Vec::<String>::new(),
        "another client was asked to delete it"
    );
    assert_eq!(
        body["torrent_failures"].as_array().map(Vec::len),
        Some(1),
        "{body}"
    );
}

/// The cancel reads the episode's downloads, then ends them one by one.
/// One that was imported in between is the library's by then: its row
/// stays as it is and its download is not deleted.
#[tokio::test]
async fn cancel_leaves_a_download_that_was_imported_since_it_looked() {
    let db = in_memory_pool().await;
    let series_id = seed_series(&db, 9054, "Lifecycle Show").await;
    // The older of two downloads of the episode. Its import finishes
    // while the cancel is listing the client for the newer one, which
    // has no hash.
    let older = in_flight(&db, series_id, &[12], ON_DISK, HASH_A).await;
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-2 hours') WHERE id = ?",
    )
    .bind(older)
    .execute(&db)
    .await
    .unwrap();
    let newer = in_flight(&db, series_id, &[12], UPGRADE, "").await;
    let client = Arc::new(Recorder {
        elsewhere: Vec::new(),
        items: vec![item(HASH_C, UPGRADE)],
        deleted: Mutex::new(Vec::new()),
        usenet: false,
        on_list: Some((
            db.clone(),
            "UPDATE grabbed_torrents SET state = 'imported' WHERE hash != ''",
        )),
        unlisted: None,
    });
    let state = build_test_app_state(db.clone(), Some(client.clone()));

    let (status, body) = cancel(&state, 9054, 12, false).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancelled"], 1);
    assert_eq!(grab_state(&db, newer).await, "removed");
    assert_eq!(grab_state(&db, older).await, "imported");
    assert_eq!(client.deleted(), vec![HASH_C.to_string()]);
}

// ─── Another season's file in the folder ────────────────────────────

/// The seasons of a multi-season pack copied into the first one's folder,
/// under the pack's own folder names. K-ON! has episodes 1 to 6; 7 and 8
/// are K-ON!!'s. They are not on K-ON!'s page, and Delete takes K-ON!'s
/// file or none, on a second click too.
#[tokio::test]
async fn a_delete_never_takes_a_file_in_a_folder_named_for_another_season() {
    for (first, second) in [
        ("K-ON! Season 1 (2009)", "K-ON! Season 2 (2010)"),
        ("K-On!", "K-On!!"),
    ] {
        let lib = library(5680).await;
        crate::test_support::make_k_on(&lib.db, lib.series_id).await;
        let folder = lib._tmp.path().join("media/K-ON!");
        let own = |n: i32| folder.join(format!("{first}/[Trix] K-ON! - {n:02} (BD 1080p AV1).mkv"));
        let others = |n: i32| {
            folder.join(format!(
                "{second}/[Trix] K-ON!! - {n:02} (BD 1080p AV1).mkv"
            ))
        };
        for path in (1..=6).map(own).chain((1..=8).map(others)) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"an episode").unwrap();
        }
        let state = build_test_app_state(lib.db.clone(), None);
        let on_page = crate::services::own_season::read_files(
            &lib.db,
            lib.series_id,
            13,
            media::scan_series_folder(&lib._tmp.path().join("media").to_string_lossy(), "K-ON!")
                .await,
        )
        .await
        .shown_episodes();
        assert_eq!(on_page, (1..=6).collect(), "{second}");

        for (episode, answer) in [
            (7, StatusCode::NOT_FOUND),
            (1, StatusCode::OK),
            (1, StatusCode::NOT_FOUND),
        ] {
            let resp = delete_episode_file(
                State(state.clone()),
                HxRequest(false),
                Path((lib.anilist_id, episode)),
            )
            .await;
            assert_eq!(resp.status(), answer, "{second}: episode {episode}");
        }
        assert!(!own(1).exists());
        for path in (2..=6).map(own).chain((1..=8).map(others)) {
            assert!(path.exists(), "{} was deleted", path.display());
        }
    }
}

/// Series that share a name with another entry of their franchise, each
/// with its episodes in a folder under its own name, as real packs ship
/// them (`[DB] Chihayafuru 2+OVA`, `[Trix] Steins;Gate (Complete Series)`,
/// `[FAV] Hunter x Hunter`, `[Asenshi] Little Witch Academia`).
/// `(anilist id, title, format, episodes, year)`.
type Entry = (i64, &'static str, &'static str, i32, i32);
const OWN_FOLDERS: &[(Entry, &str, Entry, &str, &str)] = &[
    (
        (14397, "Chihayafuru 2", "TV", 25, 2013),
        "PREQUEL",
        (10800, "Chihayafuru", "TV", 25, 2011),
        "[DB] Chihayafuru 2+OVA [Dual Audio 10bit BD1080p][HEVC-x265]",
        "[DB]Chihayafuru 2_-_01_(Dual Audio_10bit_BD1080p_x265).mkv",
    ),
    (
        (20513, "PSYCHO-PASS 2", "TV", 11, 2014),
        "PREQUEL",
        (13601, "PSYCHO-PASS", "TV", 22, 2012),
        "Psycho-Pass 2",
        "[Cleo]Psycho-Pass_2_-_01_(Dual Audio_10bit_BD1080p_x265).mkv",
    ),
    (
        (21127, "Steins;Gate 0", "TV", 23, 2018),
        "PREQUEL",
        (9253, "Steins;Gate", "TV", 24, 2011),
        "Steins;Gate 0",
        "[Trix] Steins;Gate 0 - 01 [A1A444CA].mkv",
    ),
    (
        (11061, "Hunter x Hunter (2011)", "TV", 148, 2011),
        "ALTERNATIVE",
        (136, "Hunter x Hunter", "TV", 62, 1999),
        "[FAV] Hunter x Hunter [BD 540p x264 AAC]",
        "[FAV] Hunter x Hunter - 01 [BD 540p x264 AAC].mkv",
    ),
    (
        (21858, "Little Witch Academia (TV)", "TV", 25, 2017),
        "ALTERNATIVE",
        (14349, "Little Witch Academia", "MOVIE", 1, 2013),
        "[Asenshi] Little Witch Academia [BD 810p AAC]",
        "[Asenshi] Little Witch Academia - 01 [BD 810p AAC].mkv",
    ),
];

/// A series' own files stay its own when their folder goes by the series'
/// name: on its page, on disk for monitoring, and Delete's to take.
#[tokio::test]
async fn a_folder_of_the_series_own_name_holds_its_own_files() {
    use crate::models::{local_metadata, metadata_cache};
    use crate::services::{monitoring, own_season};
    let mut wrong = Vec::new();
    for (own, relation, other, dir, name) in OWN_FOLDERS {
        let lib = library(own.0).await;
        sqlx::query(
            "UPDATE series SET title = ?1, title_romaji = ?1, title_english = ?1, \
             folder_name = 'Own', format = ?2, episodes = ?3, status = 'FINISHED', \
             cumulative_offset_known = 1 WHERE id = ?4",
        )
        .bind(own.1)
        .bind(own.2)
        .bind(own.3)
        .bind(lib.series_id)
        .execute(&lib.db)
        .await
        .unwrap();
        let base = metadata_cache::get_by_series_id(&lib.db, lib.series_id)
            .await
            .unwrap()
            .unwrap()
            .detail;
        let detail = |e: &Entry| {
            let mut d = base.clone();
            d.id = e.0;
            d.title_romaji = e.1.to_string();
            d.title_english = e.1.to_string();
            d.title_native = String::new();
            d.format = e.2.to_string();
            d.episodes = Some(e.3);
            d.season_year = Some(e.4);
            d.end_year = Some(e.4 + 1);
            d
        };
        let theirs = detail(other);
        let mut ours = detail(own);
        ours.relations = vec![crate::services::anilist::RelatedEntry {
            id: other.0,
            id_mal: None,
            title_romaji: other.1.to_string(),
            title_english: other.1.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: other.2.to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes: Some(other.3),
            relation_type: relation.to_string(),
            season_year: Some(other.4),
            media_type: "ANIME".to_string(),
        }];
        local_metadata::replace_relations_for_provider(&lib.db, own.0, &ours)
            .await
            .unwrap();
        metadata_cache::upsert_provider(&lib.db, other.0, None, &theirs)
            .await
            .unwrap();
        metadata_cache::upsert(&lib.db, lib.series_id, own.0, None, &ours)
            .await
            .unwrap();
        let media_root = lib._tmp.path().join("media");
        let file = media_root.join("Own").join(dir).join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"an episode").unwrap();

        let read = own_season::read_files(
            &lib.db,
            lib.series_id,
            i64::from(own.3),
            media::scan_series_folder(&media_root.to_string_lossy(), "Own").await,
        )
        .await;
        if !read.shown_episodes().contains(&1) {
            wrong.push(format!("{}: not on the page", own.1));
        }
        if !read.present_episodes().contains(&1) {
            wrong.push(format!("{}: missing to every automatic path", own.1));
        }
        monitoring::set_mode(
            &lib.db,
            lib.series_id,
            crate::models::monitoring::MonitorMode::Missing,
            None,
        )
        .await
        .unwrap();
        if crate::models::monitoring::get_monitored_episode_numbers(&lib.db, lib.series_id)
            .await
            .unwrap()
            .contains(&1)
        {
            wrong.push(format!("{}: Missing Episodes turns it on", own.1));
        }
        let state = build_test_app_state(lib.db.clone(), None);
        let resp =
            delete_episode_file(State(state), HxRequest(false), Path((lib.anilist_id, 1))).await;
        if resp.status() != StatusCode::OK {
            wrong.push(format!("{}: Delete answers {}", own.1, resp.status()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// With the recycle bin on another disk a large episode takes longer to go
/// than a reverse proxy waits. The rows about the file have to follow it.
#[tokio::test]
async fn a_file_delete_whose_request_is_cut_is_still_carried_out() {
    use futures_util::FutureExt;
    let lib = library(9041).await;
    grabbed_rows(&lib.db, lib.series_id, 5, ON_DISK).await;
    crate::models::episode_tags::mark_completed(&lib.db, lib.series_id, &[5])
        .await
        .unwrap();
    let state = build_test_app_state(lib.db.clone(), None);

    let answer = delete_episode_file(State(state), HxRequest(false), Path((lib.anilist_id, 5)))
        .now_or_never();

    assert!(answer.is_none(), "cut before it answered");
    let mut tagged = true;
    for _ in 0..200 {
        let tags = crate::models::episode_tags::get_for_series(&lib.db, lib.series_id)
            .await
            .unwrap();
        tagged = !tags.is_empty();
        if !tagged {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(!tagged, "the episode still reads as downloaded");
    assert!(!lib.file.exists());
}

// ─── A file numbered like the episode ───────────────────────────────

impl Library {
    /// The library's row under another series' name and `files` in its
    /// folder in place of its own.
    async fn becomes(&self, title: &str, episodes: i32, files: &[&str]) {
        sqlx::query(
            "UPDATE series SET title = ?1, title_romaji = ?1, title_english = ?1, \
             format = 'TV', episodes = ?2, cumulative_offset_known = 1 WHERE id = ?3",
        )
        .bind(title)
        .bind(episodes)
        .bind(self.series_id)
        .execute(&self.db)
        .await
        .unwrap();
        std::fs::remove_file(&self.file).unwrap();
        for name in files {
            std::fs::write(self.file.with_file_name(name), name).unwrap();
        }
    }

    /// Delete on `episode`: the answer, and the names still in the folder.
    async fn delete(&self, episode: i32) -> (StatusCode, Vec<String>) {
        let state = build_test_app_state(self.db.clone(), None);
        let status = delete_episode_file(
            State(state),
            HxRequest(false),
            Path((self.anilist_id, episode)),
        )
        .await
        .status();
        let mut left: Vec<String> = std::fs::read_dir(self.file.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        (status, left)
    }
}

/// A BD batch kept flat, its specials beside the episodes. Delete on
/// episode 1 takes episode 1, and a second click takes nothing.
#[tokio::test]
async fn a_delete_never_takes_a_special_numbered_like_the_episode() {
    let lib = library(9050).await;
    let episode = "[BlurayDesuYo] Amagi Brilliant Park - 01 (BD 1920x1080 10bit FLAC).mkv";
    let mut others = vec![
        "[BlurayDesuYo] Amagi Brilliant Park - 02 (BD 1920x1080 10bit FLAC).mkv",
        "[BlurayDesuYo] Amagi Brilliant Park - OVA 01 (BD 1920x1080 10bit FLAC).mkv",
        "[BlurayDesuYo] Amagi Brilliant Park - Picture Drama 01 (BD 1920x1080 10bit FLAC).mkv",
        "[BlurayDesuYo] Amagi Brilliant Park - Special 1 (BD 1920x1080 10bit FLAC).mkv",
    ];
    others.sort_unstable();
    let files: Vec<&str> = others.iter().copied().chain([episode]).collect();
    lib.becomes("Amagi Brilliant Park", 13, &files).await;

    let (status, left) = lib.delete(1).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(left, others);
    let (status, left) = lib.delete(1).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(left, others);
}

/// A show with nothing to do with the series, whose file the page lists
/// because its name may be one nobody told Ryokan.
#[tokio::test]
async fn a_delete_refuses_a_file_that_says_nothing_of_the_series() {
    let lib = library(9051).await;
    let own = "[BlurayDesuYo] Amagi Brilliant Park - 05 (BD 1920x1080 10bit FLAC).mkv";
    let theirs = [
        "JoJo's Bizarre Adventure - S01E06.mkv",
        "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 05 [720p].mkv",
    ];
    lib.becomes("Amagi Brilliant Park", 13, &[own, theirs[0], theirs[1]])
        .await;
    for (episode, answer) in [
        (6, StatusCode::CONFLICT),
        (5, StatusCode::OK),
        (5, StatusCode::CONFLICT),
    ] {
        let (status, left) = lib.delete(episode).await;
        assert_eq!(status, answer, "episode {episode}");
        assert!(theirs.iter().all(|name| left.contains(&name.to_string())));
    }
}

/// Another library show kept in a folder of its own inside the series', the
/// recycle bin off. AniList's title has `(TV)`, and the folder may not.
#[tokio::test]
async fn a_delete_never_takes_an_episode_from_another_library_show_s_folder() {
    let own = "[BlurayDesuYo] Amagi Brilliant Park - 05 (BD 1920x1080 10bit FLAC).mkv";
    for folder in [
        "JoJo's Bizarre Adventure",
        "JoJo's Bizarre Adventure (TV)",
        "JoJo's Bizarre Adventure (2012)",
    ] {
        let lib = library(9054).await;
        seed_series(&lib.db, 9055, "JoJo's Bizarre Adventure (TV)").await;
        let theirs = format!("{folder}/05.mkv");
        std::fs::create_dir(lib.file.with_file_name(folder)).unwrap();
        lib.becomes("Amagi Brilliant Park", 13, &[own, &theirs])
            .await;

        assert_eq!(lib.delete(5).await.0, StatusCode::OK, "{folder}");
        assert_ne!(lib.delete(5).await.0, StatusCode::OK, "{folder}");
        assert!(!lib.file.with_file_name(own).exists());
        assert!(lib.file.with_file_name(&theirs).exists(), "{folder}");
    }
}

/// The same in the folder of a sequel whose names give no season, where the
/// page leaves out a file with a later season's tag. The classify scan still
/// writes the episode a row from it, and the row has the button. Where the
/// page names the stranger, Delete is about that file, and never takes the
/// series' own in its place.
#[tokio::test]
async fn a_delete_refuses_a_stranger_whose_season_is_unclear() {
    use crate::services::anibridge;
    let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (142_329, 348_545, 3, 1, 11),
        (101_922, 348_545, 1, 1, 26),
    ])
    .await;
    for (theirs, on_page) in [
        ("Laid-Back Camp - S01E02.mkv", true),
        ("Laid-Back Camp - S02E02.mkv", false),
        ("Laid-Back Camp - S03E02.mkv", false),
        ("Laid-Back Camp - S04E02.mkv", false),
        (
            "[ASW] Yuru Camp S3 - 02 [1080p HEVC x265 10Bit][AAC].mkv",
            true,
        ),
    ] {
        let lib = library(142_329).await;
        let own = "Kimetsu no Yaiba - Yuukaku-hen - S03E02.mkv";
        lib.becomes("Kimetsu no Yaiba: Yuukaku-hen", 11, &[theirs, own])
            .await;
        let state = build_test_app_state(lib.db.clone(), None);
        let Ok(Json(rows)) = series_episodes_json(State(state), Path(lib.anilist_id)).await else {
            panic!("the page's episodes could not be read");
        };
        let named = &rows.iter().find(|row| row.number == 2).unwrap().filename;
        assert_eq!(named == theirs, on_page, "{theirs}: {named}");
        if on_page {
            let both = vec![own.to_string(), theirs.to_string()];
            assert_eq!(lib.delete(2).await, (StatusCode::CONFLICT, both));
            std::fs::remove_file(lib.file.with_file_name(theirs)).unwrap();
            assert_eq!(lib.delete(2).await, (StatusCode::OK, vec![]));
        } else {
            let left = vec![theirs.to_string()];
            assert_eq!(lib.delete(2).await, (StatusCode::OK, left.clone()));
            assert_eq!(lib.delete(2).await, (StatusCode::CONFLICT, left));
        }
    }
}

/// Reclassify, a restore from the bin (which runs it) and the library scan
/// write a history row for the file they find. That is no import, and does
/// not make a stranger the series' own.
#[tokio::test]
async fn a_row_reclassify_or_the_scan_wrote_leaves_a_stranger_alone() {
    use crate::services::recycle::{RecycleKind, RecycleOutcome, recycle};
    const FLAT: &str = "JoJo's Bizarre Adventure - S01E05.mkv";
    const BELOW: &str = "Season 1/JoJo's Bizarre Adventure - S01E05.mkv";
    for (how, theirs) in [
        ("reclassify", BELOW),
        ("restore", BELOW),
        ("scan, an old grab", FLAT),
        ("scan, two imports", FLAT),
    ] {
        let lib = library(9053).await;
        let folder = lib.file.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(folder.join("Season 1")).unwrap();
        let own = "Season 1/Amagi Brilliant Park - S01E05.mkv";
        lib.becomes("Amagi Brilliant Park", 13, &[own, theirs])
            .await;
        let state = build_test_app_state(lib.db.clone(), None);
        let pack = "[BlurayDesuYo] Amagi Brilliant Park (01-13) (BD 1080p)";
        if how == "scan, two imports" {
            // The first file went missing outside Ryokan, and the episode
            // was grabbed again: both rows are still `completed`.
            for (release, at) in [(pack, "2026-01-01"), ("[G] Amagi - 05", "2026-05-01")] {
                sqlx::query(
                    "INSERT INTO episode_grab_history (series_id, episode_number, quality_tag, \
                     release_title, release_group, file_name, size_bytes, is_batch, state, \
                     grabbed_at) VALUES (?, 5, 'BD-1080p', ?, 'G', \
                     'Amagi Brilliant Park - S01E05.mkv', 1, ?, 'completed', ?)",
                )
                .bind(lib.series_id)
                .bind(release)
                .bind(release == pack)
                .bind(at)
                .execute(&lib.db)
                .await
                .unwrap();
            }
        }
        assert_eq!(lib.delete(5).await.0, StatusCode::OK, "{how}: its own file");
        assert_eq!(lib.delete(5).await.0, StatusCode::CONFLICT, "{how}");
        match how {
            "reclassify" => {
                crate::handlers::library::crud::reclassify_on_disk_episode(
                    &state,
                    lib.series_id,
                    5,
                )
                .await
                .unwrap();
            }
            "restore" => {
                // Where an older version's Delete put it.
                let mut cfg = config::get_config(&lib.db).await.unwrap().unwrap();
                cfg.recycle_bin_path = lib._tmp.path().join("bin").to_string_lossy().into_owned();
                config::save_config(&lib.db, &cfg).await.unwrap();
                let gone = recycle(
                    &lib.db,
                    &cfg.recycle_bin_path,
                    RecycleKind::Episode,
                    Some(lib.series_id),
                    "Amagi Brilliant Park",
                    &folder.join(theirs),
                )
                .await;
                let Ok(RecycleOutcome::Recycled { entry_id }) = gone else {
                    panic!("not recycled");
                };
                let back =
                    crate::handlers::library::recycle::restore(State(state), Path(entry_id)).await;
                assert_eq!(back.status(), StatusCode::OK);
            }
            _ => {
                if how == "scan, an old grab" {
                    // An older version's, which left no history.
                    seed_grabbed_torrent(&lib.db, lib.series_id, HASH_A, pack, &[4, 5]).await;
                    sqlx::query("UPDATE grabbed_torrents SET state = 'imported'")
                        .execute(&lib.db)
                        .await
                        .unwrap();
                    sqlx::query("DELETE FROM episode_grab_history")
                        .execute(&lib.db)
                        .await
                        .unwrap();
                }
                crate::services::post_processing::scan_library_for_unclassified(&state).await;
            }
        }
        assert_eq!(lib.delete(5).await.0, StatusCode::CONFLICT, "{how}");
        assert!(folder.join(theirs).exists(), "{how}: deleted {theirs}");
        // And removing the series with its files.
        let media_root = folder.parent().unwrap().to_str().unwrap();
        let scan = media::scan_series_folder(media_root, "Lifecycle Show").await;
        assert_eq!(scan.len(), 1, "{how}");
        let removal =
            crate::services::own_season::files_to_delete(&lib.db, lib.series_id, scan, &[], &[])
                .await;
        assert_eq!((removal.files.len(), removal.stay), (0, 1), "{how}");
    }
}

/// Delete refuses the stranger, so the toast's Undo must not ask for it to
/// go first, nor the stranger's own restore for the series' file. The two are
/// asked about together where both have a season the series may not be.
#[tokio::test]
async fn an_undo_is_not_refused_for_a_stranger_s_file() {
    use crate::services::anibridge;
    use crate::services::recycle::{RecycleKind, RecycleOutcome, recycle};
    let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (142_329, 348_545, 3, 1, 11),
        (101_922, 348_545, 1, 1, 26),
        (104_578, 267_440, 3, 13, 22),
        (99_147, 267_440, 3, 1, 12),
    ])
    .await;
    for (id, title, count, own) in [
        (
            142_329,
            "Kimetsu no Yaiba: Yuukaku-hen",
            11,
            "Kimetsu no Yaiba - Yuukaku-hen - S03E02.mkv",
        ),
        (
            104_578,
            "Shingeki no Kyojin Season 3 Part 2",
            10,
            "Shingeki no Kyojin Season 3 Part 2 - S03E02.mkv",
        ),
    ] {
        let lib = library(id).await;
        let theirs = "Laid-Back Camp - S03E02.mkv";
        lib.becomes(title, count, &[own, theirs]).await;
        let mut cfg = config::get_config(&lib.db).await.unwrap().unwrap();
        cfg.recycle_bin_path = lib._tmp.path().join("bin").to_string_lossy().into_owned();
        config::save_config(&lib.db, &cfg).await.unwrap();
        let state = build_test_app_state(lib.db.clone(), None);

        let resp = delete_episode_file(
            State(state.clone()),
            HxRequest(false),
            Path((lib.anilist_id, 2)),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "{title}");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["deleted"], own);
        let entry = body["recycle_entry_id"].as_str().unwrap().to_string();
        let undone =
            crate::handlers::library::recycle::restore(State(state.clone()), Path(entry)).await;
        assert_eq!(undone.status(), StatusCode::OK, "{title}");

        // Where an older version's Delete put it.
        let gone = recycle(
            &lib.db,
            &cfg.recycle_bin_path,
            RecycleKind::Episode,
            Some(lib.series_id),
            title,
            &lib.file.with_file_name(theirs),
        )
        .await;
        let Ok(RecycleOutcome::Recycled { entry_id }) = gone else {
            panic!("not recycled");
        };
        let back = crate::handlers::library::recycle::restore(State(state), Path(entry_id)).await;
        assert_eq!(back.status(), StatusCode::OK, "{title}");
        for name in [own, theirs] {
            assert!(lib.file.with_file_name(name).exists(), "{title}: {name}");
        }
    }
}

/// The next show of the franchise kept in the folder. Delete takes the
/// series' own file or none.
#[tokio::test]
async fn a_delete_never_takes_another_series_file() {
    let lib = library(20799).await;
    let own =
        "[HorribleSubs] JoJo's Bizarre Adventure - Stardust Crusaders Egypt Arc - 01 [720p].mkv";
    let theirs = [
        "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 01 [720p].mkv",
        "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 02 [720p].mkv",
    ];
    let english = "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt";
    lib.becomes(english, 24, &[own, theirs[0], theirs[1]]).await;
    let next = (
        21450,
        "JoJo no Kimyou na Bouken: Diamond wa Kudakenai",
        "JoJo's Bizarre Adventure: Diamond is Unbreakable",
        39,
    );
    crate::test_support::cache_sequel(&lib.db, lib.series_id, next).await;

    for (episode, answer) in [
        (2, StatusCode::NOT_FOUND),
        (1, StatusCode::OK),
        (1, StatusCode::NOT_FOUND),
    ] {
        let (status, left) = lib.delete(episode).await;
        assert_eq!(status, answer, "episode {episode}");
        assert!(theirs.iter().all(|name| left.contains(&name.to_string())));
    }
}

/// JUJUTSU KAISEN 23 is titled "The Origin of Blind Obedience: 2". Kept
/// under a name with the episode first, its file reads as episode 2.
const JJK_23: [&str; 2] = [
    "Jujutsu Kaisen - 23 The Origin of Blind Obedience - 2.mkv",
    "[EMBER] Jujutsu Kaisen - 23 The Origin of Blind Obedience - 2 [1080p].mkv",
];
const JJK_2: &str = "Season 01/JUJUTSU KAISEN - S01E02.mkv";

/// Delete on episode 2, as often as it is clicked, takes episode 2's file
/// and leaves episode 23's. The page names the file that goes.
#[tokio::test]
async fn a_delete_never_takes_a_file_that_may_be_another_episode() {
    let lib = library(113_415).await;
    let folder = lib.file.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(folder.join("Season 01")).unwrap();
    lib.becomes("JUJUTSU KAISEN", 24, &[JJK_23[0], JJK_23[1], JJK_2])
        .await;
    let on_page = |episode: i32| {
        let state = build_test_app_state(lib.db.clone(), None);
        let id = lib.anilist_id;
        async move {
            let Ok(Json(rows)) = series_episodes_json(State(state), Path(id)).await else {
                panic!("the page's episodes could not be read");
            };
            let row = rows.into_iter().find(|row| row.number == episode);
            row.unwrap().filename
        }
    };
    let named = on_page(2).await;

    let (status, _) = lib.delete(2).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!folder.join(JJK_2).exists(), "episode 2 was left");
    assert_eq!(named, JJK_2);

    // Only episode 23's files are left to read as episode 2. A person who
    // matched them in Library Import said whose they are, not which episode.
    for matched_by_hand in [false, true] {
        for name in JJK_23.iter().filter(|_| matched_by_hand) {
            let id = lib.series_id;
            let size = std::fs::metadata(folder.join(name)).unwrap().len() as i64;
            crate::models::episode_tags::record_picked_by_hand(
                &lib.db, id, 2, "", name, name, size,
            )
            .await
            .unwrap();
        }
        let state = build_test_app_state(lib.db.clone(), None);
        let resp =
            delete_episode_file(State(state), HxRequest(false), Path((lib.anilist_id, 2))).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["ok"], false);
        let message = body["message"].as_str().unwrap();
        assert!(
            JJK_23.iter().any(|name| message.contains(name)),
            "{message}"
        );
    }
    for name in JJK_23 {
        assert!(folder.join(name).exists(), "deleted {name}");
    }
}

/// The series' own name has the number: 2 is its season, and in the file it
/// is the episode.
#[tokio::test]
async fn a_delete_leaves_the_episode_numbered_like_the_season() {
    let own = "Season 01/JUJUTSU KAISEN Season 2 - S01E01.mkv";
    let theirs = "Jujutsu Kaisen - 02 Title - 1.mkv";
    let lib = library(145_064).await;
    let folder = lib.file.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(folder.join("Season 01")).unwrap();
    lib.becomes("JUJUTSU KAISEN Season 2", 23, &[own, theirs])
        .await;

    assert_eq!(lib.delete(1).await.0, StatusCode::OK);
    assert!(!folder.join(own).exists(), "episode 1 was left");
    for _ in 0..2 {
        assert_eq!(lib.delete(1).await.0, StatusCode::CONFLICT);
        assert!(folder.join(theirs).exists(), "deleted episode 2's file");
    }

    // The season's number after the name, as a release writes it.
    let lib = library(145_065).await;
    let released = "[Group] Jujutsu Kaisen 2 - 01 [1080p].mkv";
    lib.becomes("JUJUTSU KAISEN Season 2", 23, &[released])
        .await;
    assert_eq!(lib.delete(1).await, (StatusCode::OK, vec![]));
}

/// The toast's Undo puts episode 2 back beside a file that only may be
/// episode 2 as well. And the episode 23 an older version took for episode
/// 2 comes back beside the real one.
#[tokio::test]
async fn an_undo_is_not_refused_for_a_file_that_may_be_another_episode() {
    let lib = library(113_416).await;
    let folder = lib.file.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(folder.join("Season 01")).unwrap();
    lib.becomes("JUJUTSU KAISEN", 24, &[JJK_23[0], JJK_23[1], JJK_2])
        .await;
    let bin = lib._tmp.path().join("bin").to_string_lossy().into_owned();
    let mut cfg = config::get_config(&lib.db).await.unwrap().unwrap();
    cfg.recycle_bin_path = bin.clone();
    config::save_config(&lib.db, &cfg).await.unwrap();
    let state = build_test_app_state(lib.db.clone(), None);
    let undo = |entry: String| {
        let state = state.clone();
        async move {
            crate::handlers::library::recycle::restore(State(state), Path(entry))
                .await
                .status()
        }
    };

    let resp = delete_episode_file(
        State(state.clone()),
        HxRequest(false),
        Path((lib.anilist_id, 2)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["deleted"], JJK_2);
    let entry = body["recycle_entry_id"].as_str().unwrap().to_string();
    assert!(!folder.join(JJK_2).exists());
    assert_eq!(undo(entry).await, StatusCode::OK);
    assert!(folder.join(JJK_2).exists());

    let crate::services::recycle::RecycleOutcome::Recycled { entry_id } =
        crate::services::recycle::recycle(
            &lib.db,
            &bin,
            crate::services::recycle::RecycleKind::Episode,
            Some(lib.series_id),
            "JUJUTSU KAISEN",
            &folder.join(JJK_23[0]),
        )
        .await
        .unwrap()
    else {
        panic!("not recycled");
    };
    assert_eq!(undo(entry_id).await, StatusCode::OK);
    assert!(folder.join(JJK_23[0]).exists());
}

/// A file named only by its number, or under a short name, says less than
/// the show's own name does, and still only one episode. It can be deleted,
/// after the one that says it best.
#[tokio::test]
async fn a_name_with_one_number_is_deleted_as_before() {
    let lib = library(9051).await;
    let [best, number, short, open] = [
        "Lifecycle Show - 05 - 100 Years Later.mkv",
        "05.mkv",
        "LS - 05.mkv",
        "Lifecycle Show - 800 Million - 05.mkv",
    ];
    lib.becomes("Lifecycle Show", 12, &[best, number, short, open])
        .await;
    let (status, left) = lib.delete(5).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(left, [number, short, open]);
    assert_eq!(lib.delete(5).await.0, StatusCode::OK);
    assert_eq!(lib.delete(5).await, (StatusCode::OK, vec![open.into()]));
    assert_eq!(
        lib.delete(5).await,
        (StatusCode::CONFLICT, vec![open.into()])
    );
}

/// A naming template can put a number of its own before the episode's. The
/// record of the import says which episode the file is.
#[tokio::test]
async fn a_file_ryokan_imported_is_deleted_whatever_its_name() {
    let name = "Lifecycle Show - 800 Million - 05.mkv";
    for (release, group) in [
        (ON_DISK, "Web"),
        // Library Import records the name the file came with, and no group.
        ("[Group] Lifecycle Show - 05 [1080p].mkv", ""),
    ] {
        let lib = library(9052).await;
        lib.becomes("Lifecycle Show", 12, &[name]).await;
        let unknown = ClassificationResult::unknown();
        let id = lib.series_id;
        episode_tags::record_grab(&lib.db, id, 5, &unknown, release, group, 1, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&lib.db, id, &[5])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(&lib.db, id, 5, name, 100)
            .await
            .unwrap();
        assert_eq!(lib.delete(5).await, (StatusCode::OK, vec![]), "{release}");
    }
}

/// Twelve episodes, each with its commentary beside it as `named` gives the
/// two. Which of two files the folder lists first is the disk's to say, so
/// they are written in turns.
async fn with_commentaries(
    anilist_id: i64,
    named: fn(i32) -> [String; 2],
) -> (Library, Vec<[String; 2]>) {
    let lib = library(anilist_id).await;
    let pairs: Vec<[String; 2]> = (1..=12).map(named).collect();
    let files: Vec<&str> = pairs
        .iter()
        .enumerate()
        .flat_map(|(at, [episode, copy])| match at % 2 {
            0 => [episode.as_str(), copy],
            _ => [copy.as_str(), episode],
        })
        .collect();
    lib.becomes("Princess Principal", 12, &files).await;
    (lib, pairs)
}

fn by_the_template(n: i32) -> [String; 2] {
    ["", " [Commentary]"].map(|tag| format!("Princess Principal - S01E{n:02}{tag}.mkv"))
}

/// The commentary names the show, and the episode does not.
fn only_the_copy_names_the_show(n: i32) -> [String; 2] {
    match n {
        ..=6 => [
            format!("{n:02}.mkv"),
            format!("Princess Principal - {n:02} (Audio Commentary) [BD].mkv"),
        ],
        _ => [
            format!("{n:02} [1080p BluRay].mkv"),
            format!("Princess Principal - S01E{n:02} [480p] [Commentary].mkv"),
        ],
    }
}

/// The page names the episode and not its commentary, Delete takes that file
/// with its torrent, and Undo puts it back beside the commentary. With only
/// the commentary left, that is the episode's file.
#[tokio::test]
async fn a_delete_takes_the_episode_and_leaves_its_commentary() {
    let (lib, pairs) = with_commentaries(9054, by_the_template).await;
    let mut cfg = config::get_config(&lib.db).await.unwrap().unwrap();
    cfg.recycle_bin_path = lib._tmp.path().join("bin").to_string_lossy().into_owned();
    config::save_config(&lib.db, &cfg).await.unwrap();
    on_disk(&lib.db, lib.series_id, 5, ON_DISK, HASH_A).await;
    let client = Recorder::listing(vec![item(HASH_A, ON_DISK)]);
    let state = build_test_app_state(lib.db.clone(), Some(client.clone()));

    let Ok(Json(rows)) = series_episodes_json(State(state.clone()), Path(lib.anilist_id)).await
    else {
        panic!("the page's episodes could not be read");
    };
    let named: Vec<&str> = (1..=12)
        .map(|n| rows.iter().find(|row| row.number == n).unwrap())
        .map(|row| row.filename.as_str())
        .collect();
    let episodes: Vec<&str> = pairs.iter().map(|[episode, _]| episode.as_str()).collect();
    assert_eq!(named, episodes);

    for (at, [episode, copy]) in pairs.iter().enumerate() {
        let answer = delete_episode_file(
            State(state.clone()),
            HxRequest(false),
            Path((lib.anilist_id, at as i32 + 1)),
        )
        .await;
        assert_eq!(answer.status(), StatusCode::OK);
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["deleted"], *episode);
        assert!(lib.file.with_file_name(copy).exists(), "deleted {copy}");
        // One of each order. Restore answers 409 while an import runs, and
        // under `cargo test` another test's can.
        if at > 1 {
            continue;
        }
        let entry = body["recycle_entry_id"].as_str().unwrap().to_string();
        let undone =
            crate::handlers::library::recycle::restore(State(state.clone()), Path(entry)).await;
        assert_eq!(undone.status(), StatusCode::OK, "{episode}");
        assert!(lib.file.with_file_name(episode).exists());
    }
    assert_eq!(client.deleted(), [HASH_A]);

    let (status, left) = lib.delete(12).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!left.contains(&pairs[11][1]));
}

/// Beside a file that goes by a name the series does not have, the page
/// shows the commentary and Delete takes it. Undo gives the episode its row
/// back.
#[tokio::test]
async fn a_commentary_the_page_shows_is_the_episodes_again_after_an_undo() {
    let lib = library(9058).await;
    let copy = "Princess Principal - 02 (Audio Commentary) [BD].mkv";
    let files = [copy, "[Group] Purinpuri - 02.mkv"];
    lib.becomes("Princess Principal", 12, &files).await;
    let mut cfg = config::get_config(&lib.db).await.unwrap().unwrap();
    cfg.recycle_bin_path = lib._tmp.path().join("bin").to_string_lossy().into_owned();
    config::save_config(&lib.db, &cfg).await.unwrap();
    let state = build_test_app_state(lib.db.clone(), None);
    let row = async || {
        episode_tags::get_for_series(&lib.db, lib.series_id)
            .await
            .unwrap()
            .remove(&2)
            .map(|tag| (tag.release_title, tag.state))
    };
    let described = Some((copy.to_string(), "completed".to_string()));
    crate::services::post_processing::scan_library_for_unclassified(&state).await;
    assert_eq!(row().await, described);

    let answer = delete_episode_file(
        State(state.clone()),
        HxRequest(false),
        Path((lib.anilist_id, 2)),
    )
    .await;
    assert_eq!(answer.status(), StatusCode::OK);
    let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["deleted"], copy);
    assert_eq!(row().await, None);

    let entry = body["recycle_entry_id"].as_str().unwrap().to_string();
    let undone = crate::handlers::library::recycle::restore(State(state), Path(entry)).await;
    assert_eq!(undone.status(), StatusCode::OK);
    assert_eq!(row().await, described);
}

/// The row the scan writes for files Ryokan did not import is about the
/// episode: the page shows its quality, and an upgrade is judged by it.
#[tokio::test]
async fn the_scan_describes_the_episode_and_not_its_commentary() {
    let mut wrong = Vec::new();
    for (id, named) in [
        (9055, by_the_template as fn(i32) -> [String; 2]),
        (9056, only_the_copy_names_the_show),
    ] {
        let (lib, pairs) = with_commentaries(id, named).await;
        let state = build_test_app_state(lib.db.clone(), None);
        crate::services::post_processing::scan_library_for_unclassified(&state).await;
        let tags = episode_tags::get_for_series(&lib.db, lib.series_id)
            .await
            .unwrap();
        for (tag, [episode, _]) in (1..=12).map(|n| &tags[&n]).zip(&pairs) {
            let stated = if episode.contains("1080p") {
                "1080p"
            } else {
                "Unknown"
            };
            if tag.release_title != *episode || tag.resolution != stated {
                wrong.push(format!(
                    "{episode}: {} {}",
                    tag.release_title, tag.resolution
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "not described: {wrong:#?}");
}

/// A commentary that is all there is of its episode is described as any
/// other file is.
#[tokio::test]
async fn the_scan_describes_a_commentary_with_no_episode_beside_it() {
    let lib = library(9057).await;
    let copy = "Princess Principal - S01E02 [480p] [Commentary].mkv";
    lib.becomes("Princess Principal", 12, &["01.mkv", copy])
        .await;
    let state = build_test_app_state(lib.db.clone(), None);
    crate::services::post_processing::scan_library_for_unclassified(&state).await;
    let tags = episode_tags::get_for_series(&lib.db, lib.series_id)
        .await
        .unwrap();
    assert_eq!(tags[&2].release_title, copy);
}

/// The library scan and Reclassify write a history row of their own for a
/// file they find in an episode's place. Such a row is no import.
#[tokio::test]
async fn a_row_the_scan_or_reclassify_wrote_does_not_settle_the_episode() {
    let theirs = format!("Season 01/{}", JJK_23[0]);
    for (id, by_the_scan) in [(113_420, true), (113_421, false)] {
        let lib = library(id).await;
        let folder = lib.file.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(folder.join("Season 01")).unwrap();
        lib.becomes("JUJUTSU KAISEN", 24, &[&theirs]).await;
        let state = build_test_app_state(lib.db.clone(), None);
        // An older version's grab of the episode, which left no history.
        let pack = "[Judas] Jujutsu Kaisen (Season 1) [1080p]";
        if by_the_scan {
            seed_grabbed_torrent(&lib.db, lib.series_id, HASH_A, pack, &[1, 2]).await;
            sqlx::query("UPDATE grabbed_torrents SET state = 'imported'")
                .execute(&lib.db)
                .await
                .unwrap();
            crate::services::post_processing::scan_library_for_unclassified(&state).await;
        } else {
            crate::handlers::library::crud::reclassify_on_disk_episode(&state, lib.series_id, 2)
                .await
                .unwrap();
        }
        let release: String = sqlx::query_scalar(
            "SELECT release_title FROM episode_grab_history WHERE series_id = ?",
        )
        .bind(lib.series_id)
        .fetch_one(&lib.db)
        .await
        .unwrap();
        assert_eq!(release, if by_the_scan { pack } else { &theirs });

        assert_eq!(lib.delete(2).await.0, StatusCode::CONFLICT);
        assert!(folder.join(&theirs).exists());
    }
}

/// While the TVDB mappings are not in, a later season's tag is unclear, and
/// the page shows only the season the series' names give. Delete takes that
/// file, not the other season's `S03E05`, however little its name says.
#[tokio::test]
async fn a_delete_takes_the_file_the_page_names_before_the_mappings_are_in() {
    use crate::services::anibridge;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::expect_mappings();
    for (id, title, files) in [
        (
            113_417,
            "Show Season 2",
            ["Season 2/05.mkv", "Season 3/Show S03E05.mkv"],
        ),
        (
            113_418,
            "Show Season 3",
            ["Season 3/Show S03E05.mkv", "Season 2/Show S02E05.mkv"],
        ),
    ] {
        let lib = library(id).await;
        let folder = lib.file.parent().unwrap().to_path_buf();
        for season in ["Season 2", "Season 3"] {
            std::fs::create_dir_all(folder.join(season)).unwrap();
        }
        lib.becomes(title, 12, &files).await;
        let state = build_test_app_state(lib.db.clone(), None);
        let Ok(Json(rows)) = series_episodes_json(State(state), Path(id)).await else {
            panic!("the page's episodes could not be read");
        };
        let named = &rows.iter().find(|row| row.number == 5).unwrap().filename;
        assert_eq!(named, files[0], "{title}");
        assert_eq!(lib.delete(5).await.0, StatusCode::OK);
        assert!(
            !folder.join(files[0]).exists(),
            "{title}: left the one named"
        );
        assert!(
            folder.join(files[1]).exists(),
            "{title}: deleted {}",
            files[1]
        );
    }
    anibridge::clear_cache_for_tests().await;
}

/// `S2 - 05` is the second season's episode 5 as much as `S02E05` is, and
/// `S1 - 05` in a second season's folder is the first's.
#[tokio::test]
async fn a_delete_never_takes_a_file_marked_with_another_season() {
    use crate::services::anibridge;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let theirs_and_own = [
        (
            "Lifecycle Show",
            "[Group] Lifecycle Show S2 - 05 [1080p].mkv",
            "Lifecycle Show - 05.mkv",
        ),
        (
            "Lifecycle Show",
            "[Group] Lifecycle Show 2nd Season - 05 [1080p].mkv",
            "Lifecycle Show - 05.mkv",
        ),
        (
            "Lifecycle Show 2nd Season",
            "[Group] Lifecycle Show S1 - 05 [1080p].mkv",
            "[Group] Lifecycle Show S2 - 05 [1080p].mkv",
        ),
    ];
    for expected in [false, true] {
        anibridge::clear_cache_for_tests().await;
        if expected {
            anibridge::expect_mappings();
        }
        for (title, theirs, own) in theirs_and_own {
            let lib = library(113_419).await;
            lib.becomes(title, 12, &[theirs, own]).await;
            let left = vec![theirs.to_string()];
            assert_eq!(lib.delete(5).await, (StatusCode::OK, left.clone()));
            assert_eq!(lib.delete(5).await, (StatusCode::CONFLICT, left));
        }
    }
    anibridge::clear_cache_for_tests().await;
}

/// A season's number in the show's name is the season, not a second number
/// that could be the episode, and it may be the series' own.
#[tokio::test]
async fn a_file_marked_with_the_series_own_season_is_deleted() {
    use crate::services::anibridge;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let deleted = async |title: &str, before: i64, file: &str| {
        let lib = library(113_422).await;
        lib.becomes(title, 13, &[file]).await;
        sqlx::query("UPDATE series SET cumulative_prior_episodes = ? WHERE id = ?")
            .bind(before)
            .bind(lib.series_id)
            .execute(&lib.db)
            .await
            .unwrap();
        lib.delete(1).await.0 == StatusCode::OK
    };
    for expected in [false, true] {
        anibridge::clear_cache_for_tests().await;
        if expected {
            anibridge::expect_mappings();
        }
        for (title, before, file) in [
            ("Overlord II", 13, "[Group] Overlord S2 - 01 [1080p].mkv"),
            ("Overlord II", 13, "[Group] Overlord II - 01 [1080p].mkv"),
            ("Overlord II", 13, "Overlord 2 - 01.mkv"),
            ("Overlord II", 13, "[Group] Overlord 2 - 01 [1080p].mkv"),
            ("Haikyuu!! 2nd Season", 25, "Haikyuu!! 2 - 01.mkv"),
            ("Show 2nd Season Part 2", 24, "Show S2 - 01.mkv"),
            ("Show 2nd Season Part 2", 24, "Show 2 - 01.mkv"),
        ] {
            assert!(deleted(title, before, file).await, "{title}: {file}");
        }
        for (title, before, file) in [
            // Episode 2, by its place in the name or its zero.
            ("Overlord II", 13, "Overlord - 02 The Dark Warrior - 1.mkv"),
            ("Overlord II", 13, "Overlord 2 The Dark Warrior - 1.mkv"),
            ("Overlord II", 13, "Overlord 02 - 01.mkv"),
            // Season 2 in another season's folder.
            ("Overlord", 0, "Overlord 2 - 01.mkv"),
            ("Overlord III", 26, "Overlord 2 - 01.mkv"),
            // Not a name of the series.
            ("Overlord II", 13, "OL 2 - 01.mkv"),
        ] {
            assert!(!deleted(title, before, file).await, "{title}: {file}");
        }
        // A sequel whose names give no season: its files' marker can be its
        // own, once nothing more is to come that could say otherwise.
        let file = "Dr. Stone S3 - 01.mkv";
        let went = deleted("Dr. STONE: NEW WORLD", 35, file).await;
        assert_eq!(went, !expected);
    }
    anibridge::clear_cache_for_tests().await;
}

// ─── Plex's match file ──────────────────────────────────────────────

/// Plex's `.plexmatch` lists the series' episode files, so a delete
/// takes the episode's line out and its undo puts it back. A file with
/// no line would be read by its own name, as another season's episode.
#[tokio::test]
async fn a_delete_and_its_undo_keep_the_plex_file_in_step() {
    use crate::services::{anibridge, plexmatch};
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    // The series is season 2 of TMDB show 500.
    anibridge::seed_tmdb_episode_spans_for_tests(&[(500, 2, 1, 12, 9040, 1)]).await;
    let lib = library(9040).await;
    let folder = lib.file.parent().unwrap().to_path_buf();
    std::fs::write(folder.join("Lifecycle Show - S01E06.mkv"), b"six").unwrap();
    let mut cfg = config::get_config(&lib.db).await.unwrap().unwrap();
    cfg.media_server_kind = "plex".to_string();
    cfg.recycle_bin_path = lib._tmp.path().join("bin").to_string_lossy().into_owned();
    config::save_config(&lib.db, &cfg).await.unwrap();
    let read = || std::fs::read_to_string(folder.join(plexmatch::FILE_NAME)).unwrap();
    let five = "ep: S02E05: Lifecycle Show - S01E05.mkv\n";
    let six = "ep: S02E06: Lifecycle Show - S01E06.mkv\n";

    assert_eq!(
        plexmatch::sync_series(&lib.db, lib.series_id).await,
        plexmatch::Synced::Written
    );
    assert!(read().ends_with(&format!("{five}{six}")), "{}", read());

    let state = build_test_app_state(lib.db.clone(), None);
    let resp = delete_episode_file(
        State(state.clone()),
        HxRequest(false),
        Path((lib.anilist_id, 5)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(!read().contains(five), "{}", read());
    assert!(read().ends_with(six), "{}", read());

    let entry = body["recycle_entry_id"]
        .as_str()
        .expect("recycled")
        .to_string();
    let resp = crate::handlers::library::recycle::restore(State(state), Path(entry)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(read().ends_with(&format!("{five}{six}")), "{}", read());
    anibridge::clear_cache_for_tests().await;
}

// ─── A second part numbered on from the first ───────────────────────

/// 86 Part 2 under TVDB's numbering, which keeps both parts in season 1:
/// `S01E12` is its episode 1. Deleting episode 12 must not take it, and
/// a restored file goes back to the episode it holds.
#[tokio::test]
async fn a_second_part_s_files_are_deleted_and_restored_by_its_own_episodes() {
    use crate::services::anibridge;
    use crate::test_support::{Sequel, seed_sequel};
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(131_586, 378_609, 1, Some(11))]).await;
    let db = in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    config::save_config(
        &db,
        &config::Config {
            media_root: tmp.path().join("media").display().to_string(),
            recycle_bin_path: tmp.path().join("bin").display().to_string(),
            recycle_bin_age_days: 30,
            ..config::Config::default()
        },
    )
    .await
    .unwrap();
    let series_id = seed_sequel(
        &db,
        &Sequel {
            anilist_id: 131_586,
            romaji: "86: Eighty Six Part 2",
            english: "86 EIGHTY-SIX Part 2",
            episodes: 12,
            prequel_id: 116_589,
            prequel_romaji: "86: Eighty Six",
            prequel_english: "86 EIGHTY-SIX",
            prequel_episodes: 11,
        },
    )
    .await;
    let folder = tmp.path().join("media").join("86 EIGHTY-SIX Part 2");
    std::fs::create_dir_all(&folder).unwrap();
    let trix = |n: i32| {
        folder.join(format!(
            "[Trix] 86 (Eighty-Six) S01E{n} (AV1 1080p Opus).mkv"
        ))
    };
    for n in [12, 13, 15, 18] {
        std::fs::write(trix(n), format!("episode {n}")).unwrap();
    }
    let state = build_test_app_state(db.clone(), None);
    let delete = |episode: i32| {
        let state = state.clone();
        async move {
            delete_episode_file(State(state), HxRequest(false), Path((series_id, episode))).await
        }
    };

    assert_eq!(delete(12).await.status(), StatusCode::NOT_FOUND);
    assert!(trix(12).exists(), "episode 1's file went as episode 12's");

    let resp = delete(2).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!trix(13).exists());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["episode_numbers"], serde_json::json!([2]), "{body}");
    let entry = body["recycle_entry_id"].as_str().unwrap().to_string();

    // Episode 2 arrived again under Ryokan's own name.
    let again = folder.join("86 EIGHTY-SIX Part 2 - S01E02.mkv");
    std::fs::write(&again, b"new").unwrap();
    let restore =
        || crate::handlers::library::recycle::restore(State(state.clone()), Path(entry.clone()));
    assert_eq!(restore().await.status(), StatusCode::CONFLICT);
    assert!(!trix(13).exists());

    std::fs::remove_file(&again).unwrap();
    assert_eq!(restore().await.status(), StatusCode::OK);
    assert!(trix(13).exists());
    let tagged: Vec<i32> = sqlx::query_scalar(
        "SELECT episode_number FROM episode_quality_tags \
         WHERE series_id = ? AND state = 'completed'",
    )
    .bind(series_id)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(tagged, [2]);
    anibridge::clear_cache_for_tests().await;
}

/// Hataraku Maou-sama!! (12 episodes after 13) with only its second
/// part's files in the folder, which that group numbers on with no season:
/// `15` is the second part's episode 3, not episode 2.
#[tokio::test]
async fn a_delete_leaves_the_next_part_s_unmarked_files() {
    use crate::services::anibridge;
    use crate::test_support::{Sequel, seed_sequel};
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let db = in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    config::save_config(
        &db,
        &config::Config {
            media_root: tmp.path().join("media").display().to_string(),
            ..config::Config::default()
        },
    )
    .await
    .unwrap();
    let series_id = seed_sequel(
        &db,
        &Sequel {
            anilist_id: 130_592,
            romaji: "Hataraku Maou-sama!!",
            english: "The Devil is a Part-Timer! Season 2",
            episodes: 12,
            prequel_id: 15_809,
            prequel_romaji: "Hataraku Maou-sama!",
            prequel_english: "The Devil is a Part-Timer!",
            prequel_episodes: 13,
        },
    )
    .await;
    sqlx::query("UPDATE series SET folder_name = 'Maou' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let folder = tmp.path().join("media/Maou");
    std::fs::create_dir_all(&folder).unwrap();
    let file = |n: i32| {
        folder.join(format!(
            "[Chihiro] Hataraku Maou-sama!! {n} [1080p Hi10P AAC].mkv"
        ))
    };
    for n in 13..=24 {
        std::fs::write(file(n), b"part 2").unwrap();
    }
    let state = build_test_app_state(db, None);
    let delete = |episode: i32| {
        let state = state.clone();
        async move {
            delete_episode_file(State(state), HxRequest(false), Path((series_id, episode)))
                .await
                .status()
        }
    };
    anibridge::seed_tvdb_ranges_for_tests(&[
        (130_592, 267_441, 2, 1, 12),
        (155_168, 267_441, 2, 13, 24),
    ])
    .await;
    assert_eq!(delete(2).await, StatusCode::NOT_FOUND);
    // The same before the mappings are in.
    anibridge::clear_cache_for_tests().await;
    assert_eq!(delete(2).await, StatusCode::NOT_FOUND);
    assert!((13..=24).all(|n| file(n).exists()));
    // Under the number the page gives it, a file can be deleted.
    assert_eq!(delete(15).await, StatusCode::OK);
    assert!(!file(15).exists());
}

/// A disc release's OVA, `- 13` after 12 episodes in a second season after
/// 12, may be that season's first episode counted on. It is deleted and
/// restored as 13, whatever holds episode 1.
#[tokio::test]
async fn a_number_that_may_count_on_is_deleted_and_restored_as_named() {
    use crate::services::anibridge;
    use crate::test_support::{Sequel, seed_sequel};
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_ranges_for_tests(&[(7_300_002, 73, 2, 1, 12)]).await;
    let db = in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    config::save_config(
        &db,
        &config::Config {
            media_root: tmp.path().join("media").display().to_string(),
            recycle_bin_path: tmp.path().join("bin").display().to_string(),
            recycle_bin_age_days: 30,
            ..config::Config::default()
        },
    )
    .await
    .unwrap();
    let series_id = seed_sequel(
        &db,
        &Sequel {
            anilist_id: 7_300_002,
            romaji: "Show Season 2",
            english: "Show Season 2",
            episodes: 12,
            prequel_id: 7_300_001,
            prequel_romaji: "Show",
            prequel_english: "Show",
            prequel_episodes: 12,
        },
    )
    .await;
    let folder = tmp.path().join("media/Show Season 2");
    std::fs::create_dir_all(&folder).unwrap();
    let ova = folder.join("[Disc] Show - 13.mkv");
    std::fs::write(&ova, b"ova").unwrap();
    let state = build_test_app_state(db, None);
    let delete = |episode: i32| {
        let state = state.clone();
        async move {
            delete_episode_file(State(state), HxRequest(false), Path((series_id, episode))).await
        }
    };
    assert_eq!(delete(1).await.status(), StatusCode::NOT_FOUND);
    assert!(ova.exists());
    let resp = delete(13).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!ova.exists());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let entry = body["recycle_entry_id"].as_str().unwrap().to_string();
    std::fs::write(folder.join("Show Season 2 - S01E01.mkv"), b"one").unwrap();
    let restored = crate::handlers::library::recycle::restore(State(state), Path(entry)).await;
    assert_eq!(restored.status(), StatusCode::OK);
    assert!(ova.exists());
    anibridge::clear_cache_for_tests().await;
}
