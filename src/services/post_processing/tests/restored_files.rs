//! A file back from the recycle bin is the release it was, whatever else
//! was in the library under its name since.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum_htmx::HxRequest;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{ScriptedClient, cache_detail, grab_state, seeding};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture};
use crate::handlers::library::crud::reclassify_on_disk_episode;
use crate::handlers::library::episodes::delete_episode_file;
use crate::handlers::library::recycle::restore;
use crate::models::episode_tags::{self, EpisodeQualityTag};
use crate::models::{grabbed_torrents, metadata_cache};
use crate::services::download_client::DownloadClient;
use crate::services::post_processing::{self, ReleaseNames};
use crate::services::recycle::{self, MANIFEST_FILE, RecycleEntry};

struct Release {
    hash: &'static str,
    title: &'static str,
    episodes: &'static [i32],
    files: &'static [&'static str],
    /// What episode 1's file holds. The two releases' differ in size.
    body: &'static str,
}

const WEB_EPISODE: Release = Release {
    hash: "webepisode",
    title: "[ASW] Hana wa Saku, Shura no Gotoku - 01 [1080p HEVC x265 10Bit][AAC]",
    episodes: &[1],
    files: &["[ASW] Hana wa Saku, Shura no Gotoku - 01 [1080p HEVC x265 10Bit][AAC].mkv"],
    body: "the web release's episode",
};

const WEB_BATCH: Release = Release {
    hash: "webbatch",
    title: "[Group] Flower and Asura (01-02) [WEB-DL 1080p]",
    episodes: &[1, 2],
    files: &[
        "[Group] Flower and Asura - 01 [WEB-DL 1080p].mkv",
        "[Group] Flower and Asura - 02 [WEB-DL 1080p].mkv",
    ],
    body: "the web release's episode",
};

const BLURAY: Release = Release {
    hash: "bluraybatch",
    title: "[Trix] Flower and Asura S01 (Batch) [BDRip 1080p AV1 Opus] (Multi Subs, VOSTFR)",
    episodes: &[1, 2],
    files: &[
        "[Trix] Flower and Asura S01E01 [BD 1080p AV1 Opus] (Multi Subs).mkv",
        "[Trix] Flower and Asura S01E02 [BD 1080p AV1 Opus] (Multi Subs).mkv",
    ],
    body: "the bluray's",
};

struct Library {
    fx: ImportFixture,
    bin: tempfile::TempDir,
}

impl Library {
    /// Episode 1 came as `web`, was replaced by the BluRay's, and the
    /// BluRay's file was deleted. Both are in the bin, under one name.
    async fn with_both_in_the_bin(web: &Release) -> Self {
        let library = Self::with_bluray_over(web).await;
        library.delete().await;
        library
    }

    async fn with_bluray_over(web: &Release) -> Self {
        // Nothing here may ask a live provider, and background work can
        // outlive the test.
        for base in [
            "RYOKAN_ANILIST_API_BASE",
            "JIKAN_API_BASE",
            "RYOKAN_KITSU_API_BASE",
        ] {
            unsafe { std::env::set_var(base, "http://127.0.0.1:9") };
        }
        let batch = web.episodes.len() > 1;
        let fx = seed_import_fixture(web.hash, web.title, web.episodes, batch, web.files).await;
        let bin = tempfile::tempdir().unwrap();
        sqlx::query("UPDATE config SET recycle_bin_path = ? WHERE id = 1")
            .bind(bin.path().to_str().unwrap())
            .execute(&fx.db)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE series SET title = 'Flower and Asura', title_english = 'Flower and Asura', \
             title_romaji = 'Hana wa Saku, Shura no Gotoku', format = 'TV', episodes = 12, \
             status = 'FINISHED', season_year = 2025, end_year = 2025",
        )
        .execute(&fx.db)
        .await
        .unwrap();
        cache_detail(&fx, 12).await;
        let mut detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
            .await
            .unwrap()
            .unwrap()
            .detail;
        detail.title_english = "Flower and Asura".into();
        detail.title_romaji = "Hana wa Saku, Shura no Gotoku".into();
        (detail.season_year, detail.end_year) = (Some(2025), Some(2025));
        metadata_cache::upsert(&fx.db, fx.series_id, 1, None, &detail)
            .await
            .unwrap();
        let library = Self { fx, bin };

        library.fx.seed_grab_tags(web.title, web.episodes).await;
        library.import(web, library.fx.grab_id).await;
        let tag = library.tag().await;
        assert_eq!(
            [&tag.quality_tag, &tag.release_title],
            ["WEB-1080p", web.title]
        );

