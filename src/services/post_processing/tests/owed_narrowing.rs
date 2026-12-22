//! A pack still to be narrowed to its series' files: not imported before
//! that, and narrowed by a pass even with post-processing off.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{cache_detail, done_file, grab_state, landed, seeding};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture};
use crate::models::{grabbed_torrents, metadata_cache};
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
