//! What the RSS sync (`services::rss::sync_once`) takes and leaves, driven
//! through a real direct feed and a recording download client: monitoring,
//! what is already downloading, the blocklist, and the search's own
//! eligibility rules. Each test is one finding of the 2026-12 bug hunt,
//! with the titles it was found on.
//!
//! The feed URL is a table row, so there is no env var to coordinate.
//! Nyaa's own feed is off in the seeded config.

use async_trait::async_trait;
use ryokan::models::direct_rss_feeds::{self, DirectRssFeedForm};
use ryokan::models::{config, rss};
use ryokan::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
};
use ryokan::services::rss::{SyncSummary, sync_once};
use ryokan::test_support::{build_test_app_state, in_memory_pool, seed_series};
use std::sync::{Arc, Mutex};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `sync_once` takes the process-wide `RSS_SYNC_LOCK` with `try_lock`.
/// Tests sharing a process (plain `cargo test`) hold this while they
/// sync.
static SYNC_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A client that records its adds. `refuse` holds URLs it answers with
/// an error, `queue` what `list_scoped` returns.
struct RecordingClient {
    protocol: &'static str,
    add_calls: Mutex<Vec<(String, String)>>,
    refuse: Mutex<Vec<String>>,
    queue: Mutex<Vec<DownloadItem>>,
}

impl RecordingClient {
    fn new(protocol: &'static str) -> Arc<Self> {
        Arc::new(Self {
            protocol,
            add_calls: Mutex::new(Vec::new()),
            refuse: Mutex::new(Vec::new()),
            queue: Mutex::new(Vec::new()),
        })
    }

    /// The hash of every add, in order (the URL where the add had none).
    fn added(&self) -> Vec<String> {
        self.add_calls
            .lock()
            .unwrap()
            .iter()
            .map(|(url, hash)| {
                if hash.is_empty() {
                    url.clone()
                } else {
                    hash.clone()
                }
            })
            .collect()
    }
}

#[async_trait]
impl DownloadClient for RecordingClient {
    async fn test(&self) -> Result<String, String> {
        Ok("mock".into())
    }
    async fn add_torrent(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        if self.refuse.lock().unwrap().iter().any(|u| u == url) {
            return Err("the client refused this release".to_string());
        }
        self.add_calls
            .lock()
            .unwrap()
            .push((url.to_string(), info_hash.to_string()));
        Ok(AddOutcome::Added)
    }
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        info_hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        let outcome = self.add_torrent(url, info_hash).await?;
        let id = if self.protocol == "usenet" {
            format!("SABnzbd_nzo_{}", self.add_calls.lock().unwrap().len())
        } else {
            info_hash.to_string()
        };
        Ok((outcome, id))
    }
    async fn add_torrent_with_file_filter(
        &self,
        _url: &str,
        _hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        Ok(SelectiveOutcome::FullDownload)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(self.queue.lock().unwrap().clone())
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(vec![])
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
        _files: &[usize],
        _wanted: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
    fn protocol(&self) -> &'static str {
        self.protocol
    }
}

/// A 40-character info hash made of one hex digit pair, so a test reads
/// `hash(0x1a)` and the assertion shows which item it was.
fn hash(n: u8) -> String {
    format!("{n:02x}").repeat(20)
}

/// A feed item the way Nyaa's feed writes one: a magnet and its hash.
fn item(title: &str, info_hash: &str) -> String {
    format!(
        "<item><title>{title}</title><link>https://feed.example/view/{info_hash}</link>\
         <guid>guid-{info_hash}</guid>\
         <nyaa:magneturi>magnet:?xt=urn:btih:{info_hash}</nyaa:magneturi>\
         <nyaa:infohash>{info_hash}</nyaa:infohash></item>"
    )
}

fn feed(items: &[String]) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <rss version=\"2.0\" xmlns:nyaa=\"https://nyaa.si/xmlns/nyaa\"><channel>{}</channel></rss>",
        items.join("")
    )
}