        // Files of a pack picked by hand write no row for an episode with a
        // file on disk.
        let db = &library.fx.db;
        let grab = grabbed_torrents::record_grab(
            db,
            BLURAY.hash,
            BLURAY.title,
            library.fx.series_id,
            BLURAY.episodes,
            true,
        )
        .await
        .unwrap()
        .unwrap();
        grabbed_torrents::set_download_client(db, grab, Some(1))
            .await
            .unwrap();
        library.import(&BLURAY, grab).await;
        library.holds(&BLURAY).await;
        library
    }

    async fn import(&self, release: &Release, grab_id: i64) {
        let fx = &self.fx;
        std::fs::create_dir_all(&fx.source_dir).unwrap();
        let sized: Vec<(&str, i64)> = release
            .files
            .iter()
            .map(|name| {
                std::fs::write(fx.source_dir.join(name), release.body).unwrap();
                (*name, release.body.len() as i64)
            })
            .collect();
        let items = vec![seeding(release.hash, &fx.source_dir)];
        let client = ScriptedClient::new(items).with_sized_files(release.hash, &sized);
        let client = Arc::new(client) as Arc<dyn DownloadClient>;
        install_pool(&fx.state, vec![(1, client, true)]).await;
        post_processing::run_once(&fx.state).await;
        let log: Vec<(String, String)> =
            sqlx::query_as("SELECT message, detail FROM logs ORDER BY id DESC LIMIT 5")
                .fetch_all(&fx.db)
                .await
                .unwrap();
        assert_eq!(
            grab_state(fx, grab_id).await,
            "imported",
            "{}: {log:?}",
            release.title
        );
        assert_eq!(self.on_disk(), release.body);
    }

    fn file(&self) -> std::path::PathBuf {
        let season = self.fx.media_root.path().join("Show Title/Season 01");
        season.join("Flower and Asura - S01E01.mkv")
    }

    fn on_disk(&self) -> String {
        std::fs::read_to_string(self.file()).unwrap()
    }

    async fn delete(&self) {
        let state = State(self.fx.state.clone());
        let deleted = delete_episode_file(state, HxRequest(false), Path((1, 1))).await;
        assert_eq!(deleted.status(), StatusCode::OK);
        assert!(!self.file().exists());
    }

    /// The bin's entry for episode 1 of `release`.
    async fn entry(&self, release: &Release) -> RecycleEntry {
        let name = self.file().file_name().unwrap().to_owned();
        recycle::list_entries(self.bin.path().to_str().unwrap())
            .await
            .unwrap()
            .into_iter()
            .find(|e| std::fs::read_to_string(e.dir.join(&name)).is_ok_and(|b| b == release.body))
            .unwrap()
    }

    async fn restore(&self, release: &Release) {
        let id = self.entry(release).await.entry_id;
        let restored = restore(State(self.fx.state.clone()), Path(id)).await;
        assert_eq!(restored.status(), StatusCode::OK);
        assert_eq!(self.on_disk(), release.body);
    }

    async fn tag(&self) -> EpisodeQualityTag {
        episode_tags::get_for_series(&self.fx.db, self.fx.series_id)
            .await
            .unwrap()
            .remove(&1)
            .unwrap()
    }

    /// Episode 1 is tagged as `release`'s file, and stays so through the
    /// library classify and Reclassify.
    async fn holds(&self, release: &Release) {
        let quality = if release.title == BLURAY.title {
            "BD-1080p"
        } else {
            "WEB-1080p"
        };
        for after in ["at once", "library classify", "Reclassify"] {
            match after {
                "library classify" => {
                    post_processing::scan_library_for_unclassified(&self.fx.state).await;
                }
                "Reclassify" => {
                    reclassify_on_disk_episode(&self.fx.state, self.fx.series_id, 1)
                        .await
                        .unwrap();
                }
                _ => {}
            }
            let tag = self.tag().await;
            assert_eq!(
                [&tag.quality_tag, &tag.release_title, &tag.state],
                [quality, release.title, "completed"],
                "{after}"
            );
        }
    }

    /// How many rows of episode 1's history say their file is in the library.
    async fn rows_of_files_on_disk(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM episode_grab_history \
             WHERE episode_number = 1 AND state = 'completed'",
        )
        .fetch_one(&self.fx.db)
        .await
        .unwrap()
    }
}

/// Either one can come back, and then the other. A batch's history row has
/// the pack's size, so nothing but the bin knows which file is which.
#[tokio::test]
async fn a_restored_file_is_tagged_as_the_release_it_was() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for web in [WEB_EPISODE, WEB_BATCH] {
        let library = Library::with_both_in_the_bin(&web).await;
        library.restore(&web).await;
        library.holds(&web).await;
        assert_eq!(library.rows_of_files_on_disk().await, 1);

        library.delete().await;
        library.restore(&BLURAY).await;
        library.holds(&BLURAY).await;
        assert_eq!(library.rows_of_files_on_disk().await, 1);
    }
}

