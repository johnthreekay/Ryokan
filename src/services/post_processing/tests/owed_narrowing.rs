//! A pack still to be narrowed to its series' files: not imported before
//! that, and narrowed by a pass even with post-processing off.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{cache_detail, done_file, grab_state, landed, seeding};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture};
use crate::models::{grabbed_torrents, metadata_cache, pending_grabs};
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
};
use crate::services::post_processing;

const ARC: &str = "Show Title: Silver Harbor";
const FILES: [&str; 3] = [
    "Show Title Crimson Lake - 01.mkv",
    "Show Title Silver Harbor - 01.mkv",
    "Show Title Silver Harbor - 02.mkv",
];

/// A finished pack whose file selection can be refused.
struct FinishedPack {
    item: DownloadItem,
    files: Mutex<Vec<DownloadFile>>,
    refuses: Mutex<bool>,
}

#[async_trait]
impl DownloadClient for FinishedPack {
    async fn test(&self) -> Result<String, String> {
        Ok("mock".into())
    }
    async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
        Ok(AddOutcome::Added)
    }
    async fn add_torrent_with_file_filter(
        &self,
        _url: &str,
        _hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        Ok(SelectiveOutcome::AwaitingFiles)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(vec![self.item.clone()])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(self.files.lock().unwrap().clone())
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
        Ok(())
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        ids: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        if *self.refuses.lock().unwrap() {
            return Err("HTTP 500".into());
        }
        let mut files = self.files.lock().unwrap();
        for &i in ids {
            files[i].wanted = wanted;
        }
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "Transmission"
    }
}

/// A pack of two arcs, downloaded whole and grabbed for the second.
async fn owed_pack(hash: &str) -> (ImportFixture, Arc<FinishedPack>) {
    let fx = seed_import_fixture(hash, "Show Title Collection", &[1, 2], true, &FILES).await;
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    for name in FILES {
        std::fs::write(fx.source_dir.join(name), name).unwrap();
    }
    cache_detail(&fx, 2).await;
    let mut detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap()
        .detail;
    detail.title_romaji = ARC.to_string();
    detail.title_english = ARC.to_string();
    metadata_cache::upsert(&fx.db, fx.series_id, 1, None, &detail)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE series SET title = ?1, title_romaji = ?1, title_english = ?1, \
         format = 'TV', episodes = 2 WHERE id = ?2",
    )
    .bind(ARC)
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    grabbed_torrents::set_narrowing_owed(&fx.db, fx.grab_id, true)
        .await
        .unwrap();
    let client = Arc::new(FinishedPack {
        item: seeding(hash, &fx.source_dir),
        files: Mutex::new(FILES.iter().map(|name| done_file(name)).collect()),
        refuses: Mutex::new(false),
    });
    let shared: Arc<dyn DownloadClient> = client.clone();
    install_pool(&fx.state, vec![(1, shared, true)]).await;
    (fx, client)
}

fn wanted(client: &FinishedPack) -> Vec<bool> {
    let files = client.files.lock().unwrap();
    files.iter().map(|f| f.wanted).collect()
}

/// Every file is on disk and finished, as in a client that cannot hold
/// the download, but which are the series' is not settled.
#[tokio::test]
async fn a_pack_is_imported_only_once_it_is_narrowed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = owed_pack("owedpack").await;

    *client.refuses.lock().unwrap() = true;
    post_processing::run_once(&fx.state).await;
    assert_eq!(landed(&fx), Vec::<String>::new());
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");

    *client.refuses.lock().unwrap() = false;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let season = fx.media_root.path().join("Show Title").join("Season 01");
    let bodies: Vec<String> = landed(&fx)
        .iter()
        .map(|name| std::fs::read_to_string(season.join(name)).unwrap())
        .collect();
    assert_eq!(bodies, FILES[1..], "the second arc only");
}

#[tokio::test]
async fn a_pass_narrows_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = owed_pack("owedoff").await;
    sqlx::query("UPDATE config SET post_processing_enabled = 0 WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(wanted(&client), [false, true, true]);
    assert!(!grabbed_torrents::is_narrowing_owed(&fx.db, fx.grab_id).await);
}

/// The client still has the first arc wanted, for the grab before this
/// one. Its episode 1 is no episode of the second arc.
#[tokio::test]
async fn another_grabs_file_in_the_same_download_is_not_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _client) = owed_pack("sharedpack").await;
    grabbed_torrents::set_narrowing_owed(&fx.db, fx.grab_id, false)
        .await
        .unwrap();
    grabbed_torrents::set_own_files(&fx.db, fx.grab_id, Some(&[1, 2]))
        .await
        .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let season = fx.media_root.path().join("Show Title").join("Season 01");
    let bodies: Vec<String> = landed(&fx)
        .iter()
        .map(|name| std::fs::read_to_string(season.join(name)).unwrap())
        .collect();
    assert_eq!(bodies, FILES[1..], "the second arc only");
}

/// The file picker opened again on the series' own download, whose grab
/// recorded its own files. What the person confirms is imported with it.
/// What an abandoned picker had ticked is not: it opens with every file
/// ticked, the other arc's too.
#[tokio::test]
async fn only_a_confirmed_pick_joins_the_grabs_own_files() {
    const HASH: &str = "807a6cfa00112233445566778899aabbccddee01";
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (all, own) = (&[0, 1, 2][..], &[1, 2][..]);
    for (confirmed, ticked, lands) in [(true, own, &FILES[1..]), (false, all, &FILES[1..2])] {
        let (fx, _client) = owed_pack(HASH).await;
        grabbed_torrents::set_narrowing_owed(&fx.db, fx.grab_id, false)
            .await
            .unwrap();
        grabbed_torrents::set_own_files(&fx.db, fx.grab_id, Some(&[1]))
            .await
            .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET episode_numbers = '[1]' WHERE id = ?")
            .bind(fx.grab_id)
            .execute(&fx.db)
            .await
            .unwrap();
        let release = serde_json::json!({"title": "Show Title Collection", "is_batch": true});
        pending_grabs::create(
            &fx.db,
            "preview",
            HASH,
            "transmission",
            None,
            Some(fx.series_id),
            &release.to_string(),
            false,
            None,
        )
        .await
        .unwrap();
        let list = FILES.map(|name| serde_json::json!({"name": name, "size": 1}));
        let list = serde_json::Value::from(list.to_vec()).to_string();
        pending_grabs::set_file_list(&fx.db, "preview", &list)
            .await
            .unwrap();

        if confirmed {
            let form = serde_json::json!({"preview_id": "preview", "wanted_indices": ticked});
            let _ = crate::handlers::grab::grab_confirm(
                axum::extract::State(fx.state.clone()),
                axum::Json(serde_json::from_value(form).unwrap()),
            )
            .await
            .unwrap();
        } else {
            let ticked = serde_json::to_string(ticked).unwrap();
            pending_grabs::set_wanted_indices(&fx.db, "preview", &ticked)
                .await
                .unwrap();
            sqlx::query("UPDATE pending_grabs SET heartbeat_at = 0")
                .execute(&fx.db)
                .await
                .unwrap();
            assert_eq!(
                crate::services::grab_sweep::sweep_once(&fx.state).await,
                Ok(1)
            );
        }
        post_processing::run_once(&fx.state).await;

        let season = fx.media_root.path().join("Show Title").join("Season 01");
        let bodies: Vec<String> = landed(&fx)
            .iter()
            .map(|name| std::fs::read_to_string(season.join(name)).unwrap())
            .collect();
        assert_eq!(bodies, lands, "confirmed: {confirmed}");
    }
}