/// One library, one direct feed, one torrent client.
struct Rig {
    db: sqlx::SqlitePool,
    state: ryokan::AppState,
    client: Arc<RecordingClient>,
    mock: MockServer,
    /// The direct feed's row, for a test that pins it to a client.
    feed_id: i64,
}

impl Rig {
    async fn new() -> Self {
        Self::with_config(config::Config {
            rss_enabled: false,
            ..Default::default()
        })
        .await
    }

    async fn with_config(cfg: config::Config) -> Self {
        let mock = MockServer::start().await;
        let db = in_memory_pool().await;
        config::save_config(&db, &cfg).await.expect("seed config");
        let feed_id = direct_rss_feeds::insert(
            &db,
            DirectRssFeedForm {
                name: "TestFeed",
                url: &format!("{}/feed", mock.uri()),
                enabled: true,
                download_client_id: None,
                request_timeout_secs: None,
            },
        )
        .await
        .unwrap();
        let client = RecordingClient::new("torrent");
        let state =
            build_test_app_state(db.clone(), Some(client.clone() as Arc<dyn DownloadClient>));
        Self {
            db,
            state,
            client,
            mock,
            feed_id,
        }
    }

    /// Replace what the feed serves.
    async fn serve(&self, items: &[String]) {
        self.mock.reset().await;
        Mock::given(method("GET"))
            .and(path("/feed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(feed(items))
                    .insert_header("content-type", "application/rss+xml"),
            )
            .mount(&self.mock)
            .await;
    }

    async fn sync(&self) -> SyncSummary {
        let _serial = SYNC_SERIAL.lock().await;
        sync_once(&self.state, "manual").await.expect("sync runs")
    }

    /// A series with `episodes` episodes, every one monitored.
    async fn series(&self, anilist_id: i64, title: &str, episodes: i32, status: &str) -> i64 {
        let id = seed_series(&self.db, anilist_id, title).await;
        sqlx::query(
            "UPDATE series SET episodes = ?, status = ?, monitor_mode = 'all', \
             monitor_mode_manual_override = 1 WHERE id = ?",
        )
        .bind(episodes)
        .bind(status)
        .bind(id)
        .execute(&self.db)
        .await
        .unwrap();
        id
    }

    /// Every decision the sync logged, as `title: decision: reason`.
    async fn decisions(&self) -> Vec<String> {
        rss::recent_decisions(&self.db, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|d| format!("{}: {}: {}", d.title, d.decision, d.reason))
            .collect()
    }
}

// ── Monitoring ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_series_with_nothing_monitored_takes_no_episode_and_no_pack() {
    // Instance 30: a finished series set to None had its single episode
    // refused and its 01-12 pack sent to the client.
    let rig = Rig::new().await;
    let id = rig
        .series(9201, "Yoru no Kurage wa Oyogenai", 12, "FINISHED")
        .await;
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
        .bind(id)
        .execute(&rig.db)
        .await
        .unwrap();
    rig.serve(&[
        item(
            "[SubsPlease] Yoru no Kurage wa Oyogenai - 01-12 (1080p) [Batch]",
            &hash(0x01),
        ),
        item(
            "[SubsPlease] Yoru no Kurage wa Oyogenai - 01 (1080p).mkv",
            &hash(0x02),
        ),
        item(
            "[Judas] Yoru no Kurage wa Oyogenai (Season 1) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
            &hash(0x03),
        ),
    ])
    .await;

    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn the_same_series_monitored_takes_a_release() {
    // The control for the test above.
    let rig = Rig::new().await;
    rig.series(9202, "Yoru no Kurage wa Oyogenai", 12, "FINISHED")
        .await;
    rig.serve(&[item(
        "[SubsPlease] Yoru no Kurage wa Oyogenai - 01-12 (1080p) [Batch]",
        &hash(0x01),
    )])
    .await;

    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x01)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

// ── What is already downloading ──────────────────────────────────────

/// One episode's grab, set to `state` after the sync that made it (and
/// flagged a misgrab when `misgrab`), then another group's release of
/// the same episode in the next sync.
async fn second_release_after(state: &str, misgrab: bool) -> (Rig, SyncSummary) {
    let rig = Rig::new().await;
    rig.series(9210, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    rig.serve(&[item(
        "[BHT] Yoru no Kurage wa Oyogenai - 05 (1080p)",
        &hash(0x05),
    )])
    .await;
    assert_eq!(rig.sync().await.grabbed, 1, "{:#?}", rig.decisions().await);
    sqlx::query("UPDATE grabbed_torrents SET state = ?, verification = ? WHERE hash = ?")
        .bind(state)
        .bind(misgrab.then_some("misgrab"))
        .bind(hash(0x05))
        .execute(&rig.db)
        .await
        .unwrap();
    rig.serve(&[item(
        "[BHZ] Yoru no Kurage wa Oyogenai - 05 (1080p)",
        &hash(0x06),
    )])
    .await;
    let summary = rig.sync().await;
    (rig, summary)
}

#[tokio::test]
async fn a_grab_still_downloading_keeps_another_release_of_its_episode_out() {
    let (rig, summary) = second_release_after("pending", false).await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x05)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_removed_grab_does_not_block_another_release_of_its_episode() {
    // Instance 04: the first grab went to `removed`, the episode was
    // missing and nothing was downloading it, and every other release
    // was refused "already queued or was grabbed earlier" for 30 days.
    let (rig, summary) = second_release_after("removed", false).await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x05), hash(0x06)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_failed_grab_does_not_block_another_release_of_its_episode() {
    let (rig, summary) = second_release_after("failed", false).await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x05), hash(0x06)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_flagged_misgrab_does_not_block_another_release_of_its_episode() {
    let (rig, summary) = second_release_after("pending", true).await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x05), hash(0x06)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn an_earlier_grab_does_not_block_an_upgrade_of_its_file() {
    // Instance 30: episode 11 was first grabbed by RSS as a 720p WEB-DL
    // and imported. A 1080p BD from another group passed the upgrade
    // check and was refused as "already queued or was grabbed earlier".
    let media_root = tempfile::tempdir().unwrap();
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        media_root: media_root.path().to_string_lossy().into_owned(),
        cutoff_source: "bluray".into(),
        cutoff_resolution: "1080".into(),
        ..Default::default()
    })
    .await;
    rig.series(9211, "DEATH NOTE", 37, "FINISHED").await;
    let web = "[SubsPlease] DEATH NOTE - 11 (WEB-DL 720p).mkv";
    rig.serve(&[item(web, &hash(0x11))]).await;
    assert_eq!(rig.sync().await.grabbed, 1, "{:#?}", rig.decisions().await);