/// The pin is on the quality. The release is the file's.
#[tokio::test]
async fn a_restored_file_keeps_the_tag_a_person_set() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let library = Library::with_bluray_over(&WEB_BATCH).await;
    let (db, id) = (&library.fx.db, library.fx.series_id);
    let pin = async |source: &str, resolution: &str| {
        episode_tags::set_manual_override(db, id, 1, source, resolution, false, false, "")
            .await
            .unwrap();
    };
    pin("DVD", "480p").await;
    let by_hand = library.tag().await.quality_tag;

    library.delete().await;
    library.restore(&WEB_BATCH).await;

    let tag = library.tag().await;
    assert!(tag.manual_override);
    assert_eq!(
        [&tag.quality_tag, &tag.release_title, &tag.state],
        [&by_hand, WEB_BATCH.title, "completed"]
    );
    // The quality was picked for the other release's file.
    assert_eq!(tag.release_group, "");
    pin("", "").await;
    library.holds(&WEB_BATCH).await;
}

/// An entry an older version made doesn't say what release the file was. A
/// single download's file is still known by its size.
#[tokio::test]
async fn a_file_from_an_older_versions_bin_is_known_by_its_size() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let library = Library::with_both_in_the_bin(&WEB_EPISODE).await;
    let manifest = library.entry(&WEB_EPISODE).await.dir.join(MANIFEST_FILE);
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    let release = json.as_object_mut().unwrap().remove("release");
    assert_eq!(release, Some(WEB_EPISODE.title.into()));
    std::fs::write(&manifest, json.to_string()).unwrap();

    library.restore(&WEB_EPISODE).await;
    library.holds(&WEB_EPISODE).await;
}

/// Another episode's file can have the name of an import that is gone. Back
/// from the bin it is that import's no more than before, or the next import
/// would take it for its old file.
#[tokio::test]
async fn a_restored_namesake_of_an_import_that_is_gone_stays_another_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let library = Library::with_both_in_the_bin(&WEB_BATCH).await;
    let namesake = library.file().with_extension("mp4");
    std::fs::write(&namesake, "another episode").unwrap();
    library.delete().await;
    assert!(!namesake.exists());

    let name = namesake.file_name().unwrap();
    let entry = recycle::list_entries(library.bin.path().to_str().unwrap())
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.dir.join(name).exists())
        .unwrap();
    assert_eq!(entry.manifest.release, None);
    let restored = restore(State(library.fx.state.clone()), Path(entry.entry_id)).await;
    assert_eq!(restored.status(), StatusCode::OK);
    assert!(namesake.exists());
    let names = ReleaseNames::load(&library.fx.db, library.fx.series_id).await;
    let path = format!("Season 01/{}", name.to_str().unwrap());
    assert!(!names.is_the_import(&path, 1));
}

/// A commentary that came in as the episode and is back beside it. The rows
/// stay the episode's, or the next import would take the commentary for its
/// old file.
#[tokio::test]
async fn a_restored_commentary_leaves_the_episode_its_row() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    const COPY: &str = "Flower and Asura - S01E01 [Commentary].mkv";
    let library = Library::with_bluray_over(&WEB_BATCH).await;
    library.delete().await;
    let copy = library.file().with_file_name(COPY);
    std::fs::write(&copy, "the commentary").unwrap();
    let (db, id) = (&library.fx.db, library.fx.series_id);
    sqlx::query(
        "INSERT INTO episode_grab_history \
         (series_id, episode_number, quality_tag, release_title, release_group, file_name, \
          size_bytes, state) \
         VALUES (?, 1, 'WEB-1080p', ?, 'ASW', ?, 14, 'completed')",
    )
    .bind(id)
    .bind(WEB_EPISODE.title)
    .bind(COPY)
    .execute(db)
    .await
    .unwrap();
    library.delete().await;
    assert!(!copy.exists());
    library.restore(&BLURAY).await;

    let entry = recycle::list_entries(library.bin.path().to_str().unwrap())
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.dir.join(COPY).exists())
        .unwrap();
    assert_eq!(entry.manifest.release.as_deref(), Some(WEB_EPISODE.title));
    let restored = restore(State(library.fx.state.clone()), Path(entry.entry_id)).await;
    assert_eq!(restored.status(), StatusCode::OK);

    assert!(copy.exists());
    library.holds(&BLURAY).await;
    assert_eq!(library.rows_of_files_on_disk().await, 1);
    let names = ReleaseNames::load(db, id).await;
    assert!(!names.is_the_import(&format!("Season 01/{COPY}"), 1));
}