    // The download finished and was imported; its torrent still seeds.
    let folder = media_root.path().join("DEATH NOTE");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("DEATH NOTE - S01E11.mkv"), b"x").unwrap();
    sqlx::query("UPDATE grabbed_torrents SET state = 'imported'")
        .execute(&rig.db)
        .await
        .unwrap();
    sqlx::query("UPDATE episode_quality_tags SET state = 'completed'")
        .execute(&rig.db)
        .await
        .unwrap();
    rig.client.queue.lock().unwrap().push(DownloadItem {
        hash: hash(0x11),
        name: web.to_string(),
        size: 1,
        progress: 1.0,
        dlspeed: 0,
        state: "stalledUP".to_string(),
        category: "anime".to_string(),
        eta: 0,
        save_path: String::new(),
        content_path: String::new(),
        state_kind: Default::default(),
        seeding_done: false,
    });

    rig.serve(&[item("[Judas] DEATH NOTE - 11 (BD 1080p).mkv", &hash(0x12))])
        .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x11), hash(0x12)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    // And a release that is no upgrade is still refused, by the file.
    rig.serve(&[item(
        "[Other] DEATH NOTE - 11 (WEB-DL 720p).mkv",
        &hash(0x13),
    )])
    .await;
    sqlx::query("UPDATE grabbed_torrents SET state = 'imported'")
        .execute(&rig.db)
        .await
        .unwrap();
    rig.sync().await;
    assert_eq!(rig.client.added().len(), 2, "{:#?}", rig.decisions().await);
}

#[tokio::test]
async fn a_torrent_ryokan_has_no_grab_for_still_counts_as_queued() {
    // Something added to Ryokan's category by hand: no grab row says
    // what became of it, so it is taken to be downloading.
    let rig = Rig::new().await;
    rig.series(9212, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    rig.client.queue.lock().unwrap().push(DownloadItem {
        hash: hash(0x21),
        name: "[BHT] Yoru no Kurage wa Oyogenai - 05 (1080p)".to_string(),
        size: 1,
        progress: 0.5,
        dlspeed: 0,
        state: "downloading".to_string(),
        category: "anime".to_string(),
        eta: 0,
        save_path: String::new(),
        content_path: String::new(),
        state_kind: Default::default(),
        seeding_done: false,
    });
    rig.serve(&[item(
        "[BHZ] Yoru no Kurage wa Oyogenai - 05 (1080p)",
        &hash(0x22),
    )])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_v1_is_not_taken_while_its_v2_is_queued() {
    // Instance 30: `10v2` was queued, and the next sync queued the
    // same title without the v2 as well.
    let rig = Rig::new().await;
    rig.series(9213, "DEATH NOTE", 37, "FINISHED").await;
    rig.serve(&[item(
        "[SubsPlease] DEATH NOTE - 10v2 (WEB-DL 1080p).mkv",
        &hash(0x31),
    )])
    .await;
    assert_eq!(rig.sync().await.grabbed, 1, "{:#?}", rig.decisions().await);
    rig.serve(&[item(
        "[SubsPlease] DEATH NOTE - 10 (WEB-DL 1080p).mkv",
        &hash(0x32),
    )])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x31)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn two_episodes_are_taken_once_not_as_singles_and_the_file_holding_both() {
    // Instance 30: one sync sent three downloads for two episodes.
    let rig = Rig::new().await;
    rig.series(9214, "DEATH NOTE", 37, "FINISHED").await;
    rig.serve(&[
        item("[Quality] DEATH NOTE - 20 (WEB-DL 1080p).mkv", &hash(0x41)),
        item("[Quality] DEATH NOTE - 21 (WEB-DL 1080p).mkv", &hash(0x42)),
        item(
            "[Quality] DEATH NOTE - 20-21 (WEB-DL 1080p).mkv",
            &hash(0x43),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x41), hash(0x42)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn singles_are_not_taken_while_the_file_holding_them_is_queued() {
    let rig = Rig::new().await;
    rig.series(9215, "DEATH NOTE", 37, "FINISHED").await;
    rig.serve(&[item(
        "[Quality] DEATH NOTE - 20-21 (WEB-DL 1080p).mkv",
        &hash(0x43),
    )])
    .await;
    assert_eq!(rig.sync().await.grabbed, 1, "{:#?}", rig.decisions().await);
    rig.serve(&[
        item("[Quality] DEATH NOTE - 20 (WEB-DL 1080p).mkv", &hash(0x41)),
        item("[Quality] DEATH NOTE - 21 (WEB-DL 1080p).mkv", &hash(0x42)),
        // Episode 22 is in no queued release.
        item("[Quality] DEATH NOTE - 22 (WEB-DL 1080p).mkv", &hash(0x44)),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x43), hash(0x44)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_pack_with_no_range_is_taken_once_for_its_series_and_not_for_another() {
    // Instance 04: a second group's `(Batch)` was grabbed on the next
    // sync while the first downloaded, and two series' such packs
    // shared one slot, so only one was grabbed.
    let rig = Rig::new().await;
    rig.series(9216, "Tengen Toppa Gurren Lagann", 27, "FINISHED")
        .await;
    rig.series(9217, "Bakemonogatari", 15, "FINISHED").await;
    rig.serve(&[
        item(
            "[BHA] Tengen Toppa Gurren Lagann (Batch) [BD 1080p]",
            &hash(0x51),
        ),
        item("[BHA] Bakemonogatari (Batch) [BD 1080p]", &hash(0x52)),
    ])
    .await;
    let summary = rig.sync().await;
    let mut added = rig.client.added();
    added.sort();
    assert_eq!(
        added,
        vec![hash(0x51), hash(0x52)],
        "each series takes its own pack: {summary:?}\n{:#?}",
        rig.decisions().await
    );
    rig.serve(&[
        item(
            "[BHB] Tengen Toppa Gurren Lagann (Batch) [BDRip 1080p]",
            &hash(0x53),
        ),
        // A single episode of the series whose pack is downloading.
        item("[BHB] Bakemonogatari - 03 [BD 1080p]", &hash(0x54)),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added().len(),
        2,
        "nothing more while the packs download: {summary:?}\n{:#?}",
        rig.decisions().await
    );
}

// ── The blocklist and the client ─────────────────────────────────────

#[tokio::test]
async fn a_blocklisted_release_leaves_its_episode_to_the_next_candidate() {
    // Instance 04: BHX (blocklisted) won the episode on score at every
    // sync and BHY was refused for its lower score, so nothing came.
    let rig = Rig::new().await;
    let id = rig
        .series(9220, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let failed = ryokan::test_support::seed_grabbed_torrent(
        &rig.db,
        id,
        &hash(0x61),
        "[BHX] Yoru no Kurage wa Oyogenai - 07 (1080p)",
        &[7],
    )
    .await;
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'failed', failure_reason = 'import_failed' WHERE id = ?",
    )
    .bind(failed)
    .execute(&rig.db)
    .await
    .unwrap();
    rig.serve(&[
        item("[BHX] Yoru no Kurage wa Oyogenai - 07 (1080p)", &hash(0x61)),
        item("[BHY] Yoru no Kurage wa Oyogenai - 07 (720p)", &hash(0x62)),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x62)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_release_the_client_refuses_leaves_its_episode_to_the_next_candidate() {
    let rig = Rig::new().await;
    rig.series(9221, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    rig.client
        .refuse
        .lock()
        .unwrap()
        .push(format!("magnet:?xt=urn:btih:{}", hash(0x63)));
    rig.serve(&[
        item("[BHX] Yoru no Kurage wa Oyogenai - 08 (1080p)", &hash(0x63)),
        item("[BHY] Yoru no Kurage wa Oyogenai - 08 (720p)", &hash(0x64)),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x64)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    // With both grabbable the better one alone is taken.
    rig.serve(&[
        item("[BHX] Yoru no Kurage wa Oyogenai - 09 (1080p)", &hash(0x65)),
        item("[BHY] Yoru no Kurage wa Oyogenai - 09 (720p)", &hash(0x66)),
    ])
    .await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x64), hash(0x65)],
        "{:#?}",
        rig.decisions().await
    );
}

// ── The search's eligibility rules ───────────────────────────────────

#[tokio::test]
async fn bd_only_keeps_a_web_release_of_a_finished_series_out() {
    // Instance 30: the automatic search refused this WEB-DL under BD
    // only, and RSS queued it at once.
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        finished_series_quality: "bd_only".into(),
        ..Default::default()
    })
    .await;
    rig.series(9230, "DEATH NOTE", 37, "FINISHED").await;
    rig.serve(&[
        item(
            "[SubsPlease] DEATH NOTE - 15 (WEB-DL 1080p).mkv",
            &hash(0x71),
        ),
        item("[Judas] DEATH NOTE - 16 (BD 1080p).mkv", &hash(0x72)),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x72)],
        "the BD release alone: {summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn bd_only_leaves_an_airing_series_alone() {
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        finished_series_quality: "bd_only".into(),
        ..Default::default()
    })
    .await;
    rig.series(9231, "DEATH NOTE", 37, "RELEASING").await;
    rig.serve(&[item(
        "[SubsPlease] DEATH NOTE - 15 (WEB-DL 1080p).mkv",
        &hash(0x71),
    )])
    .await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x71)],
        "{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_release_under_the_custom_format_minimum_is_not_taken() {
    // Instance 30: a release with a Custom Format total of 500 was
    // queued under a minimum of 600. No Custom Format here, so the
    // total is 0.
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        custom_format_minimum_score: 600,
        ..Default::default()
    })
    .await;
    rig.series(9232, "DEATH NOTE", 37, "FINISHED").await;
    rig.serve(&[item(
        "[SubsPlease] DEATH NOTE - 16 (WEB-DL 1080p).mkv",
        &hash(0x73),
    )])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    // At or over the minimum it is taken.
    let mut cfg = config::get_config(&rig.db).await.unwrap().unwrap();
    cfg.custom_format_minimum_score = 0;
    config::save_config(&rig.db, &cfg).await.unwrap();
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x73)],
        "{:#?}",
        rig.decisions().await
    );
}

// ── Hashes and Usenet ────────────────────────────────────────────────

/// A feed item whose only download is `url` (no hash, no magnet).
fn link_item(title: &str, url: &str) -> String {
    format!("<item><title>{title}</title><link>{url}</link><guid>{url}</guid></item>")
}

#[tokio::test]
async fn a_torrent_link_with_no_hash_gets_its_hash_from_the_file() {
    // Instance 04: the grab was recorded with no hash, could only be
    // found in the client by name, and was marked removed a minute
    // later while it downloaded. The autobrr receiver reads the hash
    // out of the .torrent for this; RSS did not.
    let rig = Rig::new().await;
    rig.series(9240, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let torrent =
        b"d8:announce9:http://t/4:infod6:lengthi5e4:name5:a.mkv12:piece lengthi16384e6:pieces0:ee";
    let expected = ryokan::services::torrent_file::torrent_info_hash(torrent).expect("a torrent");
    let url = format!("{}/t/jelly05.torrent", rig.mock.uri());
    rig.serve(&[link_item(
        "[BHT] Yoru no Kurage wa Oyogenai - 05 (1080p)",
        &url,
    )])
    .await;
    Mock::given(method("GET"))
        .and(path("/t/jelly05.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent.to_vec()))
        .mount(&rig.mock)
        .await;

    let summary = rig.sync().await;
    let calls = rig.client.add_calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![(url, expected.clone())],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    let hash: String = sqlx::query_scalar("SELECT hash FROM grabbed_torrents")
        .fetch_one(&rig.db)
        .await
        .unwrap();
    assert_eq!(hash, expected, "the grab is found in the client by hash");
}

/// Replace the rig's clients: `torrent` as the torrent default (id 1)
/// when given, `usenet` as the Usenet default (id 5).
async fn set_clients(
    rig: &Rig,
    torrent: Option<Arc<RecordingClient>>,
    usenet: Arc<RecordingClient>,
) {
    let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> =
        std::collections::HashMap::new();
    let default_torrent_id = torrent.map(|client| {
        clients.insert(1, client as Arc<dyn DownloadClient>);
        1
    });
    clients.insert(5, usenet as Arc<dyn DownloadClient>);
    *rig.state.download_clients.write().await = Arc::new(ryokan::DownloadClientPool {
        clients,
        default_torrent_id,
        default_usenet_id: Some(5),
    });
}

#[tokio::test]
async fn a_usenet_only_setup_grabs_through_rss() {
    // Instance 04: with SABnzbd as the only client and the feed pinned
    // to it, every item was refused "Download client is not configured".
    let rig = Rig::new().await;
    rig.series(9241, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let sab = RecordingClient::new("usenet");
    set_clients(&rig, None, sab.clone()).await;
    sqlx::query(
        "INSERT INTO download_clients (id, name, kind, url, is_default) \
         VALUES (5, 'SABnzbd', 'sabnzbd', 'http://sab.example', 1)",
    )
    .execute(&rig.db)
    .await
    .unwrap();
    sqlx::query("UPDATE direct_rss_feeds SET download_client_id = 5 WHERE id = ?")
        .bind(rig.feed_id)
        .execute(&rig.db)
        .await
        .unwrap();
    rig.serve(&[link_item(
        "[BHU] Yoru no Kurage wa Oyogenai - 08 (1080p)",
        "http://feed.example/get/8",
    )])
    .await;

    let summary = rig.sync().await;
    assert_eq!(
        sab.added(),
        vec!["http://feed.example/get/8".to_string()],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    let hash: String = sqlx::query_scalar("SELECT hash FROM grabbed_torrents")
        .fetch_one(&rig.db)
        .await
        .unwrap();
    assert_eq!(hash, "SABnzbd_nzo_1", "the client's own id is recorded");
}

#[tokio::test]
async fn an_nzb_from_an_unpinned_feed_goes_to_the_usenet_client() {
    // Instance 04: an unpinned direct feed's NZB was sent to
    // qBittorrent, which answered Ok and added nothing; the item was
    // tombstoned as grabbed and the episode never came.
    let rig = Rig::new().await;
    rig.series(9242, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let sab = RecordingClient::new("usenet");
    set_clients(&rig, Some(rig.client.clone()), sab.clone()).await;
    rig.serve(&[
        link_item(
            "[BHU] Yoru no Kurage wa Oyogenai - 08 (1080p)",
            "http://feed.example/jelly08.nzb",
        ),
        // A torrent from the same feed still goes to the torrent client.
        item("[BHT] Yoru no Kurage wa Oyogenai - 09 (1080p)", &hash(0x09)),
    ])
    .await;

    let summary = rig.sync().await;
    assert_eq!(
        sab.added(),
        vec!["http://feed.example/jelly08.nzb".to_string()],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    assert_eq!(rig.client.added(), vec![hash(0x09)]);
}

#[tokio::test]
async fn an_nzb_with_no_usenet_client_is_not_handed_to_the_torrent_client() {
    let rig = Rig::new().await;
    rig.series(9243, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    rig.serve(&[link_item(
        "[BHU] Yoru no Kurage wa Oyogenai - 08 (1080p)",
        "http://feed.example/jelly08.nzb",
    )])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    // Not recorded as grabbed, so it is looked at again once a Usenet
    // client exists.
    assert!(
        rig.decisions()
            .await
            .iter()
            .all(|d| !d.contains(": grabbed: ")),
        "{:#?}",
        rig.decisions().await
    );
}

// ── Films ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_monitored_film_is_taken_and_its_trailer_is_not() {
    // Instance 22: a monitored film's ordinary release names no episode,
    // so every one was refused "Resolved episode is not monitored".
    let rig = Rig::new().await;
    let id = rig.series(9250, "Jujutsu Kaisen 0", 1, "FINISHED").await;
    sqlx::query("UPDATE series SET format = 'MOVIE' WHERE id = ?")
        .bind(id)
        .execute(&rig.db)
        .await
        .unwrap();
    rig.serve(&[
        item("[9volt] Jujutsu Kaisen 0 - PV3.mkv", &hash(0x81)),
        item(
            "[SubsPlease] Jujutsu Kaisen 0 (1080p) [ABCD1234].mkv",
            &hash(0x82),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x82)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    let episodes: String = sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
        .fetch_one(&rig.db)
        .await
        .unwrap();
    assert_eq!(episodes, "[1]");
}
