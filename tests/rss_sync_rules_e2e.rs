//! What the RSS sync (`services::rss::sync_once`) takes and leaves, driven
//! through a real direct feed and a recording download client: monitoring,
//! what is already downloading, the blocklist, and the search's own
//! eligibility rules. Nyaa's own feed is off in the seeded config.

use async_trait::async_trait;
use ryokan::models::direct_rss_feeds::{self, DirectRssFeedForm};
use ryokan::models::local_metadata::replace_relations_for_provider;
use ryokan::models::{config, metadata_cache, rss};
use ryokan::services::anibridge;
use ryokan::services::anilist::{AnimeDetail, RelatedEntry};
use ryokan::services::download_client::{
    AddOutcome, DownloadClient, DownloadItem, SelectiveOutcome,
};
use ryokan::services::library_root;
use ryokan::services::rss::{SyncSummary, sync_once};
use ryokan::test_support::{build_test_app_state, in_memory_pool, seed_series};
use std::sync::{Arc, Mutex};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `sync_once` takes the process-wide `RSS_SYNC_LOCK` with `try_lock`;
/// tests sharing a process (plain `cargo test`) hold this while they sync.
static SYNC_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A client that records its adds. `refuse` holds URLs it answers with
/// an error, `queue` what `list_scoped` returns, `files` what a release
/// holds. `narrowed` gets the files each narrowed add kept.
struct RecordingClient {
    protocol: &'static str,
    add_calls: Mutex<Vec<(String, String)>>,
    refuse: Mutex<Vec<String>>,
    queue: Mutex<Vec<DownloadItem>>,
    files: Mutex<Vec<String>>,
    narrowed: Mutex<Vec<Vec<String>>>,
}

impl RecordingClient {
    fn new(protocol: &'static str) -> Arc<Self> {
        Arc::new(Self {
            protocol,
            add_calls: Mutex::new(Vec::new()),
            refuse: Mutex::new(Vec::new()),
            queue: Mutex::new(Vec::new()),
            files: Mutex::new(Vec::new()),
            narrowed: Mutex::new(Vec::new()),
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
impl ryokan::test_support::FakeClient for RecordingClient {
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
        let outcome = ryokan::test_support::FakeClient::add_torrent(self, url, info_hash).await?;
        let id = if self.protocol == "usenet" {
            format!("SABnzbd_nzo_{}", self.add_calls.lock().unwrap().len())
        } else {
            info_hash.to_string()
        };
        Ok((outcome, id))
    }
    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        hash: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        ryokan::test_support::FakeClient::add_torrent(self, url, hash).await?;
        let files = self.files.lock().unwrap().clone();
        let Some(kept) = pick(&files) else {
            return Ok(SelectiveOutcome::FullDownload);
        };
        self.narrowed
            .lock()
            .unwrap()
            .push(kept.iter().map(|&i| files[i].clone()).collect());
        Ok(SelectiveOutcome::Filtered(kept))
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(self.queue.lock().unwrap().clone())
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
    // A finished series set to None: its 01-12 pack is refused as well
    // as its single episode.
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
            "[GroupA] Yoru no Kurage wa Oyogenai - 01-12 (1080p) [Batch]",
            &hash(0x01),
        ),
        item(
            "[GroupA] Yoru no Kurage wa Oyogenai - 01 (1080p).mkv",
            &hash(0x02),
        ),
        item(
            "[GroupB] Yoru no Kurage wa Oyogenai (Season 1) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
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
    let rig = Rig::new().await;
    rig.series(9202, "Yoru no Kurage wa Oyogenai", 12, "FINISHED")
        .await;
    rig.serve(&[item(
        "[GroupA] Yoru no Kurage wa Oyogenai - 01-12 (1080p) [Batch]",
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

/// qBittorrent accepts a link before it fetches it. A link that failed
/// once must not leave the release counted as grabbed, or no later sync
/// takes it.
#[tokio::test]
async fn a_release_whose_link_failed_is_taken_by_the_next_sync() {
    use ryokan::services::download_client::qbittorrent::QbitClient;
    const TORRENT: &[u8] = b"d4:infod6:lengthi5e4:name5:a.mkv6:pieces0:ee";
    let hash = ryokan::services::torrent_file::torrent_info_hash(TORRENT).unwrap();

    let qbit = MockServer::start().await;
    for (verb, at, answer) in [
        (
            "POST",
            "/api/v2/auth/login",
            ResponseTemplate::new(200).set_body_string("Ok."),
        ),
        (
            "GET",
            "/api/v2/torrents/info",
            ResponseTemplate::new(200).set_body_string("[]"),
        ),
        (
            "POST",
            "/api/v2/torrents/add",
            ResponseTemplate::new(202).set_body_string("{\"pending_count\":1}"),
        ),
    ] {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(answer)
            .mount(&qbit)
            .await;
    }
    let mut rig = Rig::new().await;
    let client = QbitClient::new(&qbit.uri(), "admin", "adminadmin", "anime");
    rig.state = build_test_app_state(
        rig.db.clone(),
        Some(Arc::new(client) as Arc<dyn DownloadClient>),
    );
    rig.series(9203, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let release = format!(
        "<item><title>[GroupA] Yoru no Kurage wa Oyogenai - 05 (1080p)</title>\
         <guid>guid-05</guid><nyaa:infohash>{hash}</nyaa:infohash>\
         <enclosure url=\"{}/download/05.torrent\" type=\"application/x-bittorrent\"/></item>",
        rig.mock.uri()
    );
    let link = |answer| {
        Mock::given(method("GET"))
            .and(path("/download/05.torrent"))
            .respond_with(answer)
    };

    rig.serve(std::slice::from_ref(&release)).await;
    link(ResponseTemplate::new(503)).mount(&rig.mock).await;
    let summary = rig.sync().await;
    assert_eq!(summary.grabbed, 0, "{:#?}", rig.decisions().await);

    rig.serve(&[release]).await;
    link(ResponseTemplate::new(200).set_body_bytes(TORRENT))
        .mount(&rig.mock)
        .await;
    let summary = rig.sync().await;
    assert_eq!(summary.grabbed, 1, "{:#?}", rig.decisions().await);
    let sent = qbit.received_requests().await.unwrap();
    let adds: Vec<_> = sent
        .iter()
        .filter(|r| r.url.path() == "/api/v2/torrents/add")
        .collect();
    assert_eq!(adds.len(), 1);
    assert!(String::from_utf8_lossy(&adds[0].body).contains("filename="));
}

// ── A library that is not mounted ────────────────────────────────────

/// The share is away and an empty folder is in its place. Neither a season
/// pack nor an episode on record is downloaded again, and an episode the
/// library never had still is.
#[tokio::test]
async fn an_unmounted_library_is_not_downloaded_again() {
    const EPISODES: i32 = 3;
    let disk = tempfile::tempdir().unwrap();
    let root = disk.path().join("anime");
    let folder = root.join("Yoru no Kurage wa Oyogenai");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::create_dir(root.join("Another Show")).unwrap();
    std::fs::create_dir(root.join("A Third Show")).unwrap();
    let cfg = config::Config {
        rss_enabled: false,
        post_processing_enabled: true,
        media_root: root.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let rig = Rig::with_config(cfg.clone()).await;
    let id = rig
        .series(
            9203,
            "Yoru no Kurage wa Oyogenai",
            EPISODES + 1,
            "RELEASING",
        )
        .await;
    for (episode, crc) in (1..=EPISODES).zip(["D98B8FB9", "939ACED3", "BC542271"]) {
        let name =
            format!("[SubsPlease] Yoru no Kurage wa Oyogenai - {episode:02} (1080p) [{crc}].mkv");
        std::fs::write(folder.join(&name), b"video").unwrap();
        record_in_library(&rig.db, id, episode, &name).await;
    }
    rig.serve(&[
        item(
            "[GroupA] Yoru no Kurage wa Oyogenai - 01-03 (BD 1080p) [Batch]",
            &hash(0x01),
        ),
        item(
            "[GroupA] Yoru no Kurage wa Oyogenai - 02 (BD 1080p).mkv",
            &hash(0x02),
        ),
    ])
    .await;
    assert!(library_root::media_root_is_there(&rig.db, &cfg).await);
    let away = disk.path().join("anime.nas");
    std::fs::rename(&root, &away).unwrap();
    std::fs::create_dir(&root).unwrap();

    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );

    let decisions = rig.decisions().await;
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("its file can't be seen now")),
        "{decisions:#?}"
    );

    // An import once left a series under the mount point.
    std::fs::create_dir(root.join("Another Show")).unwrap();
    rig.serve(&[item(
        "[GroupB] Yoru no Kurage wa Oyogenai - 01-03 (BD 1080p) [Batch]",
        &hash(0x03),
    )])
    .await;
    rig.sync().await;
    assert_eq!(rig.client.added(), Vec::<String>::new());

    // An episode that is on no record is missing with or without the share.
    rig.serve(&[item(
        "[GroupA] Yoru no Kurage wa Oyogenai - 04 (1080p).mkv",
        &hash(0x04),
    )])
    .await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0x04)]);

    // Halfway through setting the media root again.
    let halfway = config::Config {
        media_root: "/none".to_string(),
        ..cfg
    };
    config::save_config(&rig.db, &halfway).await.unwrap();
    rig.serve(&[item(
        "[GroupC] Yoru no Kurage wa Oyogenai - 01-03 (BD 1080p) [Batch]",
        &hash(0x05),
    )])
    .await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0x04)]);
}

/// `episode` as an import of `name` leaves it on record.
async fn record_in_library(db: &sqlx::SqlitePool, series_id: i64, episode: i32, name: &str) {
    use ryokan::models::{episode_tags, grabbed_torrents};
    let grab = grabbed_torrents::record_grab(
        db,
        &hash(0xe0 + episode as u8),
        name,
        series_id,
        &[episode],
        false,
    )
    .await
    .unwrap()
    .unwrap();
    ryokan::test_support::mark_imported(db, grab).await.unwrap();
    let class = ryokan::services::source::classify_release_sync(name, None);
    episode_tags::record_grab(db, series_id, episode, &class, name, "", 5, false)
        .await
        .unwrap();
    episode_tags::mark_completed(db, series_id, &[episode])
        .await
        .unwrap();
    episode_tags::mark_grab_history_completed(db, series_id, episode, name, 5)
        .await
        .unwrap();
}

/// `Digimon Adventure 02 - 25` is one episode to the series named so, for
/// a feed and for a push. The same shape is a pack to any other series.
#[tokio::test]
async fn an_episode_of_a_name_ending_in_a_padded_number_is_no_pack() {
    let rig = Rig::new().await;
    let digimon = rig
        .series(1313, "Digimon Adventure 02", 50, "FINISHED")
        .await;
    let naruto = rig.series(20, "Naruto", 220, "FINISHED").await;
    let single = "[Group] Digimon Adventure 02 - 25 (1080p)";
    let pack = "[Shippuden.co.il] Naruto 051 - 100";

    let cfg = config::get_config(&rig.db).await.unwrap().unwrap();
    let push = async |title: &str| {
        let taken = ryokan::services::rss::judge_push(&rig.state, &cfg, title, "", "", 0, None)
            .await
            .expect(title);
        (taken.series.id, taken.is_batch, taken.episodes)
    };
    assert_eq!(push(single).await, (digimon, false, vec![25]));
    assert_eq!(push(pack).await, (naruto, true, (51..=100).collect()));

    rig.serve(&[item(single, &hash(0x01)), item(pack, &hash(0x02))])
        .await;
    rig.sync().await;
    let grabs: Vec<(i64, String, bool)> = sqlx::query_as(
        "SELECT series_id, episode_numbers, is_batch FROM grabbed_torrents ORDER BY hash",
    )
    .fetch_all(&rig.db)
    .await
    .unwrap();
    let grabs: Vec<(i64, Vec<i32>, bool)> = grabs
        .into_iter()
        .map(|(series, episodes, is_batch)| {
            let mut episodes: Vec<i32> = serde_json::from_str(&episodes).unwrap();
            episodes.sort_unstable();
            (series, episodes, is_batch)
        })
        .collect();
    assert_eq!(
        grabs,
        [
            (digimon, vec![25], false),
            (naruto, (51..=100).collect(), true)
        ],
        "{:#?}",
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
    // A `removed` grab downloads nothing, so it must not keep other
    // releases out as "already queued or was grabbed earlier".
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
    // Episode 11 was grabbed by RSS as a 720p WEB-DL and imported. A
    // 1080p BD from another group is an upgrade and is taken.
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
    let web = "[GroupA] DEATH NOTE - 11 (WEB-DL 720p).mkv";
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

    // Another episode's file is pinned.
    sqlx::query(
        "INSERT INTO episode_quality_tags (series_id, episode_number, state, manual_override) \
         SELECT id, 12, 'completed', 1 FROM series",
    )
    .execute(&rig.db)
    .await
    .unwrap();
    rig.serve(&[item("[GroupB] DEATH NOTE - 11 (BD 1080p).mkv", &hash(0x12))])
        .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x11), hash(0x12)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    // Its row has the settings it was chosen under, and they are still the
    // same.
    let (id, stamped): (i64, bool) = sqlx::query_as(
        "SELECT id, upgrade_settings IS NOT NULL FROM grabbed_torrents WHERE hash = ?",
    )
    .bind(hash(0x12))
    .fetch_one(&rig.db)
    .await
    .unwrap();
    assert!(stamped);
    assert!(!ryokan::models::grabbed_torrents::upgrade_settings_changed(&rig.db, id).await);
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
    // Added to Ryokan's category by hand: no grab row says what became
    // of it, so it counts as downloading.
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
    // `10v2` is queued; the same title without the v2 is not taken.
    let rig = Rig::new().await;
    rig.series(9213, "DEATH NOTE", 37, "FINISHED").await;
    rig.serve(&[item(
        "[GroupA] DEATH NOTE - 10v2 (WEB-DL 1080p).mkv",
        &hash(0x31),
    )])
    .await;
    assert_eq!(rig.sync().await.grabbed, 1, "{:#?}", rig.decisions().await);
    rig.serve(&[item(
        "[GroupA] DEATH NOTE - 10 (WEB-DL 1080p).mkv",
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
    // One sync must not send three downloads for two episodes.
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
async fn one_feed_gives_each_part_of_a_season_its_own_episode() {
    // A season and its Part 2 both have an episode 7: one item each, not
    // two releases of one, and neither is queued by the other later on.
    use ryokan::models::grabbed_torrents as gt;
    const SEASON: &str = "Mushoku Tensei II: Isekai Ittara Honki Dasu";
    const PART: &str = "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2";
    let weekly = |part: &str, episode: u8, codec: &str| {
        format!(
            "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu{part} - {episode:02} [1080p]{codec}[Multiple Subtitle]"
        )
    };
    let rig = Rig::new().await;
    let season = rig.series(146065, SEASON, 12, "FINISHED").await;
    let part = rig.series(166873, PART, 12, "FINISHED").await;
    for (id, english) in [
        (season, "Mushoku Tensei: Jobless Reincarnation Season 2"),
        (
            part,
            "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
        ),
    ] {
        sqlx::query("UPDATE series SET title_english = ? WHERE id = ?")
            .bind(english)
            .bind(id)
            .execute(&rig.db)
            .await
            .unwrap();
    }
    rig.serve(&[
        item(&weekly(" Part 2", 7, ""), &hash(0x27)),
        item(&weekly("", 7, ""), &hash(0x17)),
    ])
    .await;
    let summary = rig.sync().await;
    let mut added = rig.client.added();
    added.sort();
    assert_eq!(
        added,
        vec![hash(0x17), hash(0x27)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );

    // Both still downloading: no second release of either, and episode 6
    // of each is its own.
    rig.serve(&[
        item(&weekly(" Part 2", 7, "[HEVC]"), &hash(0x28)),
        item(&weekly("", 7, "[HEVC]"), &hash(0x18)),
        item(&weekly(" Part 2", 6, ""), &hash(0x26)),
    ])
    .await;
    rig.sync().await;
    rig.serve(&[item(&weekly("", 6, ""), &hash(0x16))]).await;
    let summary = rig.sync().await;
    let mut pending: Vec<_> = gt::get_all_pending(&rig.db)
        .await
        .unwrap()
        .into_iter()
        .map(|grab| (grab.hash, grab.series_id, grab.episode_numbers))
        .collect();
    pending.sort();
    assert_eq!(
        pending,
        [
            (hash(0x16), season, vec![6]),
            (hash(0x17), season, vec![7]),
            (hash(0x26), part, vec![6]),
            (hash(0x27), part, vec![7]),
        ],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_pack_with_no_range_is_taken_once_for_its_series_and_not_for_another() {
    // A second group's `(Batch)` is not taken while the first
    // downloads, and two series' packs don't share one slot.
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

#[tokio::test]
async fn a_pack_with_no_range_shows_its_season_downloading() {
    // Recorded with no episode, the season read as missing while its pack
    // downloaded, and a search fetched every episode again.
    let rig = Rig::new().await;
    let id = rig
        .series(140439, "Mob Psycho 100 III", 12, "FINISHED")
        .await;
    const PACK: &str = "[EMBER] Mob Psycho 100 (2022) (Season 3) [1080p] [Dual Audio HEVC WEBRip] (Mob Psycho 100 III) (Batch)";
    rig.serve(&[item(PACK, &hash(0x61))]).await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x61)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    let whole: std::collections::HashSet<i32> = (1..=12).collect();
    assert_eq!(
        ryokan::models::episode_tags::downloading_episodes(&rig.db, id).await,
        whole
    );
    let tags = ryokan::models::episode_tags::get_for_series(&rig.db, id)
        .await
        .unwrap();
    assert_eq!(tags.len(), 12);
    assert!(tags.values().all(|tag| tag.state == "grabbed"), "{tags:?}");
}

#[tokio::test]
async fn a_later_revision_of_a_downloading_pack_with_no_range_is_still_taken() {
    // The pack's row lists every episode. Its `v2` is the same item at a
    // later revision, not another release holding some of its episodes.
    let rig = Rig::new().await;
    rig.series(9218, "Tengen Toppa Gurren Lagann", 27, "FINISHED")
        .await;
    rig.serve(&[item(
        "[BHA] Tengen Toppa Gurren Lagann (Batch) [BD 1080p]",
        &hash(0x62),
    )])
    .await;
    assert_eq!(rig.sync().await.grabbed, 1, "{:#?}", rig.decisions().await);
    rig.serve(&[
        item(
            "[BHA] Tengen Toppa Gurren Lagann (Batch) [BD 1080p][v2]",
            &hash(0x63),
        ),
        item(
            "[BHB] Tengen Toppa Gurren Lagann - 03 [BD 1080p]",
            &hash(0x64),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x62), hash(0x63)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

// ── The blocklist and the client ─────────────────────────────────────

#[tokio::test]
async fn a_blocklisted_release_leaves_its_episode_to_the_next_candidate() {
    // BHX is blocklisted and wins on score, so BHY must get the
    // episode, not lose to a release that is never taken.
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

/// An rTorrent that takes `.torrent` files and lists what it was given.
async fn rtorrent_server() -> MockServer {
    let server = MockServer::start().await;
    let given: Mutex<Vec<String>> = Mutex::new(Vec::new());
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .respond_with(move |request: &wiremock::Request| {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let body = String::from_utf8_lossy(&request.body);
            let mut given = given.lock().unwrap();
            let answer = if body.contains("<methodName>load.") {
                let (_, rest) = body.split_once("<base64>").expect("a file");
                let (file, _) = rest.split_once("</base64>").unwrap();
                let file = STANDARD.decode(file).unwrap();
                given.extend(ryokan::services::torrent_file::torrent_info_hash(&file));
                "<i4>0</i4>".to_string()
            } else {
                let rows: String = given
                    .iter()
                    .map(|hash| {
                        format!(
                            "<value><array><data><value><string>{}</string></value></data></array></value>",
                            hash.to_uppercase()
                        )
                    })
                    .collect();
                format!("<array><data>{rows}</data></array>")
            };
            ResponseTemplate::new(200).set_body_string(format!(
                "<?xml version=\"1.0\"?><methodResponse><params><param><value>{answer}</value>\
                 </param></params></methodResponse>"
            ))
        })
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_dead_link_does_not_keep_the_rest_of_the_sync_from_rtorrent() {
    // rTorrent's add reads the release's link itself. One that refuses
    // connections says nothing about rTorrent, which has to be sent the
    // releases after it.
    let rig = Rig::new().await;
    rig.series(9223, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let rtorrent = rtorrent_server().await;
    let client = ryokan::services::download_client::rtorrent::RtorrentClient::new(
        &rtorrent.uri(),
        "",
        "",
        "ryokan",
    );
    *rig.state.download_clients.write().await = Arc::new(ryokan::DownloadClientPool {
        clients: std::collections::HashMap::from([(
            1,
            Arc::new(client) as Arc<dyn DownloadClient>,
        )]),
        default_torrent_id: Some(1),
        default_usenet_id: None,
    });

    let torrent = b"d4:infod6:lengthi5e4:name5:b.mkv12:piece lengthi16384e6:pieces0:ee";
    let good = ryokan::services::torrent_file::torrent_info_hash(torrent).expect("a torrent");
    let linked = |episode: &str, url: &str, info_hash: &str| {
        format!(
            "<item><title>[BHX] Yoru no Kurage wa Oyogenai - {episode} (1080p)</title>\
             <link>https://feed.example/view/{info_hash}</link><guid>guid-{info_hash}</guid>\
             <nyaa:downloadurl>{url}</nyaa:downloadurl>\
             <nyaa:infohash>{info_hash}</nyaa:infohash></item>"
        )
    };
    rig.serve(&[
        linked("08", "http://127.0.0.1:9/8.torrent", &hash(0x67)),
        linked("09", &format!("{}/t/9.torrent", rig.mock.uri()), &good),
    ])
    .await;
    Mock::given(method("GET"))
        .and(path("/t/9.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent.to_vec()))
        .mount(&rig.mock)
        .await;

    let summary = rig.sync().await;
    let decisions = rig.decisions().await;
    let grabs: Vec<String> = sqlx::query_scalar("SELECT hash FROM grabbed_torrents")
        .fetch_all(&rig.db)
        .await
        .unwrap();
    assert_eq!(grabs, vec![good], "{summary:?}\n{decisions:#?}");
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("- 08") && d.contains("error: No torrent from the release's link")),
        "{decisions:#?}"
    );
}

// ── The search's eligibility rules ───────────────────────────────────

#[tokio::test]
async fn bd_only_keeps_a_web_release_of_a_finished_series_out() {
    // The automatic search refuses this WEB-DL under BD only, and RSS
    // must too.
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        finished_series_quality: "bd_only".into(),
        ..Default::default()
    })
    .await;
    rig.series(9230, "DEATH NOTE", 37, "FINISHED").await;
    rig.serve(&[
        item("[GroupA] DEATH NOTE - 15 (WEB-DL 1080p).mkv", &hash(0x71)),
        item("[GroupB] DEATH NOTE - 16 (BD 1080p).mkv", &hash(0x72)),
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
        "[GroupA] DEATH NOTE - 15 (WEB-DL 1080p).mkv",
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
    // No Custom Format here, so the total is 0, under the minimum.
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        custom_format_minimum_score: 600,
        ..Default::default()
    })
    .await;
    rig.series(9232, "DEATH NOTE", 37, "FINISHED").await;
    rig.serve(&[item(
        "[GroupA] DEATH NOTE - 16 (WEB-DL 1080p).mkv",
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

// ── One stream from several groups ───────────────────────────────────

/// Magical Explorer 13 as Nyaa listed it the day it aired: one Crunchyroll
/// stream from every group, Yameii's being the English dub.
const EXPLORER_SUBSPLEASE: &str = "[SubsPlease] Magical Explorer - 13 (1080p) [B8B01FD5].mkv";
const EXPLORER_OTHERS: &[(&str, u8)] = &[
    (
        "[Erai-raws] Magical Explorer - 13 [1080p CR WEBRip HEVC AAC][MultiSub][E8798A00]",
        0xa1,
    ),
    (
        "[Erai-raws] Magical Explorer - 13 [1080p CR WEB-DL AVC AAC][MultiSub][A391856B]",
        0xa2,
    ),
    (
        "[ToonsHub] Magical Explorer S01E13 1080p CR WEB-DL DUAL AAC2.0 H.264 (Magical★Explorer: Eroge no Yuujin Chara ni Tensei Shitakedo, Game Chishiki Tsukatte Jiyuu ni Ikiru, Dual-Audio, Multi-Subs)",
        0xa3,
    ),
    (EXPLORER_DUB, 0xa4),
    (
        "[ASW] Magical Explorer - 13 [1080p HEVC x265 10Bit][AAC]",
        0xa5,
    ),
];
const EXPLORER_DUB: &str = "[Yameii] Magical Explorer - S01E13 [English Dub] [CR WEB-DL 1080p H264 AAC] [FAFD333F] (Magical★Explorer: Eroge no Yuujin Chara ni Tensei Shitakedo, Game Chishiki Tsukatte Jiyuu ni Ikiru)";

fn explorer_others() -> Vec<String> {
    EXPLORER_OTHERS
        .iter()
        .map(|(title, n)| item(title, &hash(*n)))
        .collect()
}

/// The bundled Custom Formats, less the SeaDex one, which would ask
/// releases.moe.
async fn install_default_formats(rig: &Rig) {
    let defaults: serde_json::Value =
        serde_json::from_str(include_str!("../static/default_custom_formats.json")).unwrap();
    let compiled = defaults
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["name"] != "SeaDex best")
        .zip(1..)
        .map(|(entry, id)| {
            let score = entry["score"].as_i64().unwrap() as i32;
            ryokan::services::custom_formats::compile_from_json(&entry.to_string(), score, id)
                .unwrap()
        })
        .collect();
    *rig.state.custom_formats.write().await = Arc::new(compiled);
}

/// A library holding Magical Explorer, nothing of it on disk yet.
async fn explorer_rig(media_root: &std::path::Path) -> Rig {
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        media_root: media_root.to_string_lossy().into_owned(),
        ..Default::default()
    })
    .await;
    rig.series(9241, "Magical Explorer", 13, "RELEASING").await;
    rig
}

/// The last grab landed: its file is on disk and its row imported.
async fn land_explorer(rig: &Rig, media_root: &std::path::Path) {
    let folder = media_root.join("Magical Explorer");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("Magical Explorer - S01E13.mkv"), b"x").unwrap();
    for sql in [
        "UPDATE grabbed_torrents SET state = 'imported'",
        "UPDATE episode_quality_tags SET state = 'completed'",
    ] {
        sqlx::query(sql).execute(&rig.db).await.unwrap();
    }
}

#[tokio::test]
async fn another_groups_copy_of_the_same_stream_does_not_replace_the_episode() {
    // The cutoff is BD-1080p, so the file is below it. With the bundled
    // Custom Formats and with none, no web 1080p copy is an upgrade, over a
    // file RSS grabbed or one Library Import tagged by its own name.
    for (with_formats, library_import) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let case = format!("formats: {with_formats}, library import: {library_import}");
        let media_root = tempfile::tempdir().unwrap();
        let rig = explorer_rig(media_root.path()).await;
        if with_formats {
            install_default_formats(&rig).await;
        }
        rig.serve(&[item(EXPLORER_SUBSPLEASE, &hash(0xa0))]).await;
        rig.sync().await;
        assert_eq!(rig.client.added(), vec![hash(0xa0)]);
        land_explorer(&rig, media_root.path()).await;
        if library_import {
            sqlx::query(
                "UPDATE episode_quality_tags \
                 SET release_title = 'Magical Explorer - S01E13.mkv', release_group = ''",
            )
            .execute(&rig.db)
            .await
            .unwrap();
        }

        rig.serve(&explorer_others()).await;
        let summary = rig.sync().await;
        assert_eq!(
            rig.client.added(),
            vec![hash(0xa0)],
            "{case}, {summary:?}\n{:#?}",
            rig.decisions().await
        );

        // The BD the cutoff asks for still replaces it.
        rig.serve(&[item(
            "[GroupB] Magical Explorer - 13 (BD 1080p)",
            &hash(0xb0),
        )])
        .await;
        rig.sync().await;
        assert_eq!(
            rig.client.added(),
            vec![hash(0xa0), hash(0xb0)],
            "{case}\n{:#?}",
            rig.decisions().await
        );
    }
}

/// Every metadata provider at a dead address, for the rest of the process:
/// tasks a sync starts can outlive the test. Set once: a test beside this one
/// may have put AniList at its mock since.
fn no_live_providers() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for var in [
            "RYOKAN_ANILIST_API_BASE",
            "JIKAN_API_BASE",
            "RYOKAN_KITSU_API_BASE",
        ] {
            // SAFETY: test-only.
            unsafe { std::env::set_var(var, "http://127.0.0.1:9") };
        }
    });
}

#[tokio::test]
async fn a_bluray_file_whose_name_does_not_say_so_is_not_replaced_by_web() {
    // Anime Time's BluRay batches name no source on their files. The library
    // scan reads the Opus one as nothing and the AAC one as WEB, each stored
    // under the file's own name with the evidence it had.
    const AAC: &str = r#"[{"source":"Web","confidence":0.85,"origin":"ffprobe","detail":"AAC audio without lossless track"}]"#;
    no_live_providers();
    let unsure = "source is not known, so it may already be a BluRay";
    // Read as WEB, and no grab of Ryokan's to take a score from.
    let no_score = "Existing file has no release record to score";
    for (n, title, episode, file, source, evidence, web, bluray, reason) in [
        (
            1,
            "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
            3,
            "Jujutsu Kaisen - S03E03 - About The Culling Game.mkv",
            "Unknown",
            "[]",
            "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 03 [1080p CR WEB-DL AVC AAC][MultiSub][93F5CC80]",
            None,
            unsure,
        ),
        (
            2,
            "Sousou no Frieren",
            2,
            "[Anime Time] Frieren Beyond Journey's End - 02.mkv",
            "Web",
            AAC,
            "[EMBER] Sousou no Frieren S01E02 [1080p] [HEVC WEBRip DDP]",
            Some("[GroupB] Sousou no Frieren - 02 (BD 1080p)"),
            no_score,
        ),
    ] {
        let media_root = tempfile::tempdir().unwrap();
        let rig = Rig::with_config(config::Config {
            rss_enabled: false,
            media_root: media_root.path().to_string_lossy().into_owned(),
            // A Custom Format score counts, so WEB over WEB is no tie.
            custom_format_cutoff_score: 10_000,
            ..Default::default()
        })
        .await;
        install_default_formats(&rig).await;
        let id = rig.series(9260 + n, title, 12, "RELEASING").await;
        sqlx::query("UPDATE series SET folder_name = 'Show' WHERE id = ?")
            .bind(id)
            .execute(&rig.db)
            .await
            .unwrap();
        let folder = media_root.path().join("Show/Season 01");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("Show - S01E{episode:02}.mkv")), b"x").unwrap();
        sqlx::query(
            "INSERT INTO episode_quality_tags \
             (series_id, episode_number, quality_tag, release_title, source, resolution, \
              classification_confidence, classification_evidence, state) \
             VALUES (?, ?, 'x', ?, ?, '1080p', 1.0, ?, 'completed')",
        )
        .bind(id)
        .bind(episode)
        .bind(file)
        .bind(source)
        .bind(evidence)
        .execute(&rig.db)
        .await
        .unwrap();

        rig.serve(&[item(web, &hash(0xc1))]).await;
        let summary = rig.sync().await;
        let decisions = rig.decisions().await;
        assert_eq!(
            rig.client.added(),
            Vec::<String>::new(),
            "{title}, {summary:?}\n{decisions:#?}"
        );
        assert!(
            decisions.iter().any(|d| d.contains(reason)),
            "{decisions:#?}"
        );

        // The file that only looks like WEB still gives way to a BluRay, and
        // an episode not on disk to any of them.
        let mut wanted = Vec::new();
        let mut feed = Vec::new();
        if let Some(bluray) = bluray {
            feed.push(item(bluray, &hash(0xc2)));
            wanted.push(hash(0xc2));
        }
        let missing = web.replace("- 03 ", "- 04 ").replace("S01E02", "S01E04");
        feed.push(item(&missing, &hash(0xc3)));
        wanted.push(hash(0xc3));
        rig.serve(&feed).await;
        rig.sync().await;
        let mut added = rig.client.added();
        added.sort();
        assert_eq!(added, wanted, "{title}\n{:#?}", rig.decisions().await);
    }
}

#[tokio::test]
async fn a_feeds_batch_is_a_bluray_over_web_only_when_its_page_says_so() {
    // Both name no source, and the show ended years ago.
    no_live_providers();
    let media_root = tempfile::tempdir().unwrap();
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        media_root: media_root.path().to_string_lossy().into_owned(),
        ..Default::default()
    })
    .await;
    let id = rig.series(9264, "Jujutsu Kaisen", 24, "FINISHED").await;
    sqlx::query(
        "UPDATE series SET folder_name = 'Show', season_year = 2020, end_year = 2021 WHERE id = ?",
    )
    .bind(id)
    .execute(&rig.db)
    .await
    .unwrap();
    let folder = media_root.path().join("Show/Season 01");
    std::fs::create_dir_all(&folder).unwrap();
    for episode in 1..=24 {
        std::fs::write(folder.join(format!("Show - S01E{episode:02}.mkv")), b"x").unwrap();
        sqlx::query(
            "INSERT INTO episode_quality_tags \
             (series_id, episode_number, quality_tag, release_title, source, resolution, \
              classification_confidence, state) \
             VALUES (?, ?, 'WEB-1080p', '[GroupA] Jujutsu Kaisen (1080p WEB-DL)', 'Web', \
                     '1080p', 1.0, 'completed')",
        )
        .bind(id)
        .bind(episode)
        .execute(&rig.db)
        .await
        .unwrap();
    }
    let unsaid = "[Rip Time] Jujutsu kaisen - 1-24 [1080p][Multiple Subtitle]";
    let said = "[GroupB] Jujutsu Kaisen (1-24) [1080p][Batch]";
    for (n, page) in [(0xd1, ""), (0xd2, "Video Source: BDMV")] {
        ryokan::models::nyaa_description_cache::upsert(&rig.db, &hash(n), page).await;
    }

    rig.serve(&[item(unsaid, &hash(0xd1))]).await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{:#?}",
        rig.decisions().await
    );

    rig.serve(&[item(said, &hash(0xd2))]).await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xd2)],
        "{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_groups_second_release_does_not_replace_the_one_the_scores_picked() {
    // Erai-raws posts each episode as an HEVC WEBRip and an AVC WEB-DL.
    // The formats prefer the first, so the second is not an upgrade of it.
    let media_root = tempfile::tempdir().unwrap();
    let rig = explorer_rig(media_root.path()).await;
    install_default_formats(&rig).await;
    let erai = [
        item(EXPLORER_OTHERS[0].0, &hash(EXPLORER_OTHERS[0].1)),
        item(EXPLORER_OTHERS[1].0, &hash(EXPLORER_OTHERS[1].1)),
    ];
    rig.serve(&erai).await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0xa1)]);
    land_explorer(&rig, media_root.path()).await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xa1)],
        "{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_dub_alone_is_not_taken_when_subs_are_preferred() {
    let media_root = tempfile::tempdir().unwrap();
    let subs = item(EXPLORER_SUBSPLEASE, &hash(0xa0));
    let dual = item(EXPLORER_OTHERS[2].0, &hash(0xa3));
    let dub = item(EXPLORER_DUB, &hash(0xa4));

    // Beside a subbed release, or one that has the original audio too,
    // that one is taken.
    for (other, want) in [(&subs, 0xa0), (&dual, 0xa3)] {
        let rig = explorer_rig(media_root.path()).await;
        rig.serve(&[other.clone(), dub.clone()]).await;
        rig.sync().await;
        assert_eq!(
            rig.client.added(),
            vec![hash(want)],
            "{:#?}",
            rig.decisions().await
        );
    }

    // Alone, the episode stays missing and the decision says why.
    let rig = explorer_rig(media_root.path()).await;
    rig.serve(std::slice::from_ref(&dub)).await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("Dub without the original audio")),
        "{decisions:#?}"
    );
    // The subbed release that comes later fills it.
    rig.serve(&[dub.clone(), subs.clone()]).await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0xa0)]);

    // For someone who prefers dubs the dub wins.
    let rig = explorer_rig(media_root.path()).await;
    let mut cfg = config::get_config(&rig.db).await.unwrap().unwrap();
    cfg.prefer_subs = false;
    config::save_config(&rig.db, &cfg).await.unwrap();
    rig.serve(&[subs, dub]).await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0xa4)]);
}

#[tokio::test]
async fn a_dub_does_not_replace_a_subbed_file_as_an_upgrade() {
    // The file is a subbed 720p. The 1080p dub is the better quality and
    // is refused; the 1080p dual audio replaces the file.
    let media_root = tempfile::tempdir().unwrap();
    let rig = explorer_rig(media_root.path()).await;
    rig.serve(&[item(
        "[SubsPlease] Magical Explorer - 13 (720p) [1D6FD6A3].mkv",
        &hash(0xa6),
    )])
    .await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0xa6)]);
    land_explorer(&rig, media_root.path()).await;

    rig.serve(&[item(EXPLORER_DUB, &hash(0xa4))]).await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xa6)],
        "{:#?}",
        rig.decisions().await
    );

    rig.serve(&[
        item(EXPLORER_DUB, &hash(0xa4)),
        item(EXPLORER_OTHERS[2].0, &hash(0xa3)),
    ])
    .await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xa6), hash(0xa3)],
        "{:#?}",
        rig.decisions().await
    );
}

// ── A resolution nobody asked for ────────────────────────────────────

/// iQIYI's 4K stream, which Doomdos posts beside each 1080p episode.
const COUNCIL_2160P: &str = "[Doomdos] - Seitokai ni mo Ana wa Aru! - S01E09 [2160p IQ WEB-DL] [Even the Student Council Has Its Holes!]";
const COUNCIL_WEB: &str = "[GroupA] Seitokai ni mo Ana wa Aru! - 09 (1080p)";
const COUNCIL_BD: &str = "[GroupB] Seitokai ni mo Ana wa Aru! - 09 (BD 1080p)";

/// Seitokai ni mo Ana wa Aru! under the default settings (1080p preferred,
/// cutoff BluRay 1080p), after a sync that took `first` for episode 9 and an
/// import that landed it.
async fn council_rig(media_root: &std::path::Path, first: &str) -> Rig {
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        media_root: media_root.to_string_lossy().into_owned(),
        ..Default::default()
    })
    .await;
    rig.series(9242, "Seitokai ni mo Ana wa Aru!", 12, "RELEASING")
        .await;
    rig.serve(&[item(first, &hash(0xc0))]).await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xc0)],
        "{:#?}",
        rig.decisions().await
    );
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series")
        .fetch_one(&rig.db)
        .await
        .unwrap();
    let folder = media_root.join(folder);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("Seitokai ni mo Ana wa Aru! - S01E09.mkv"), b"x").unwrap();
    for sql in [
        "UPDATE grabbed_torrents SET state = 'imported'",
        "UPDATE episode_quality_tags SET state = 'completed'",
    ] {
        sqlx::query(sql).execute(&rig.db).await.unwrap();
    }
    rig
}

#[tokio::test]
async fn a_2160p_web_release_does_not_replace_a_1080p_episode_on_its_way_to_the_bluray() {
    let media_root = tempfile::tempdir().unwrap();
    let rig = council_rig(media_root.path(), COUNCIL_WEB).await;
    rig.serve(&[item(COUNCIL_2160P, &hash(0xc1))]).await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), vec![hash(0xc0)], "{decisions:#?}");
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("above the cutoff and preferred resolution")),
        "{decisions:#?}"
    );
    rig.serve(&[item(COUNCIL_BD, &hash(0xc2))]).await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0xc0), hash(0xc2)]);

    // With 2160p preferred it is what the user asked for.
    let media_root = tempfile::tempdir().unwrap();
    let rig = council_rig(media_root.path(), COUNCIL_WEB).await;
    let mut cfg = config::get_config(&rig.db).await.unwrap().unwrap();
    cfg.preferred_resolution = "2160".into();
    config::save_config(&rig.db, &cfg).await.unwrap();
    rig.serve(&[item(COUNCIL_2160P, &hash(0xc1))]).await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0xc0), hash(0xc1)]);
}

#[tokio::test]
async fn the_bluray_replaces_a_2160p_episode_only_when_ryokan_chose_that() {
    // The 2160p release was all there was for the missing episode.
    for by_hand in [false, true] {
        let media_root = tempfile::tempdir().unwrap();
        let rig = council_rig(media_root.path(), COUNCIL_2160P).await;
        if by_hand {
            sqlx::query("UPDATE grabbed_torrents SET automatic = 0")
                .execute(&rig.db)
                .await
                .unwrap();
        }
        rig.serve(&[item(COUNCIL_WEB, &hash(0xc1))]).await;
        rig.sync().await;
        assert_eq!(rig.client.added(), vec![hash(0xc0)], "by hand: {by_hand}");

        rig.serve(&[item(COUNCIL_BD, &hash(0xc2))]).await;
        rig.sync().await;
        let want = if by_hand {
            vec![hash(0xc0)]
        } else {
            vec![hash(0xc0), hash(0xc2)]
        };
        assert_eq!(
            rig.client.added(),
            want,
            "by hand: {by_hand}\n{:#?}",
            rig.decisions().await
        );
    }
}

// ── Hashes and Usenet ────────────────────────────────────────────────

/// A feed item whose only download is `url` (no hash, no magnet).
/// Which kind of client a feed can be pinned to is told by what it last
/// carried, not by what it carried first.
#[tokio::test]
async fn a_sync_notes_which_protocol_a_feed_carries() {
    let rig = Rig::new().await;
    let noted = async || {
        let feed = direct_rss_feeds::get_by_id(&rig.db, rig.feed_id).await;
        feed.unwrap().unwrap().detected_protocol
    };
    for (link, protocol) in [
        ("http://feed.example/get/8", ""),
        ("http://feed.example/get/8.nzb?key=1", "usenet"),
        ("http://feed.example/get/8.torrent", "torrent"),
        ("http://feed.example/get/8", "torrent"),
    ] {
        rig.serve(&[link_item(
            "[BHU] Yoru no Kurage wa Oyogenai - 08 (1080p)",
            link,
        )])
        .await;
        rig.sync().await;
        assert_eq!(noted().await, protocol, "{link}");
    }
}

fn link_item(title: &str, url: &str) -> String {
    format!("<item><title>{title}</title><link>{url}</link><guid>{url}</guid></item>")
}

#[tokio::test]
async fn a_torrent_link_with_no_hash_gets_its_hash_from_the_file() {
    // A grab recorded with no hash can only be found in the client by
    // name and is marked removed while it downloads. The hash is read
    // out of the .torrent, as the autobrr receiver does.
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
    // SABnzbd is the only client and the feed is pinned to it.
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
async fn a_feed_set_to_a_turned_off_client_grabs_nothing_until_it_is_back() {
    // The item is not sent to the default instead, and it is not written
    // off: the first sync after the client is back takes it.
    let rig = Rig::new().await;
    rig.series(9243, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    for sql in [
        "INSERT INTO download_clients (id, name, kind, url, enabled) \
         VALUES (4, 'Seedbox', 'qbittorrent', 'http://seedbox.example', 0)",
        "UPDATE direct_rss_feeds SET download_client_id = 4",
    ] {
        sqlx::query(sql).execute(&rig.db).await.unwrap();
    }
    rig.serve(&[item(
        "[BHT] Yoru no Kurage wa Oyogenai - 09 (1080p)",
        &hash(0x49),
    )])
    .await;

    let summary = rig.sync().await;
    let decisions = format!("{:#?}", rig.decisions().await);
    assert!(rig.client.added().is_empty(), "{summary:?}\n{decisions}");
    assert!(
        decisions.contains("go only to Seedbox. Turn it on"),
        "{decisions}"
    );

    sqlx::query("UPDATE download_clients SET enabled = 1")
        .execute(&rig.db)
        .await
        .unwrap();
    let seedbox = RecordingClient::new("torrent");
    *rig.state.download_clients.write().await = Arc::new(ryokan::DownloadClientPool {
        clients: [
            (1, rig.client.clone() as Arc<dyn DownloadClient>),
            (4, seedbox.clone() as Arc<dyn DownloadClient>),
        ]
        .into(),
        default_torrent_id: Some(1),
        default_usenet_id: None,
    });
    let summary = rig.sync().await;
    assert_eq!(seedbox.added().len(), 1, "{summary:?}");
    assert!(rig.client.added().is_empty());
}

#[tokio::test]
async fn a_failed_nzb_keeps_the_feeds_nzb_out_and_not_its_torrent() {
    // SABnzbd failed the post. The feed that lists it again gives no date
    // to tell a repost by, so its NZB stays out. The torrent of the same
    // release is a download nobody has tried.
    let rig = Rig::new().await;
    let id = rig
        .series(9243, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let title = "[BHU] Yoru no Kurage wa Oyogenai - 08 (1080p)";
    let sab = RecordingClient::new("usenet");
    set_clients(&rig, Some(rig.client.clone()), sab.clone()).await;
    let grab = ryokan::test_support::seed_grabbed_torrent(
        &rig.db,
        id,
        "8961b021-0358-40cd-b4a7-3ba5fd41d23e",
        title,
        &[8],
    )
    .await;
    ryokan::test_support::mark_failed(&rig.db, grab, "client_error")
        .await
        .unwrap();

    rig.serve(&[link_item(title, "http://feed.example/jelly08.nzb")])
        .await;
    rig.sync().await;
    assert_eq!(sab.added(), Vec::<String>::new());

    rig.serve(&[item(title, &hash(0x08))]).await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x08)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn an_nzb_from_an_unpinned_feed_goes_to_the_usenet_client() {
    // An NZB sent to qBittorrent is answered Ok and adds nothing, and
    // the item would be tombstoned as grabbed.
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

/// A feed item as SubsPlease's feed writes one: the magnet in `<link>`
/// and a guid that is not the hash the way Ryokan spells it.
fn magnet_link_item(title: &str, info_hash: &str) -> String {
    format!(
        "<item><title>{title}</title><link>magnet:?xt=urn:btih:{info_hash}&amp;dn=x</link>\
         <guid>sp-{info_hash}</guid></item>"
    )
}

#[tokio::test]
async fn an_item_grabbed_under_its_old_key_is_not_grabbed_again() {
    // A magnet-only item is keyed by the magnet's hash; an older
    // tombstone keyed it by guid. The old grab is gone from the client,
    // so only that tombstone keeps it out.
    let rig = Rig::new().await;
    let sid = rig
        .series(9244, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let title = "[GroupA] Yoru no Kurage wa Oyogenai - 05 (1080p)";
    rss::record_decision(
        &rig.db,
        rss::DecisionRecord {
            item_key: &format!("guid:sp-{}", hash(0x05)),
            title,
            link: "magnet:",
            series_id: Some(sid),
            series_title: "Yoru no Kurage wa Oyogenai",
            group_name: "GroupA",
            is_batch: false,
            decision: "grabbed",
            reason: "before the update",
            source: "direct",
            source_id: Some(rig.feed_id),
        },
    )
    .await
    .unwrap();
    rig.serve(&[
        magnet_link_item(title, &hash(0x05)),
        magnet_link_item(
            "[GroupA] Yoru no Kurage wa Oyogenai - 06 (1080p)",
            &hash(0x06),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x06)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn one_release_in_two_feeds_is_grabbed_once() {
    // The same torrent in Nyaa's feed and a direct feed, under different
    // keys. Grabbed from one and removed in the client, it must not be
    // taken again from the other.
    let rig = Rig::new().await;
    let sid = rig
        .series(9245, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let title = "[GroupA] Yoru no Kurage wa Oyogenai - 05 (1080p)";
    rss::record_decision(
        &rig.db,
        rss::DecisionRecord {
            item_key: &format!("hash:{}", hash(0x05)),
            title,
            link: "https://nyaa.si/view/5",
            series_id: Some(sid),
            series_title: "Yoru no Kurage wa Oyogenai",
            group_name: "GroupA",
            is_batch: false,
            decision: "grabbed",
            reason: "from Nyaa's feed",
            source: "nyaa",
            source_id: None,
        },
    )
    .await
    .unwrap();
    rig.serve(&[magnet_link_item(title, &hash(0x05))]).await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

// ── Links that are no download ───────────────────────────────────────

/// Serve `body` at `/t/1` and one item linking there, and sync.
async fn sync_with_link_body(anilist_id: i64, response: ResponseTemplate) -> (Rig, String) {
    let rig = Rig::new().await;
    rig.series(anilist_id, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    let url = format!("{}/t/1", rig.mock.uri());
    rig.serve(&[link_item(
        "[BHT] Yoru no Kurage wa Oyogenai - 05 (1080p)",
        &url,
    )])
    .await;
    Mock::given(method("GET"))
        .and(path("/t/1"))
        .respond_with(response)
        .mount(&rig.mock)
        .await;
    rig.sync().await;
    (rig, url)
}

#[tokio::test]
async fn a_link_to_a_web_page_is_not_sent_and_not_recorded_as_grabbed() {
    let (rig, _) = sync_with_link_body(
        9246,
        ResponseTemplate::new(200)
            .set_body_string("<!doctype html><html><body>[BHT] Jellyfish - 05</body></html>"),
    )
    .await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
    assert!(
        decisions
            .iter()
            .all(|d| d.contains("neither a torrent nor an NZB")),
        "{decisions:#?}"
    );
    let grabs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
        .fetch_one(&rig.db)
        .await
        .unwrap();
    assert_eq!(grabs, 0);
}

#[tokio::test]
async fn a_web_page_gives_way_to_the_next_release_of_its_episode() {
    let rig = Rig::new().await;
    rig.series(9247, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    rig.serve(&[
        link_item(
            "[BHT] Yoru no Kurage wa Oyogenai - 05 (1080p)",
            &format!("{}/t/1", rig.mock.uri()),
        ),
        item("[BHU] Yoru no Kurage wa Oyogenai - 05 (720p)", &hash(0x05)),
    ])
    .await;
    Mock::given(method("GET"))
        .and(path("/t/1"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html></html>"))
        .mount(&rig.mock)
        .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x05)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_link_ryokan_cannot_read_still_goes_to_the_client() {
    // The client may hold a cookie Ryokan does not have.
    for (n, response) in [
        ResponseTemplate::new(403).set_body_string("<html>log in</html>"),
        ResponseTemplate::new(500),
    ]
    .into_iter()
    .enumerate()
    {
        let (rig, url) = sync_with_link_body(9248 + n as i64, response).await;
        assert_eq!(
            rig.client.added(),
            vec![url],
            "{:#?}",
            rig.decisions().await
        );
    }
}

#[tokio::test]
async fn an_nzb_behind_a_plain_link_is_not_sent_to_a_torrent_client() {
    let (rig, _) = sync_with_link_body(
        9250,
        ResponseTemplate::new(200).set_body_string(
            "<?xml version=\"1.0\"?><!DOCTYPE nzb PUBLIC \"-//newzBin//DTD NZB 1.1//EN\" \"x\">\
             <nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"></nzb>",
        ),
    )
    .await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
    assert!(
        decisions.iter().all(|d| !d.contains(": grabbed: ")),
        "{decisions:#?}"
    );
}

// ── Another path after the same episode ──────────────────────────────

#[tokio::test]
async fn an_episode_another_search_grabbed_while_the_sync_ran_is_left() {
    // What is downloading is read when the sync starts. The upgrade
    // search takes episode 5 while this sync is still reading the link.
    let rig = Rig::new().await;
    let sid = rig
        .series(9251, "Yoru no Kurage wa Oyogenai", 12, "RELEASING")
        .await;
    rig.serve(&[
        link_item(
            "[BHT] Yoru no Kurage wa Oyogenai - 05 (1080p)",
            &format!("{}/t/1", rig.mock.uri()),
        ),
        item("[BHT] Yoru no Kurage wa Oyogenai - 06 (1080p)", &hash(0x06)),
    ])
    .await;
    Mock::given(method("GET"))
        .and(path("/t/1"))
        .respond_with(ResponseTemplate::new(403).set_delay(std::time::Duration::from_millis(600)))
        .mount(&rig.mock)
        .await;
    let other = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        ryokan::models::grabbed_torrents::record_grab(
            &rig.db,
            &hash(0x99),
            "[Sweep] Yoru no Kurage wa Oyogenai - 05 (1080p)",
            sid,
            &[5],
            false,
        )
        .await
        .unwrap();
    };
    let (summary, ()) = tokio::join!(rig.sync(), other);
    assert_eq!(
        rig.client.added(),
        vec![hash(0x06)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_pack_downloading_for_another_series_is_not_taken_or_tagged() {
    // The pack is another library series' download. `grabbed` tags for
    // this series with no grab behind them would make every search skip
    // its episodes for good.
    let rig = Rig::new().await;
    let sid = rig.series(9252, "Twin Show Side", 3, "RELEASING").await;
    let other = rig.series(9253, "Twin Show", 3, "RELEASING").await;
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
        .bind(other)
        .execute(&rig.db)
        .await
        .unwrap();
    let title = "[Packers] Twin Show Side (01-03) [BD 1080p]";
    ryokan::models::grabbed_torrents::record_grab(
        &rig.db,
        &hash(0x31),
        title,
        other,
        &[1, 2, 3],
        true,
    )
    .await
    .unwrap()
    .expect("recorded");
    rig.serve(&[item(title, &hash(0x31))]).await;
    let summary = rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{summary:?}\n{decisions:#?}"
    );
    assert!(
        decisions.iter().any(|d| d.contains("another series")),
        "{decisions:#?}"
    );
    let tagged: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
            .bind(sid)
            .fetch_one(&rig.db)
            .await
            .unwrap();
    assert_eq!(tagged, 0);
}

#[tokio::test]
async fn another_seasons_file_does_not_keep_the_episode_out() {
    // `Season 02/... S02E05` is the sequel's episode in a merged
    // folder, not this series' fifth, which the series page shows as
    // missing.
    let root = tempfile::tempdir().unwrap();
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        media_root: root.path().to_string_lossy().into_owned(),
        ..Default::default()
    })
    .await;
    let sid = rig.series(9254, "Merged Feed Show", 12, "RELEASING").await;
    // Refreshed, with nothing before it: a first season.
    sqlx::query("UPDATE series SET cumulative_offset_known = 1 WHERE id = ?")
        .bind(sid)
        .execute(&rig.db)
        .await
        .unwrap();
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
        .bind(sid)
        .fetch_one(&rig.db)
        .await
        .unwrap();
    let folder = root.path().join(folder);
    std::fs::create_dir_all(folder.join("Season 02")).unwrap();
    std::fs::write(
        folder.join("Season 02/Merged Feed Show - S02E05 (1080p) [BD].mkv"),
        b"x",
    )
    .unwrap();
    std::fs::write(
        folder.join("Merged Feed Show - S01E06 (1080p) [BD].mkv"),
        b"x",
    )
    .unwrap();
    rig.serve(&[
        item("[G] Merged Feed Show - 05 (1080p)", &hash(0x45)),
        item("[G] Merged Feed Show - 06 (1080p)", &hash(0x46)),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x45)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_sequel_s_own_season_and_an_unclear_one_keep_their_episodes() {
    // `S02Exx` files in "Season 2"'s folder are its own, and in the
    // folder of a sequel whose season nothing gives they may be.
    let root = tempfile::tempdir().unwrap();
    let rig = Rig::with_config(config::Config {
        rss_enabled: false,
        media_root: root.path().to_string_lossy().into_owned(),
        ..Default::default()
    })
    .await;
    for (id, title) in [
        (9255, "Kept Show Season 2"),
        (9256, "Subtitled Feed Show: Farmland"),
    ] {
        let sid = rig.series(id, title, 12, "RELEASING").await;
        let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
            .bind(sid)
            .fetch_one(&rig.db)
            .await
            .unwrap();
        let folder = root.path().join(folder).join("Season 02");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Kept - S02E05 (480p) [WEB].mkv"), b"x").unwrap();
    }
    rig.serve(&[
        // No better than the file: nothing to take.
        item("[G] Kept Show Season 2 - 05 (480p) [WEB]", &hash(0x55)),
        item("[G] Kept Show Season 2 - 06 (480p) [WEB]", &hash(0x56)),
        // Better, and still nothing: the file would stay beside it.
        item(
            "[G] Subtitled Feed Show: Farmland - 05 [BD 1080p]",
            &hash(0x65),
        ),
        item(
            "[G] Subtitled Feed Show: Farmland - 06 [BD 1080p]",
            &hash(0x66),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x56), hash(0x66)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

// ── Films ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_monitored_film_is_taken_and_its_trailer_is_not() {
    // A film's ordinary release names no episode; it still counts as
    // the film's monitored episode.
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
            "[GroupA] Jujutsu Kaisen 0 (1080p) [ABCD1234].mkv",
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

/// One film of a trilogy whose three films come in one pack: Part 2 alone
/// in the library, and Part 3 beside it. The pack holds both, so it is the
/// earlier one's whichever was added first.
#[tokio::test]
async fn a_trilogys_pack_brings_only_the_film_it_is_taken_for() {
    const PART_2: (i64, &str) = (21399, "Kizumonogatari Part 2: Nekketsu");
    const PART_3: (i64, &str) = (21400, "Kizumonogatari Part 3: Reiketsu");
    for films in [vec![PART_2], vec![PART_2, PART_3], vec![PART_3, PART_2]] {
        let rig = Rig::new().await;
        for &(anilist_id, title) in &films {
            let id = rig.series(anilist_id, title, 1, "FINISHED").await;
            set_format(&rig, id, "MOVIE").await;
            sqlx::query("UPDATE series SET alternate_titles = 'Kizumonogatari' WHERE id = ?")
                .bind(id)
                .execute(&rig.db)
                .await
                .unwrap();
            cache_detail(
                &rig,
                id,
                anilist_id,
                title,
                "MOVIE",
                2016,
                (
                    9520,
                    "Kizumonogatari Part 1: Tekketsu",
                    "MOVIE",
                    1,
                    2016,
                    "PREQUEL",
                ),
            )
            .await;
        }
        *rig.client.files.lock().unwrap() = (1..=3)
            .map(|n| format!("Kizumonogatari/Kizumonogatari - 0{n} [BD 1080p].mkv"))
            .collect();
        rig.serve(&[item(
            "[DB] Kizumonogatari (Complete Movie Pack) [10bit BD1080p][HEVC-x265]",
            &hash(0x01),
        )])
        .await;

        rig.sync().await;

        let taken_for: String = sqlx::query_scalar(
            "SELECT s.title FROM grabbed_torrents g JOIN series s ON s.id = g.series_id",
        )
        .fetch_one(&rig.db)
        .await
        .unwrap();
        assert_eq!(taken_for, PART_2.1, "{films:?}");
        assert_eq!(rig.client.added(), vec![hash(0x01)], "{films:?}");
        assert_eq!(
            *rig.client.narrowed.lock().unwrap(),
            vec![vec![
                "Kizumonogatari/Kizumonogatari - 02 [BD 1080p].mkv".to_string()
            ]],
            "{films:?}"
        );
    }
}

/// Subtitle files and archives posted under a show's name in the
/// English-translated category: real titles.
#[tokio::test]
async fn a_subtitle_file_or_an_archive_is_not_taken() {
    let rig = Rig::new().await;
    let film = rig
        .series(21399, "Kizumonogatari II: Nekketsu-hen", 1, "FINISHED")
        .await;
    set_format(&rig, film, "MOVIE").await;
    rig.series(17074, "Monogatari Series: Second Season", 26, "FINISHED")
        .await;
    let subtitles = [
        "[KizuSubs] Kizumonogatari II: Nekketsu-hen Subtitles.ass",
        "[DameDame!] Monogatari Series Second Season - 21.zip",
    ];
    rig.serve(&[
        item(subtitles[0], &hash(0x01)),
        item(subtitles[1], &hash(0x02)),
    ])
    .await;
    rig.sync().await;
    assert_eq!(rig.client.added(), Vec::<String>::new());
    let decisions = rig.decisions().await;
    for title in subtitles {
        assert!(
            decisions.iter().any(|d| d.starts_with(title)
                && d.ends_with(
                    "skipped: The title names a subtitle file or an archive, not a video"
                )),
            "{title}: {decisions:#?}"
        );
    }

    // The film itself, in the next sync.
    rig.serve(&[item(
        "[RH] Kizumonogatari II Nekketsu-hen [B65692B0].mkv",
        &hash(0x03),
    )])
    .await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x03)],
        "{:#?}",
        rig.decisions().await
    );
}

// ── A title another entry can claim ──────────────────────────────────

/// An AniList entry that ran in `years`.
fn entry(
    id: i64,
    romaji: &str,
    english: &str,
    format: &str,
    episodes: i32,
    years: (i32, i32),
) -> AnimeDetail {
    AnimeDetail {
        is_adult: false,
        id,
        id_mal: None,
        title_romaji: romaji.to_string(),
        title_english: english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: format.to_string(),
        status: "FINISHED".to_string(),
        status_display: String::new(),
        episodes: Some(episodes),
        duration: None,
        season: String::new(),
        season_year: Some(years.0),
        end_year: Some(years.1),
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: Vec::new(),
        streaming_episodes: Vec::new(),
        relations: Vec::new(),
    }
}

fn related(to: &AnimeDetail, relation: &str) -> RelatedEntry {
    RelatedEntry {
        id: to.id,
        id_mal: None,
        title_romaji: to.title_romaji.clone(),
        title_english: to.title_english.clone(),
        title_native: String::new(),
        cover_url: String::new(),
        format: to.format.clone(),
        status: to.status.clone(),
        status_display: String::new(),
        episodes: to.episodes,
        relation_type: relation.to_string(),
        season_year: to.season_year,
        media_type: "ANIME".to_string(),
    }
}

/// Cache a library series' detail as the metadata refresh does, with
/// one related entry: `(AniList id, title, format, episodes, year,
/// relation)`.
async fn cache_detail(
    rig: &Rig,
    series_id: i64,
    anilist_id: i64,
    title: &str,
    format: &str,
    year: i32,
    related_entry: (i64, &str, &str, i32, i32, &str),
) {
    let (rel_id, rel_title, rel_format, rel_episodes, rel_year, relation) = related_entry;
    let other = entry(
        rel_id,
        rel_title,
        rel_title,
        rel_format,
        rel_episodes,
        (rel_year, rel_year),
    );
    let detail = AnimeDetail {
        relations: vec![related(&other, relation)],
        ..entry(anilist_id, title, title, format, 1, (year, year))
    };
    metadata_cache::upsert(&rig.db, series_id, anilist_id, None, &detail)
        .await
        .expect("cache the detail");
}

async fn set_format(rig: &Rig, series_id: i64, format: &str) {
    sqlx::query("UPDATE series SET format = ? WHERE id = ?")
        .bind(format)
        .bind(series_id)
        .execute(&rig.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_series_disc_release_is_not_sent_for_a_one_episode_ova_of_its_name() {
    // Only the one-episode OVA "Yuru Yuri," is in the library. The
    // series' BD names no episode and must not be read as the OVA's
    // episode 1.
    let rig = Rig::new().await;
    let ova = rig.series(9401, "Yuru Yuri,", 1, "FINISHED").await;
    set_format(&rig, ova, "OVA").await;
    cache_detail(
        &rig,
        ova,
        9401,
        "Yuru Yuri,",
        "OVA",
        2019,
        (9400, "Yuru Yuri", "TV", 12, 2011, "PARENT"),
    )
    .await;
    rig.serve(&[
        item(
            "[Yousei-raws] Yuru Yuri [BDrip 1920x1080 x264 FLAC]",
            &hash(0x91),
        ),
        // A year that is the OVA's and not the series' says which.
        item(
            "[Group] Yuru Yuri (2019) [BDrip 1920x1080 x264 FLAC]",
            &hash(0x94),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x94)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_pack_of_a_series_specials_is_not_sent_for_its_season() {
    // Real releases, as Nyaa names them and as Prowlarr's Nyaa sends them
    // with its Sonarr option on (`S01` after a name that states no
    // season). The OADs' `01 ~ 08` are not the season's episodes 1-8, and
    // with nothing on disk an OAD pack is not the whole season either.
    let rig = Rig::new().await;
    for (anilist_id, title, episodes) in [
        (16498, "Shingeki no Kyojin", 25),
        (14713, "Kamisama Kiss", 13),
    ] {
        let id = rig.series(anilist_id, title, episodes, "FINISHED").await;
        set_format(&rig, id, "TV").await;
    }
    sqlx::query("UPDATE series SET title_english = 'Attack on Titan' WHERE anilist_id = 16498")
        .execute(&rig.db)
        .await
        .unwrap();
    let specials = [
        "[Erai-raws] Shingeki no Kyojin OAD S01  - 01 ~ 08 [1080p][BATCH][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
        "[Erai-raws] Shingeki no Kyojin OAD S01  - 08 END [1080p][Multiple Subtitle].mkv",
        "[Erai-raws] Shingeki no Kyojin OAD - 01 ~ 08 [1080p][BATCH][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
        "[SubsPlease] Kamisama Kiss Specials S01 (01-05) (1080p) [Batch]",
        "[SubsPlease] Kamisama Kiss Specials (01-05) (1080p) [Batch]",
        "[Baws] Attack on Titan OVA | Shingeki no Kyojin OAD 01-08 v3 (WEB 1080p HEVC FLAC)",
        "[LostYears] Attack on Titan OAD (01-08) (WEB 1080p x265 10-bit AAC FLAC) [Dual-Audio] | Shingeki no Kyojin OAD (Batch)",
        "[EMBER] Attack on Titan OAD (2013-2018) [BDRip] [1080p Dual Audio HEVC 10 bits] (Shingeki no Kyojin OAD) (Batch)",
        "[NoobSubs] Shingeki no Kyojin~Attack on Titan OVA 1-5 (480p DVD 8bit AAC MP4)",
        "Attack on Titan S00 OAD OVA Bluray REMUX AVC AAC 2.0 Dual Audio",
    ];
    let mut items: Vec<String> = specials
        .iter()
        .zip(0xa0..)
        .map(|(title, n)| item(title, &hash(n)))
        .collect();
    rig.serve(&items).await;
    let summary = rig.sync().await;
    assert!(
        rig.client.added().is_empty(),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );

    // The season's own pack in the same feed is taken.
    items.push(item(
        "[Erai-raws] Shingeki no Kyojin S01  - 01 ~ 25 [1080p][BATCH][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
        &hash(0xb0),
    ));
    rig.serve(&items).await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xb0)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_pack_of_specials_is_not_sent_for_a_one_episode_entry_of_its_series_name() {
    // A pack of a series' specials is several videos, none of them the
    // one-episode OVA "Yuru Yuri,", nor the film "Little Witch Academia" or
    // the first One Piece film, which have their series' name. With the
    // `S01` Prowlarr's Nyaa adds or without, with the range stated or not.
    let rig = Rig::new().await;
    let ova = rig.series(9404, "Yuru Yuri,", 1, "FINISHED").await;
    set_format(&rig, ova, "OVA").await;
    cache_detail(
        &rig,
        ova,
        9404,
        "Yuru Yuri,",
        "OVA",
        2019,
        (9400, "Yuru Yuri", "TV", 12, 2011, "PARENT"),
    )
    .await;
    let film = rig
        .series(9402, "Little Witch Academia", 1, "FINISHED")
        .await;
    set_format(&rig, film, "MOVIE").await;
    cache_detail(
        &rig,
        film,
        9402,
        "Little Witch Academia",
        "MOVIE",
        2013,
        (
            9403,
            "Little Witch Academia (TV)",
            "TV",
            25,
            2017,
            "ALTERNATIVE",
        ),
    )
    .await;
    let one_piece = rig.series(459, "ONE PIECE (Movie)", 1, "FINISHED").await;
    set_format(&rig, one_piece, "MOVIE").await;
    cache_detail(
        &rig,
        one_piece,
        459,
        "ONE PIECE (Movie)",
        "MOVIE",
        2000,
        (21, "ONE PIECE", "TV", 0, 1999, "PARENT"),
    )
    .await;
    let packs = [
        "[AnimeRG] One Piece Specials S01  - Episodes of Luffy, Nami, Merry, and Sabo [BD] [1080p] [HEVC] [x265] [Batch] [pseudo]",
        "[AnimeRG] One Piece Specials - Episodes of Luffy, Nami, Merry, and Sabo [BD] [1080p] [HEVC] [x265] [Batch] [pseudo]",
        "[Group] Yuru Yuri Specials S01 [BD 1080p]",
        "[Group] Yuru Yuri Specials S01 (01-05) (1080p) [Batch]",
        "[Group] Yuru Yuri OAD S01  - 01 ~ 08 [1080p][BATCH]",
        "[Group] Little Witch Academia Specials S01 [BD 1080p]",
        "[Group] Little Witch Academia Specials S01 (01-05) (1080p) [Batch]",
        "[Group] Little Witch Academia OAD S01  - 01 ~ 08 [1080p][BATCH]",
        "[Group] Little Witch Academia OVA S01 [Blu-ray][1080p]",
    ];
    let items: Vec<String> = packs
        .iter()
        .zip(0xd0..)
        .map(|(title, n)| item(title, &hash(n)))
        .collect();
    rig.serve(&items).await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        Vec::<String>::new(),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_tv_series_named_special_keeps_its_own_pack() {
    let rig = Rig::new().await;
    let own = "A Returner's Magic Should Be Special";
    let id = rig.series(154473, own, 13, "FINISHED").await;
    set_format(&rig, id, "TV").await;
    rig.serve(&[item(
        "[Group] A Returner's Magic Should Be Special S01 - 01 ~ 13 [1080p][BATCH]",
        &hash(0xb1),
    )])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xb1)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_series_pack_is_not_sent_for_a_one_episode_entry_of_its_name() {
    // The same series, its release titled as a pack. A pack that names
    // no range is taken for a finished entry with nothing on disk, and a
    // one-episode OVA is one, so the series' run must not go to it.
    let rig = Rig::new().await;
    let ova = rig.series(9404, "Yuru Yuri,", 1, "FINISHED").await;
    set_format(&rig, ova, "OVA").await;
    cache_detail(
        &rig,
        ova,
        9404,
        "Yuru Yuri,",
        "OVA",
        2019,
        (9400, "Yuru Yuri", "TV", 12, 2011, "PARENT"),
    )
    .await;
    // A film nothing else is named like keeps its own pack-titled
    // release: Erai-raws tags a film `[BATCH]`.
    let film = rig
        .series(9405, "Senpai wa Otokonoko: Ame Nochi Hare", 1, "FINISHED")
        .await;
    set_format(&rig, film, "MOVIE").await;
    cache_detail(
        &rig,
        film,
        9405,
        "Senpai wa Otokonoko: Ame Nochi Hare",
        "MOVIE",
        2025,
        (9406, "Senpai wa Otokonoko", "TV", 12, 2024, "PREQUEL"),
    )
    .await;
    rig.serve(&[
        item("Yuru Yuri (Complete Batch) [BD 720p]", &hash(0x95)),
        item("[Group] Yuru Yuri S1 (BD 1080p)", &hash(0x96)),
        item(
            "[Erai-raws] Senpai wa Otokonoko - Ame Nochi Hare [1080p CR WEB-DL AVC AAC][MultiSub] [BATCH]",
            &hash(0x97),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x97)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_series_disc_release_is_not_sent_for_the_film_of_the_same_name() {
    // The film and the series are both in the library, and no detail is
    // cached for either.
    let rig = Rig::new().await;
    let film = rig
        .series(9402, "Little Witch Academia", 1, "FINISHED")
        .await;
    set_format(&rig, film, "MOVIE").await;
    let tv = rig
        .series(9403, "Little Witch Academia (TV)", 25, "FINISHED")
        .await;
    // Nothing of the series is wanted.
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
        .bind(tv)
        .execute(&rig.db)
        .await
        .unwrap();
    rig.serve(&[item(
        "[Asenshi] Little Witch Academia [BD 810p AAC]",
        &hash(0x92),
    )])
    .await;
    let summary = rig.sync().await;
    let for_film: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents WHERE series_id = ?")
            .bind(film)
            .fetch_one(&rig.db)
            .await
            .unwrap();
    assert_eq!(
        (rig.client.added(), for_film),
        (Vec::<String>::new(), 0),
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_seasons_weekly_release_is_not_sent_for_its_ova() {
    // The OVA's row is the older one; both are named "Golden Kamuy",
    // season 2.
    let rig = Rig::new().await;
    let ova = rig
        .series(9404, "Golden Kamuy 2nd Season OVA", 3, "FINISHED")
        .await;
    set_format(&rig, ova, "OVA").await;
    let tv = rig
        .series(9405, "Golden Kamuy 2nd Season", 12, "RELEASING")
        .await;
    rig.serve(&[item(
        "[GroupA] Golden Kamuy S2 - 01 (1080p) [ABCD1234].mkv",
        &hash(0x93),
    )])
    .await;
    let summary = rig.sync().await;
    let grabbed_for: Vec<i64> = sqlx::query_scalar("SELECT series_id FROM grabbed_torrents")
        .fetch_all(&rig.db)
        .await
        .unwrap();
    assert_eq!(
        grabbed_for,
        vec![tv],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

// ── A later cour alone in the library ────────────────────────────────

/// One AniList entry as the caches hold it.
struct Entry {
    id: i64,
    romaji: &'static str,
    english: &'static str,
    episodes: i32,
    year: i32,
}

const GRAY: Entry = Entry {
    id: 180516,
    romaji: "Uma Musume: Cinderella Gray",
    english: "Umamusume: Cinderella Gray",
    episodes: 13,
    year: 2025,
};
const GRAY_2: Entry = Entry {
    id: 195240,
    romaji: "Uma Musume: Cinderella Gray Part 2",
    english: "Umamusume: Cinderella Gray 2nd Cour",
    episodes: 10,
    year: 2025,
};

/// `entry`'s detail, with `beside` as its one relation.
fn cour_detail(
    entry: &Entry,
    beside: &Entry,
    relation: &str,
) -> ryokan::services::anilist::AnimeDetail {
    use ryokan::services::anilist::{AnimeDetail, RelatedEntry};
    AnimeDetail {
        is_adult: false,
        id: entry.id,
        id_mal: None,
        title_romaji: entry.romaji.to_string(),
        title_english: entry.english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: String::new(),
        episodes: Some(entry.episodes),
        duration: None,
        season: String::new(),
        season_year: Some(entry.year),
        end_year: Some(entry.year),
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: Vec::new(),
        streaming_episodes: Vec::new(),
        relations: vec![RelatedEntry {
            id: beside.id,
            id_mal: None,
            title_romaji: beside.romaji.to_string(),
            title_english: beside.english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: "FINISHED".to_string(),
            status_display: String::new(),
            episodes: Some(beside.episodes),
            relation_type: relation.to_string(),
            season_year: Some(beside.year),
            media_type: "ANIME".to_string(),
        }],
    }
}

/// `second`, the cour that goes on from `first` in TVDB's season 1, in the
/// library with nothing on disk, its caches as an add leaves them.
async fn second_cour(rig: &Rig, first: &Entry, second: &Entry, cached: bool) -> i64 {
    later_part(rig, first, second, (1, 0), cached).await
}

/// [`second_cour`] in the TVDB season `season`, with `earlier` episodes in
/// the seasons before it.
async fn later_part(
    rig: &Rig,
    first: &Entry,
    second: &Entry,
    (season, earlier): (i32, i32),
    cached: bool,
) -> i64 {
    let id = just_added(rig, second).await;
    store_its_start(rig, id, first, (season, earlier)).await;
    if cached {
        cache_parts(rig, id, first, second, season).await;
    }
    id
}

/// `entry`'s row as an add writes it, with nothing fetched yet.
async fn just_added(rig: &Rig, entry: &Entry) -> i64 {
    let id = rig
        .series(entry.id, entry.romaji, entry.episodes, "FINISHED")
        .await;
    sqlx::query(
        "UPDATE series SET title_romaji = ?, title_english = ?, format = 'TV', season_year = ?, \
         end_year = ? WHERE id = ?",
    )
    .bind(entry.romaji)
    .bind(entry.english)
    .bind(entry.year)
    .bind(entry.year)
    .bind(id)
    .execute(&rig.db)
    .await
    .unwrap();
    id
}

/// Where the part after `first` starts, as its metadata refresh stores it.
async fn store_its_start(rig: &Rig, id: i64, first: &Entry, (season, earlier): (i32, i32)) {
    sqlx::query(
        "UPDATE series SET cumulative_prior_episodes = ?, cumulative_offset_source = 'rule', \
         cumulative_offset_season = ?, cumulative_offset_season_prior = ? WHERE id = ?",
    )
    .bind(earlier + first.episodes)
    .bind(season)
    .bind(first.episodes)
    .bind(id)
    .execute(&rig.db)
    .await
    .unwrap();
}

/// Both parts' details and relations, and where TVDB has them.
async fn cache_parts(rig: &Rig, id: i64, first: &Entry, second: &Entry, season: i32) {
    cache_details(rig, id, first, second).await;
    ryokan::services::anibridge::seed_tvdb_placements_for_tests(&[
        (first.id, 1, season, Some(0)),
        (second.id, 1, season, Some(first.episodes)),
    ])
    .await;
}

/// The details and relations of `second`, the row `id`, and of the entry
/// before it.
async fn cache_details(rig: &Rig, id: i64, first: &Entry, second: &Entry) {
    let own = cour_detail(second, first, "PREQUEL");
    ryokan::models::metadata_cache::upsert(&rig.db, id, second.id, None, &own)
        .await
        .unwrap();
    for (entry, detail) in [(first, cour_detail(first, second, "SEQUEL")), (second, own)] {
        ryokan::models::metadata_cache::upsert_provider(&rig.db, entry.id, None, &detail)
            .await
            .unwrap();
        ryokan::models::local_metadata::replace_relations_for_provider(&rig.db, entry.id, &detail)
            .await
            .unwrap();
    }
}

/// A `.torrent` that lists `files` under the folder `name`.
fn torrent_of(name: &str, files: &[String]) -> Vec<u8> {
    let files: String = files
        .iter()
        .map(|file| format!("d6:lengthi5e4:pathl{}:{file}ee", file.len()))
        .collect();
    format!(
        "d8:announce9:http://t/4:infod5:filesl{files}e4:name{}:{name}12:piece lengthi16384e6:pieces0:ee",
        name.len()
    )
    .into_bytes()
}

/// A feed item the way Nyaa's own feed writes one: the `.torrent` as its
/// link, and the hash.
fn torrent_item(title: &str, info_hash: &str, url: &str) -> String {
    format!(
        "<item><title>{title}</title><link>{url}</link><guid>guid-{info_hash}</guid>\
         <nyaa:infoHash>{info_hash}</nyaa:infoHash></item>"
    )
}

/// `{before}{number}{after}` for each number, two digits.
fn numbered(before: &str, numbers: std::ops::RangeInclusive<i32>, after: &str) -> Vec<String> {
    numbers.map(|n| format!("{before}{n:02}{after}")).collect()
}

const KYOSO: &str = "Umamusume.Cinderella.Gray.S01.1080p.BluRay.AV1.Opus.5.1-Kyoso";

/// The first cour's 13 files.
fn kyoso_files() -> Vec<String> {
    numbered(
        "Umamusume.Cinderella.Gray.S01E",
        1..=13,
        ".1080p.BluRay.AV1.Opus.5.1-Kyoso.mkv",
    )
}

/// Serve one pack with its `.torrent`, and sync. The reads of the
/// `.torrent` are what `reads` counts.
async fn sync_pack(rig: &Rig, title: &str, info_hash: &str, files: &[String]) {
    let route = format!("/t/{info_hash}.torrent");
    let url = format!("{}{route}", rig.mock.uri());
    rig.serve(&[torrent_item(title, info_hash, &url)]).await;
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent_of(title, files)))
        .mount(&rig.mock)
        .await;
    rig.sync().await;
}

async fn reads(rig: &Rig) -> usize {
    rig.mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path().ends_with(".torrent"))
        .count()
}

#[tokio::test]
async fn a_number_after_the_shows_name_says_which_season_or_part_it_is() {
    use ryokan::models::grabbed_torrents as gt;
    let entry = |id, romaji, english, episodes, year| Entry {
        id,
        romaji,
        english,
        episodes,
        year,
    };
    // The feed gives no dates, so its items are from today and the season is
    // this year's.
    let this_year = ryokan::services::datetime::today().year();
    let seasons = [
        entry(
            158927,
            "SPY×FAMILY Season 2",
            "SPY x FAMILY Season 2",
            12,
            2023,
        ),
        entry(
            177937,
            "SPY×FAMILY Season 3",
            "SPY x FAMILY Season 3",
            13,
            this_year,
        ),
    ];
    let cours = [
        entry(
            175019,
            "Nageki no Bourei wa Intai Shitai",
            "Let This Grieving Soul Retire",
            13,
            2024,
        ),
        entry(
            185801,
            "Nageki no Bourei wa Intai Shitai 2",
            "Let This Grieving Soul Retire Cour 2",
            11,
            2025,
        ),
    ];
    let rig = Rig::new().await;
    let mut rows = Vec::new();
    for ([first, second], (before_first, before)) in [(&seasons, (25, 37)), (&cours, (0, 13))] {
        let earlier = just_added(&rig, first).await;
        let id = just_added(&rig, second).await;
        for (row, before) in [(earlier, before_first), (id, before)] {
            sqlx::query(
                "UPDATE series SET cumulative_prior_episodes = ?, \
                 cumulative_offset_source = 'walk' WHERE id = ?",
            )
            .bind(before)
            .bind(row)
            .execute(&rig.db)
            .await
            .unwrap();
        }
        cache_details(&rig, id, first, second).await;
        let detail = cour_detail(first, second, "SEQUEL");
        metadata_cache::upsert(&rig.db, earlier, first.id, None, &detail)
            .await
            .unwrap();
        rows.push(id);
    }
    rig.serve(&[
        item(
            "[Naruto-Kun.Hu] Spy X Family 3 - 01 [BD][1080p].mkv",
            &hash(0x31),
        ),
        item(
            "[Erai-raws] Nageki no Bourei wa Intai shitai Part 2 - 05 [1080p CR WEBRip HEVC AAC][MultiSub][F527691F]",
            &hash(0x32),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    let mut pending: Vec<_> = gt::get_all_pending(&rig.db)
        .await
        .unwrap()
        .into_iter()
        .map(|grab| (grab.hash, grab.series_id, grab.episode_numbers))
        .collect();
    pending.sort();
    assert_eq!(
        pending,
        [
            (hash(0x31), rows[0], vec![1]),
            (hash(0x32), rows[1], vec![5]),
        ],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_first_cours_season_pack_is_not_sent_for_the_second_cour() {
    // TVDB keeps both cours in season 1, so the tag fits the second one
    // and the pack was grabbed as all of its episodes. It holds the first
    // cour's thirteen.
    for (cached, info_hash) in [(true, hash(0x91)), (false, hash(0x92))] {
        let rig = Rig::new().await;
        second_cour(&rig, &GRAY, &GRAY_2, cached).await;
        sync_pack(&rig, KYOSO, &info_hash, &kyoso_files()).await;
        let decisions = rig.decisions().await;
        assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
        // Beside the first cour's entry the name alone says whose it is.
        let (why, asked) = if cached {
            ("the title is Uma Musume: Cinderella Gray's name exactly", 0)
        } else {
            ("its files don't hold this series' episodes", 1)
        };
        assert!(decisions[0].contains(why), "{decisions:#?}");
        assert_eq!(reads(&rig).await, asked);

        // The feed goes on listing it. Its files are known by now.
        rig.sync().await;
        assert_eq!(rig.client.added(), Vec::<String>::new());
        assert_eq!(reads(&rig).await, asked, "the link is read once");
    }
}

/// The pack the season's tag names, with both cours in the library and
/// with the second one alone: the first cour's thirteen are never the
/// second's.
#[tokio::test]
async fn a_first_cours_season_pack_goes_to_the_first_cour_when_it_is_there() {
    let first = Entry {
        id: 180082,
        romaji: "Chitose-kun wa Ramune Bin no Naka",
        english: "Chitose Is in the Ramune Bottle",
        episodes: 13,
        year: 2025,
    };
    let second = Entry {
        id: 198727,
        romaji: "Chitose-kun wa Ramune Bin no Naka Part 2",
        english: "Chitose Is in the Ramune Bottle 2nd Cour",
        episodes: 11,
        year: 2026,
    };
    let title = "Chitose Is in the Ramune Bottle S01 1080p BluRay";
    let files = numbered(
        "Chitose Is in the Ramune Bottle S01E",
        1..=13,
        " 1080p BluRay.mkv",
    );
    for (both, info_hash) in [(true, hash(0x93)), (false, hash(0x94))] {
        let rig = Rig::new().await;
        second_cour(&rig, &first, &second, true).await;
        let mut expected = Vec::new();
        if both {
            let id = rig
                .series(first.id, first.romaji, first.episodes, "FINISHED")
                .await;
            sqlx::query(
                "UPDATE series SET title_romaji = ?, title_english = ?, format = 'TV', \
                 season_year = ?, end_year = ?, cumulative_offset_known = 1 WHERE id = ?",
            )
            .bind(first.romaji)
            .bind(first.english)
            .bind(first.year)
            .bind(first.year)
            .bind(id)
            .execute(&rig.db)
            .await
            .unwrap();
            let own = cour_detail(&first, &second, "SEQUEL");
            ryokan::models::metadata_cache::upsert(&rig.db, id, first.id, None, &own)
                .await
                .unwrap();
            expected.push((info_hash.clone(), id));
        }
        sync_pack(&rig, title, &info_hash, &files).await;
        let grabs: Vec<(String, i64)> =
            sqlx::query_as("SELECT hash, series_id FROM grabbed_torrents")
                .fetch_all(&rig.db)
                .await
                .unwrap();
        assert_eq!(
            grabs,
            expected,
            "both: {both}\n{:#?}",
            rig.decisions().await
        );
    }
}

#[tokio::test]
async fn a_season_pack_is_the_second_cours_when_its_files_are() {
    let show = "[Group] Umamusume - Cinderella Gray - ";
    for (n, title, files, taken) in [
        // Both cours under the season's tag: the import places E14 on.
        (
            0xa1,
            "[Group] Umamusume: Cinderella Gray S01 [BD 1080p]",
            numbered(&format!("{show}S01E"), 1..=23, " [BD 1080p].mkv"),
            true,
        ),
        // The second cour alone, tagged or counted on.
        (
            0xa2,
            "[Group] Umamusume: Cinderella Gray S01 [WEB 1080p]",
            numbered(&format!("{show}S01E"), 14..=23, " [WEB 1080p].mkv"),
            true,
        ),
        (
            0xa3,
            "[Group] Umamusume: Cinderella Gray S01 [1080p]",
            numbered(show, 14..=23, " [1080p].mkv"),
            true,
        ),
        // A cour short.
        (
            0xa4,
            "[Group] Umamusume: Cinderella Gray S01 [BD 720p]",
            numbered(&format!("{show}S01E"), 1..=20, " [BD 720p].mkv"),
            false,
        ),
        // Bare numbers from 1: the import reads the first cour's as the
        // second's own.
        (
            0xa5,
            "[Group] Umamusume: Cinderella Gray S01 [WEB 720p]",
            numbered(show, 1..=23, " [WEB 720p].mkv"),
            false,
        ),
        (
            0xa6,
            "[Group] Umamusume: Cinderella Gray S01 [720p]",
            numbered(show, 1..=13, " [720p].mkv"),
            false,
        ),
        // It says which cour it is.
        (
            0xa7,
            "Umamusume:.Cinderella.Gray.2025.S01.Part.1.1080p.BluRay.Opus.5.1.AV1-Pi13",
            numbered(
                "Umamusume.Cinderella.Gray.2025.S01E",
                1..=13,
                ".1080p.BluRay.Opus.5.1.AV1-Pi13.mkv",
            ),
            false,
        ),
    ] {
        let rig = Rig::new().await;
        second_cour(&rig, &GRAY, &GRAY_2, false).await;
        sync_pack(&rig, title, &hash(n), &files).await;
        let expected = if taken { vec![hash(n)] } else { Vec::new() };
        assert_eq!(
            rig.client.added(),
            expected,
            "{title}\n{:#?}",
            rig.decisions().await
        );
        assert_eq!(reads(&rig).await, 1, "{title}");
    }
}

const SLIME_2: Entry = Entry {
    id: 108511,
    romaji: "Tensei Shitara Slime Datta Ken 2nd Season",
    english: "That Time I Got Reincarnated as a Slime Season 2",
    episodes: 12,
    year: 2021,
};
const SLIME_2_PART_2: Entry = Entry {
    id: 116742,
    romaji: "Tensei Shitara Slime Datta Ken 2nd Season Part 2",
    english: "That Time I Got Reincarnated as a Slime Season 2 Part 2",
    episodes: 12,
    year: 2021,
};
const FINAL: Entry = Entry {
    id: 110277,
    romaji: "Shingeki no Kyojin: The Final Season",
    english: "Attack on Titan Final Season",
    episodes: 16,
    year: 2020,
};
const FINAL_PART_2: Entry = Entry {
    id: 131681,
    romaji: "Shingeki no Kyojin: The Final Season Part 2",
    english: "Attack on Titan Final Season Part 2",
    episodes: 12,
    year: 2022,
};

const SEASON_3: Entry = Entry {
    id: 99147,
    romaji: "Shingeki no Kyojin Season 3",
    english: "Attack on Titan Season 3",
    episodes: 12,
    year: 2018,
};
const SEASON_3_PART_2: Entry = Entry {
    id: 104578,
    romaji: "Shingeki no Kyojin Season 3 Part 2",
    english: "Attack on Titan Season 3 Part 2",
    episodes: 10,
    year: 2019,
};

/// MiniMTBB counts the show through: `38` to `49` are the first part's, `50`
/// to `59` the second's. The feed and autobrr take the pack for the second
/// part, and not one of the first part alone.
#[tokio::test]
async fn a_season_numbered_through_the_show_is_taken_for_its_second_part() {
    let title = "[MiniMTBB] Shingeki no Kyojin S3 (BD 1080p) | Attack on Titan S3";
    let files = |numbers| {
        numbered(
            "[MiniMTBB] Shingeki no Kyojin - ",
            numbers,
            " (BD 1080p).mkv",
        )
    };
    for (n, numbers, taken) in [(0xe1, 38..=59, true), (0xe2, 38..=49, false)] {
        let rig = Rig::new().await;
        later_part(&rig, &SEASON_3, &SEASON_3_PART_2, (3, 37), true).await;
        sync_pack(&rig, title, &hash(n), &files(numbers)).await;
        let expected = if taken { vec![hash(n)] } else { Vec::new() };
        assert_eq!(rig.client.added(), expected, "{:#?}", rig.decisions().await);

        let rig = Rig::new().await;
        later_part(&rig, &SEASON_3, &SEASON_3_PART_2, (3, 37), true).await;
        let link = format!("{}/t/pushed-{n}.torrent", rig.mock.uri());
        let list = files(if taken { 38..=59 } else { 38..=49 });
        Mock::given(method("GET"))
            .and(path(format!("/t/pushed-{n}.torrent")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent_of(title, &list)))
            .mount(&rig.mock)
            .await;
        let cfg = config::Config::default();
        let pushed = ryokan::services::rss::judge_push(&rig.state, &cfg, title, "", &link, 0, None)
            .await
            .map(|grab| grab.series.anilist_id);
        if taken {
            assert_eq!(pushed, Ok(SEASON_3_PART_2.id));
        } else {
            assert_eq!(
                pushed,
                Err(
                    "Its name fits another part of the season as well, and its files don't \
                     hold this series' episodes"
                        .to_string()
                )
            );
        }
    }
}

#[tokio::test]
async fn a_pack_of_more_than_the_season_or_of_another_part_is_not_taken() {
    let slime = |numbers| {
        let mut files = numbered(
            "That Time I Got Reincarnated as a Slime - S02E",
            numbers,
            ".mkv",
        );
        files
            .push("That Time I Got Reincarnated as a Slime - S00E07 - (S1 Recap E24.9).mkv".into());
        files
    };
    let another_season = "Holds earlier seasons too";
    let past_the_end = "Its episode range runs past the last episode of the season";
    for (n, title, files, reason) in [
        // The first part's, and the recap before it.
        (
            0xd1,
            "[neoHEVC] That Time I Got Reincarnated as a Slime [Season 2 + Season 1 Recap E24.9] [BD 1080p x265 HEVC AAC] [Dual Audio]",
            slime(1..=12),
            another_season,
        ),
        (
            0xd2,
            "[Group] That Time I Got Reincarnated as a Slime [Season 2 + Season 1 Recap] [BD 1080p]",
            slime(1..=24),
            another_season,
        ),
        // A range that is the second part's own numbers as well.
        (
            0xd3,
            "[Group] Tensei Shitara Slime Datta Ken S2 Part 1 (01-12) [BD 1080p]",
            slime(1..=12),
            "Looks like Tensei Shitara Slime Datta Ken 2nd Season",
        ),
        // Another part, by its range.
        (
            0xd4,
            "[EMBER] Shingeki no Kyojin (2023) (Season 4 Part 03 [EP: 29-31]) [1080p] [Dual Audio HEVC WEBRip DDP] (Attack on Titan Season 4 Part 3) (Batch)",
            vec![
                "[EMBER] Shingeki no Kyojin - The Final Season Part 3 [BDRip] [1080p Dual Audio HEVC DDP].mkv".to_string(),
            ],
            past_the_end,
        ),
    ] {
        let rig = Rig::new().await;
        if title.starts_with("[EMBER]") {
            later_part(&rig, &FINAL, &FINAL_PART_2, (4, 59), true).await;
        } else {
            later_part(&rig, &SLIME_2, &SLIME_2_PART_2, (2, 24), true).await;
        }
        sync_pack(&rig, title, &hash(n), &files).await;
        let decisions = rig.decisions().await;
        assert_eq!(rig.client.added(), Vec::<String>::new(), "{title}");
        assert_eq!(reads(&rig).await, 0, "{title}");
        assert!(decisions[0].contains(reason), "{title}\n{decisions:#?}");
    }
}

/// The first part and its episode 0, which no entry's count has.
#[tokio::test]
async fn a_first_part_counted_from_zero_is_not_the_second_parts_pack() {
    let title = "[Group] Tensei Shitara Slime Datta Ken S2 (00-12) [BD 1080p]";
    let files = numbered("Tensei Shitara Slime Datta Ken - S02E", 0..=12, ".mkv");
    let rig = Rig::new().await;
    later_part(&rig, &SLIME_2, &SLIME_2_PART_2, (2, 24), true).await;
    sync_pack(&rig, title, &hash(0xd9), &files).await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
}

/// A pack that brings an episode 0 and names no season is the series', from
/// the feed or pushed. The 0 is no episode of the series, so the grab
/// doesn't record it.
#[tokio::test]
async fn a_pack_counted_from_zero_is_taken_as_the_series_own_episodes() {
    let title = "[Group] Umamusume - Cinderella Gray (00-13) [1080p]";
    let own: Vec<i32> = (1..=GRAY.episodes).collect();
    let rig = Rig::new().await;
    let id = just_added(&rig, &GRAY).await;
    let cfg = config::get_config(&rig.db).await.unwrap().unwrap();
    let pushed = ryokan::services::rss::judge_push(&rig.state, &cfg, title, "", "", 0, None)
        .await
        .map(|grab| (grab.series.id, grab.episodes));
    assert_eq!(pushed, Ok((id, own.clone())));

    rig.serve(&[item(title, &hash(0xda))]).await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), vec![hash(0xda)], "{decisions:#?}");
    let recorded: String =
        sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE series_id = ?")
            .bind(id)
            .fetch_one(&rig.db)
            .await
            .unwrap();
    let mut recorded: Vec<i32> = serde_json::from_str(&recorded).unwrap();
    recorded.sort_unstable();
    assert_eq!(recorded, own);
}

/// `第0-2话` is one file, part 2 of an episode 0. Taken for episodes 1 and 2
/// on the eve of the premiere, it would hold back the real episode 1.
#[tokio::test]
async fn an_episode_zero_in_parts_does_not_take_the_first_episodes_place() {
    const NIKKO: Entry = Entry {
        id: 204650,
        romaji: "Tougen Anki: Nikko\u{30fb}Kegon no Taki-hen",
        english: "TOUGEN ANKI: Nikko Kegon Falls Arc",
        episodes: 12,
        year: 2026,
    };
    let rig = Rig::new().await;
    let id = just_added(&rig, &NIKKO).await;
    let now = ryokan::services::datetime::now_unix();
    let premiere = async |status: &str, airing_at: i64| {
        sqlx::query("UPDATE series SET status = ?, end_year = NULL WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(&rig.db)
            .await
            .unwrap();
        sqlx::query(
            "INSERT OR REPLACE INTO episode_airings (series_id, episode, airing_at) \
             VALUES (?, 1, ?)",
        )
        .bind(id)
        .bind(airing_at)
        .execute(&rig.db)
        .await
        .unwrap();
    };

    premiere("NOT_YET_RELEASED", now + 23 * 3_600).await;
    rig.serve(&[
        item(
            "[Doomdos] - TOUGEN ANKI: Nikko Kegon Falls Arc - 第0-1话 - [1080p BILIBILI COM WEB-DL]",
            &hash(0xdb),
        ),
        item(
            "[Doomdos] - TOUGEN ANKI: Nikko Kegon Falls Arc - 第0-2话 - [1080p BILIBILI COM WEB-DL]",
            &hash(0xdc),
        ),
    ])
    .await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");

    premiere("RELEASING", now - 1_800).await;
    rig.serve(&[item(
        "[SubsPlease] Tougen Anki - Nikko Kegon no Taki-hen - 01 (1080p) [E8DAF239].mkv",
        &hash(0xdd),
    )])
    .await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), vec![hash(0xdd)], "{decisions:#?}");
}

const SLIME_2_BATCH: &str = "[Erai-raws] Tensei shitara Slime Datta Ken 2nd Season - 01 ~ 12 [1080p][BATCH][Multiple Subtitle]";
const SLIME_2_PART_2_BATCH: &str = "[Erai-raws] Tensei shitara Slime Datta Ken 2nd Season Part 2 - 01 ~ 12 [1080p][BATCH][Multiple Subtitle]";

/// Season 2's batch, in one feed with Part 2's. Before the metadata of Part
/// 2, just added, is in, nothing tells the two apart: neither is taken, from
/// the feed or pushed. The next sync takes the right one.
#[tokio::test]
async fn a_series_just_added_takes_nothing_until_its_metadata_is_in() {
    no_live_providers();
    let rig = Rig::new().await;
    let cfg = config::get_config(&rig.db).await.unwrap().unwrap();
    let push = async |title: &str| {
        ryokan::services::rss::judge_push(&rig.state, &cfg, title, "", "", 0, None)
            .await
            .map(|grab| grab.series.id)
    };
    let id = just_added(&rig, &SLIME_2_PART_2).await;
    let fetching = ryokan::services::library_add::begin_fetch_for_tests(&rig.db, id);
    rig.serve(&[
        item(SLIME_2_BATCH, &hash(0xe5)),
        item(SLIME_2_PART_2_BATCH, &hash(0xe6)),
    ])
    .await;

    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
    assert_eq!(decisions.len(), 2);
    for title in [SLIME_2_BATCH, SLIME_2_PART_2_BATCH] {
        let pushed = push(title).await;
        assert!(
            pushed
                .as_ref()
                .is_err_and(|why| why.contains("its metadata is not in yet")),
            "{title}: {pushed:?}"
        );
    }

    store_its_start(&rig, id, &SLIME_2, (2, 24)).await;
    cache_parts(&rig, id, &SLIME_2, &SLIME_2_PART_2, 2).await;
    fetching.done().await;
    let first = push(SLIME_2_BATCH).await;
    assert!(
        first.as_ref().is_err_and(|why| why.contains("Looks like")),
        "{first:?}"
    );
    assert_eq!(push(SLIME_2_PART_2_BATCH).await, Ok(id));
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xe6)],
        "{:#?}",
        rig.decisions().await
    );
}

/// AniList's `Media` node of `entry`, related to `other`.
fn anilist_node(entry: &Entry, other: &Entry, kind: &str) -> serde_json::Value {
    let titles = |entry: &Entry| serde_json::json!({ "romaji": entry.romaji, "english": entry.english, "native": null });
    serde_json::json!({
        "id": entry.id,
        "idMal": null,
        "title": titles(entry),
        "synonyms": [],
        "coverImage": { "large": null, "extraLarge": null },
        "bannerImage": null,
        "format": "TV",
        "status": "FINISHED",
        "episodes": entry.episodes,
        "duration": 24,
        "season": null,
        "seasonYear": entry.year,
        "endDate": { "year": entry.year },
        "description": "",
        "genres": [],
        "averageScore": 80,
        "nextAiringEpisode": null,
        "relations": { "edges": [{
            "relationType": kind,
            "node": {
                "id": other.id,
                "idMal": null,
                "title": titles(other),
                "format": "TV",
                "status": "FINISHED",
                "episodes": other.episodes,
                "coverImage": { "large": null },
                "type": "ANIME",
                "seasonYear": other.year
            }
        }] }
    })
}

/// Part 2 is added while no provider answers. A sync before the next try
/// takes neither batch. The next try brings its relations, with no refresh
/// of the library, and the sync after it takes Part 2's.
#[tokio::test]
async fn a_failed_first_fetch_is_made_again_before_a_release_is_taken() {
    use wiremock::matchers::body_string_contains;
    const WAITS: &[std::time::Duration] = &[std::time::Duration::from_secs(8)];
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    no_live_providers();
    let rig = Rig::new().await;
    ryokan::services::anilist::reset_state_for_tests();
    // SAFETY: test-only. It ends at a dead address, as it began.
    unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", rig.mock.uri()) };
    let id = just_added(&rig, &SLIME_2_PART_2).await;
    rig.serve(&[
        item(SLIME_2_BATCH, &hash(0xe8)),
        item(SLIME_2_PART_2_BATCH, &hash(0xe9)),
    ])
    .await;
    let row = ryokan::models::series::get_by_id(&rig.db, id)
        .await
        .unwrap()
        .unwrap();
    let hydrated = ryokan::services::library_add::start_hydration_with_waits_for_tests(
        &rig.state, &row, WAITS,
    );
    let failed = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM logs WHERE message LIKE 'Failed to hydrate local metadata%'",
        )
        .fetch_one(&rig.db)
        .await
        .unwrap()
            > 0
    };
    while !failed().await {
        assert!(!hydrated.is_finished());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    rig.sync().await;
    let decisions = rig.decisions().await;
    assert!(!hydrated.is_finished(), "the sync outlasted the wait");
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");

    for (entry, node) in [
        (&SLIME_2, anilist_node(&SLIME_2, &SLIME_2_PART_2, "SEQUEL")),
        (
            &SLIME_2_PART_2,
            anilist_node(&SLIME_2_PART_2, &SLIME_2, "PREQUEL"),
        ),
    ] {
        for (selector, data) in [
            (
                format!("\"id\":{}", entry.id),
                serde_json::json!({ "Media": node }),
            ),
            (
                format!("\"ids\":[{}", entry.id),
                serde_json::json!({ "Page": { "media": [node] } }),
            ),
        ] {
            Mock::given(method("POST"))
                .and(body_string_contains(selector))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": data })),
                )
                .mount(&rig.mock)
                .await;
        }
    }
    hydrated.await.expect("the metadata task");
    // SAFETY: as above.
    unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9") };
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xe9)],
        "{:#?}",
        rig.decisions().await
    );
}

/// A fetch that failed ends the wait, or nothing would be grabbed for the
/// series before the next metadata refresh.
#[tokio::test]
async fn a_series_whose_metadata_could_not_be_fetched_still_takes_releases() {
    no_live_providers();
    let rig = Rig::new().await;
    let id = just_added(&rig, &SLIME_2_PART_2).await;
    drop(ryokan::services::library_add::begin_fetch_for_tests(
        &rig.db, id,
    ));
    rig.serve(&[item(SLIME_2_PART_2_BATCH, &hash(0xe7))]).await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xe7)],
        "{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_range_that_runs_past_the_first_part_is_taken_unread() {
    for (n, title) in [
        // The whole season.
        (
            0xd5,
            "[Group] Tensei Shitara Slime Datta Ken S2 (01-24) [BD 1080p]",
        ),
        (
            0xe1,
            "[Group] Tensei Shitara Slime Datta Ken (37-48) [BD 1080p]",
        ),
        (
            0xe2,
            "[Group] Tensei Shitara Slime Datta Ken (37-42) [BD 1080p]",
        ),
        (
            0xe3,
            "[Group] Tensei Shitara Slime Datta Ken S2 Part 2 (01-12) [BD 1080p]",
        ),
    ] {
        let rig = Rig::new().await;
        later_part(&rig, &SLIME_2, &SLIME_2_PART_2, (2, 24), true).await;
        rig.serve(&[item(title, &hash(n))]).await;
        rig.sync().await;
        assert_eq!(
            rig.client.added(),
            vec![hash(n)],
            "{title}\n{:#?}",
            rig.decisions().await
        );
    }
}

#[tokio::test]
async fn a_season_pack_with_no_file_list_to_read_is_not_the_second_cours() {
    // A magnet lists no files, and a link can be down.
    let rig = Rig::new().await;
    second_cour(&rig, &GRAY, &GRAY_2, false).await;
    let gone = format!("{}/t/gone.torrent", rig.mock.uri());
    rig.serve(&[
        item(KYOSO, &hash(0xb1)),
        torrent_item(
            "[Group] Umamusume: Cinderella Gray S01 [BD 1080p]",
            &hash(0xb2),
            &gone,
        ),
    ])
    .await;
    rig.sync().await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
    assert!(
        decisions
            .iter()
            .all(|line| line.contains("its file list can't be read")),
        "{decisions:#?}"
    );
    assert_eq!(
        reads(&rig).await,
        1,
        "a dead link is left alone for a while"
    );
}

#[tokio::test]
async fn a_pack_that_names_the_second_cour_is_taken_unread() {
    for (n, title) in [
        (
            0xc1,
            "[Group] Umamusume: Cinderella Gray Part 2 [BD 1080p] (Batch)",
        ),
        (
            0xc2,
            "[Group] Umamusume: Cinderella Gray S01 Part 2 [BD 1080p]",
        ),
        (
            0xc3,
            "[Group] Umamusume: Cinderella Gray 2nd Cour [BD 1080p] (Batch)",
        ),
        (
            0xc4,
            "[Group] Umamusume: Cinderella Gray S01 (14-23) [BD 1080p]",
        ),
        (
            0xc5,
            "[Group] Umamusume: Cinderella Gray (14-23) [BD 1080p]",
        ),
    ] {
        let rig = Rig::new().await;
        second_cour(&rig, &GRAY, &GRAY_2, true).await;
        rig.serve(&[item(title, &hash(n))]).await;
        rig.sync().await;
        assert_eq!(
            rig.client.added(),
            vec![hash(n)],
            "{title}\n{:#?}",
            rig.decisions().await
        );
    }
}

#[tokio::test]
async fn a_pushed_season_pack_is_judged_by_its_files_too() {
    let rig = Rig::new().await;
    second_cour(&rig, &GRAY, &GRAY_2, false).await;
    let cfg = config::Config::default();
    let whole = numbered(
        "[Group] Umamusume - Cinderella Gray - S01E",
        1..=23,
        " [BD 1080p].mkv",
    );
    for (route, files) in [
        ("/t/first.torrent", kyoso_files()),
        ("/t/whole.torrent", whole),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent_of("pack", &files)))
            .mount(&rig.mock)
            .await;
    }
    let push = async |title: &str, url: &str| {
        ryokan::services::rss::judge_push(&rig.state, &cfg, title, "", url, 0, None)
            .await
            .map(|grab| grab.series.anilist_id)
    };
    let first = push(KYOSO, &format!("{}/t/first.torrent", rig.mock.uri())).await;
    assert!(
        first
            .as_ref()
            .is_err_and(|why| why.contains("its files don't hold this series' episodes")),
        "{first:?}"
    );
    let whole = push(
        "[Group] Umamusume: Cinderella Gray S01 [BD 1080p]",
        &format!("{}/t/whole.torrent", rig.mock.uri()),
    )
    .await;
    assert_eq!(whole, Ok(GRAY_2.id));
    // A push that is a magnet has no list to read.
    let magnet = push(KYOSO, "").await;
    assert!(
        magnet
            .as_ref()
            .is_err_and(|why| why.contains("its file list can't be read")),
        "{magnet:?}"
    );
}

// ── A pack that holds another series' episodes ───────────────────────

/// A pending pack grabbed for `owner` whose second file auto-expand
/// routed to `sibling` as its episode 2.
async fn routed_pack(rig: &Rig, owner: i64, sibling: i64) -> i64 {
    use ryokan::models::grabbed_torrents as gt;
    let grab = gt::record_grab(
        &rig.db,
        &hash(0x41),
        "[Packers] Twin Show + Other Show (BD 1080p)",
        owner,
        &[1],
        true,
    )
    .await
    .unwrap()
    .expect("recorded");
    route_to(rig, grab, owner, 0, 1).await;
    route_to(rig, grab, sibling, 1, 2).await;
    grab
}

async fn route_to(rig: &Rig, grab_id: i64, series_id: i64, file: usize, episode: i32) {
    use ryokan::models::grabbed_torrents as gt;
    gt::record_grab_series_routes(
        &rig.db,
        &[gt::GrabSeriesRoute {
            grab_id,
            series_id,
            file_indices: vec![file],
            episode_numbers: vec![episode],
            matched_subtitle: String::new(),
            episode_offset: 0,
        }],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_episode_a_pack_holds_for_a_sibling_is_not_grabbed_again() {
    // The pack's row names only the series it was grabbed for; the
    // sibling's routed episode must still count as downloading.
    let rig = Rig::new().await;
    let owner = rig.series(9406, "Twin Show", 12, "RELEASING").await;
    let sibling = rig.series(9407, "Other Show", 12, "RELEASING").await;
    routed_pack(&rig, owner, sibling).await;
    rig.serve(&[
        item("[GroupA] Other Show - 02 (1080p)", &hash(0x42)),
        // An episode the pack does not hold for it is still taken.
        item("[GroupA] Other Show - 03 (1080p)", &hash(0x43)),
    ])
    .await;
    let summary = rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x43)],
        "{summary:?}\n{decisions:#?}"
    );
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("Other Show - 02") && d.contains("queued")),
        "{decisions:#?}"
    );
}

#[tokio::test]
async fn an_episode_routed_to_a_sibling_while_the_sync_ran_is_left() {
    // The pack was there when the sync read what is downloading, and
    // its files were routed to the sibling while the sync was still
    // reading the release's link.
    let rig = Rig::new().await;
    let owner = rig.series(9408, "Twin Show", 12, "RELEASING").await;
    let sibling = rig.series(9409, "Other Show", 12, "RELEASING").await;
    let grab = ryokan::models::grabbed_torrents::record_grab(
        &rig.db,
        &hash(0x51),
        "[Packers] Twin Show + Other Show (BD 1080p)",
        owner,
        &[1],
        true,
    )
    .await
    .unwrap()
    .expect("recorded");
    rig.serve(&[
        link_item(
            "[GroupA] Other Show - 02 (1080p)",
            &format!("{}/t/1", rig.mock.uri()),
        ),
        item("[GroupA] Other Show - 03 (1080p)", &hash(0x53)),
    ])
    .await;
    Mock::given(method("GET"))
        .and(path("/t/1"))
        .respond_with(ResponseTemplate::new(403).set_delay(std::time::Duration::from_millis(600)))
        .mount(&rig.mock)
        .await;
    let routing = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        route_to(&rig, grab, sibling, 1, 2).await;
    };
    let (summary, ()) = tokio::join!(rig.sync(), routing);
    assert_eq!(
        rig.client.added(),
        vec![hash(0x53)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

// ── What an indexer files a release under ────────────────────────────

const ADULT_SITE_CAPS: &str = r#"{"categories":[{"id":6000,"name":"XXX","subcategories":[]},{"id":125996,"name":"Adult Anime","subcategories":[]}],"search_modes":[],"max_limit":null,"default_limit":null}"#;
const BOOK_SITE_CAPS: &str = r#"{"categories":[{"id":7000,"name":"Books","subcategories":[{"id":7030,"name":"Comics","subcategories":[]}]}],"search_modes":[],"max_limit":null,"default_limit":null}"#;

/// A torznab item under one category.
fn torznab_item(title: &str, info_hash: &str, category: i32) -> String {
    format!(
        "<item><title>{title}</title><guid>guid-{info_hash}</guid>\
         <enclosure url=\"http://indexer.example/dl/{info_hash}\" length=\"1000000000\" \
         type=\"application/x-bittorrent\"/>\
         <torznab:attr name=\"seeders\" value=\"5\"/>\
         <torznab:attr name=\"infohash\" value=\"{info_hash}\"/>\
         <torznab:attr name=\"category\" value=\"{category}\"/></item>"
    )
}

/// Add an RSS indexer that answers `items` at `/<name>/api`.
async fn indexer(rig: &Rig, name: &str, caps_json: &str, items: &[String]) {
    use ryokan::models::indexers;
    let id = indexers::insert(
        &rig.db,
        indexers::IndexerForm {
            name,
            kind: indexers::KIND_TORZNAB,
            url: &format!("{}/{name}/api", rig.mock.uri()),
            api_key: "k",
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: true,
            categories: "",
        },
    )
    .await
    .unwrap();
    indexers::update_caps(&rig.db, id, caps_json).await.unwrap();
    Mock::given(method("GET"))
        .and(path(format!("/{name}/api")))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            "<rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\
             <channel>{}</channel></rss>",
            items.join("")
        )))
        .mount(&rig.mock)
        .await;
    ryokan::services::indexers::refresh_cache_in_place(&rig.state.indexers, &rig.db).await;
}

#[tokio::test]
async fn an_adult_upload_or_a_manga_volume_is_never_an_episode_of_a_tv_series() {
    let rig = Rig::new().await;
    rig.series(9501, "High School DxD", 12, "FINISHED").await;
    rig.series(9502, "Shingeki no Kyojin", 25, "FINISHED").await;
    rig.series(9503, "Jujutsu Kaisen", 24, "FINISHED").await;
    let adult = rig.series(9504, "Adult Show", 2, "FINISHED").await;
    sqlx::query("UPDATE series SET is_adult = 1, format = 'OVA' WHERE id = ?")
        .bind(adult)
        .execute(&rig.db)
        .await
        .unwrap();
    rig.serve(&[]).await;
    indexer(
        &rig,
        "sukebei",
        ADULT_SITE_CAPS,
        &[
            torznab_item(
                "[Fapservice] [Wizard] High School DXD seasons 1-2 [fanservice compilation] (1920x1080)",
                &hash(0x61),
                6000,
            ),
            torznab_item("Shingeki no Kyojin 01 HD.mkv", &hash(0x62), 6000),
            torznab_item("[GroupA] Adult Show - 01 (1080p)", &hash(0x63), 6000),
        ],
    )
    .await;
    indexer(
        &rig,
        "books",
        BOOK_SITE_CAPS,
        &[torznab_item(
            "Jujutsu Kaisen (2021-2026) (Digital) (1r0n, Rillant)",
            &hash(0x64),
            7030,
        )],
    )
    .await;
    indexer(
        &rig,
        "general",
        "",
        &[
            torznab_item(
                "[GroupA] Shingeki no Kyojin - 02 (1080p)",
                &hash(0x65),
                5070,
            ),
            torznab_item(
                "Jujutsu Kaisen (2021-2025) (Digital) (1r0n, Rillant)",
                &hash(0x66),
                7030,
            ),
        ],
    )
    .await;

    let summary = rig.sync().await;
    let mut added = rig.client.added();
    added.sort();
    let decisions = rig.decisions().await;
    assert_eq!(
        added,
        vec![hash(0x63), hash(0x65)],
        "{summary:?}\n{decisions:#?}"
    );
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("HD.mkv") && d.contains("don't fit the series")),
        "{decisions:#?}"
    );
    let asked: Vec<String> = rig
        .mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .collect();
    assert!(!asked.iter().any(|p| p == "/books/api"), "{asked:?}");
}

// ── Numbers that count on from an earlier season ─────────────────────

/// An airing sequel of 13 episodes after a first season of 11, one episode
/// a week, `aired` of them out.
async fn airing_sequel(rig: &Rig, aired: i64) -> i64 {
    let id = rig
        .series(166531, "Oshi no Ko 2nd Season", 13, "RELEASING")
        .await;
    sqlx::query("UPDATE series SET cumulative_prior_episodes = 11 WHERE id = ?")
        .bind(id)
        .execute(&rig.db)
        .await
        .unwrap();
    let now = ryokan::services::datetime::now_unix();
    for episode in 1..=13_i64 {
        sqlx::query("INSERT INTO episode_airings (series_id, episode, airing_at) VALUES (?, ?, ?)")
            .bind(id)
            .bind(episode)
            .bind(now + (episode - aired) * 7 * 86_400 - 3_600)
            .execute(&rig.db)
            .await
            .unwrap();
    }
    id
}

#[tokio::test]
async fn a_counted_on_number_is_not_an_episode_that_airs_months_later() {
    // The group writes `S2` and counts on from the first season: out with
    // episode 1, this is episode 1.
    let counted_on = item(
        "[New-raws] Oshi No Ko S2 - 12 [1080p] [ENG].mkv",
        &hash(0x12),
    );
    let rig = Rig::new().await;
    airing_sequel(&rig, 1).await;
    rig.serve(&[
        counted_on.clone(),
        item(
            "[Erai-raws] Oshi no Ko 2nd Season - 01 [1080p][HEVC]",
            &hash(0x01),
        ),
    ])
    .await;
    let summary = rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x01)],
        "{summary:?}\n{decisions:#?}"
    );
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("counts on from an earlier season")),
        "{decisions:#?}"
    );

    // The same title once episode 12 is out is episode 12.
    let rig = Rig::new().await;
    airing_sequel(&rig, 12).await;
    rig.serve(&[counted_on]).await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x12)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_release_too_small_for_an_episode_is_not_taken() {
    let sized = |size: &str, info_hash: &str| {
        item("[CCS-PV] One Piece 492(720p)[25B4E223]", info_hash)
            .replace("</item>", &format!("<nyaa:size>{size}</nyaa:size></item>"))
    };
    let rig = Rig::new().await;
    let id = rig.series(21, "One Piece", 1000, "RELEASING").await;
    let detail = AnimeDetail {
        duration: Some(24),
        ..entry(21, "One Piece", "One Piece", "TV", 1000, (1999, 1999))
    };
    metadata_cache::upsert(&rig.db, id, 21, None, &detail)
        .await
        .unwrap();
    rig.serve(&[sized("5.0 MiB", &hash(0xa1))]).await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("Too small to hold an episode")),
        "{decisions:#?}"
    );

    rig.serve(&[sized("300.0 MiB", &hash(0xa2))]).await;
    rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0xa2)],
        "{:#?}",
        rig.decisions().await
    );
}

#[tokio::test]
async fn a_pack_of_a_shows_films_is_not_the_show() {
    let rig = Rig::new().await;
    for (anilist_id, title, episodes, alternate) in [
        (20, "Naruto", 220, ""),
        (121, "Fullmetal Alchemist", 51, ""),
        (30, "Neon Genesis Evangelion", 26, "Evangelion"),
    ] {
        let id = rig.series(anilist_id, title, episodes, "FINISHED").await;
        sqlx::query("UPDATE series SET format = 'TV', alternate_titles = ? WHERE id = ?")
            .bind(alternate)
            .bind(id)
            .execute(&rig.db)
            .await
            .unwrap();
    }
    let films = "[uP] Naruto - Movies (BDRip 1080p x264 AC3 Multi)";
    let with_ovas =
        "[Koten_Gars] Fullmetal Alchemist {Movies + OVAs} [JP.BD][Hi10][1080p][FLAC] (Dual Audio)";
    let numbered = "[RUELL-Sub] Evangelion Movie 1~3 (BD 720p UTW-THORA)";
    rig.serve(&[
        item(films, &hash(0xa1)),
        item(with_ovas, &hash(0xa3)),
        item(numbered, &hash(0xa4)),
    ])
    .await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
    let why = "A pack of the show's films";
    let refused = decisions.iter().filter(|d| d.contains(why)).count();
    assert_eq!(refused, 2, "{decisions:#?}");

    let series = "[Anime Time] Naruto Complete (001-220 + Movies) [BD] [Dual Audio][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch]";
    rig.serve(&[item(series, &hash(0xa2))]).await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), [hash(0xa2)], "{decisions:#?}");
}

/// `item`, a feed's or an indexer's, with the day it was posted.
fn posted(item: String, days_ago: i64) -> String {
    let day = (time::OffsetDateTime::now_utc() - time::Duration::days(days_ago))
        .format(&time::format_description::well_known::Rfc2822)
        .unwrap();
    item.replace("</item>", &format!("<pubDate>{day}</pubDate></item>"))
}

/// A feed made from a search for one show lists its releases for months,
/// and a refused item is judged again on every sync. The release that came
/// out with episode 1 is still episode 1 when episode 12 is near, and after
/// it aired. The season's own releases in the same feed are taken.
#[tokio::test]
async fn a_counted_on_number_still_in_the_feed_stays_refused() {
    const COUNTED_ON: &str = "[New-raws] Oshi No Ko S2 - 12 [1080p] [ENG].mkv";
    for aired in [1, 9, 10, 11, 12, 13] {
        let since_episode_1 = (aired - 1) * 7;
        let rig = Rig::new().await;
        airing_sequel(&rig, aired).await;
        let mut items = vec![
            posted(item(COUNTED_ON, &hash(0x12)), since_episode_1),
            posted(
                item(
                    "[Erai-raws] Oshi no Ko 2nd Season - 01 [1080p][HEVC]",
                    &hash(0x01),
                ),
                since_episode_1,
            ),
        ];
        let mut want = vec![hash(0x01)];
        if aired >= 12 {
            items.push(posted(
                item(
                    "[Erai-raws] Oshi no Ko 2nd Season - 12 (REPACK) [1080p AMZN WEBRip HEVC EAC3][MultiSub][C5919323]",
                    &hash(0xc),
                ),
                (aired - 12) * 7,
            ));
            want.push(hash(0xc));
        }
        rig.serve(&items).await;
        rig.sync().await;
        let mut added = rig.client.added();
        added.sort();
        assert_eq!(
            added,
            want,
            "{aired} episodes aired\n{:#?}",
            rig.decisions().await
        );
    }

    // An indexer's items carry the day too.
    let rig = Rig::new().await;
    airing_sequel(&rig, 11).await;
    rig.serve(&[]).await;
    indexer(
        &rig,
        "anime",
        "",
        &[posted(torznab_item(COUNTED_ON, &hash(0x12), 5070), 70)],
    )
    .await;
    rig.sync().await;
    let decisions = rig.decisions().await;
    assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
    assert!(
        decisions
            .iter()
            .any(|d| d.contains("Posted long before episode 12 airs")),
        "{decisions:#?}"
    );
}

/// `library` as series rows, added in that order, and the metadata of
/// every entry of `franchise` cached as the refresh caches it.
async fn add_entries(rig: &Rig, library: &[&AnimeDetail], franchise: &[&AnimeDetail]) {
    for detail in library {
        let id = rig
            .series(
                detail.id,
                &detail.title_romaji,
                detail.episodes.unwrap(),
                "FINISHED",
            )
            .await;
        set_format(rig, id, &detail.format).await;
        sqlx::query("UPDATE series SET title_english = ? WHERE id = ?")
            .bind(&detail.title_english)
            .bind(id)
            .execute(&rig.db)
            .await
            .unwrap();
        metadata_cache::upsert(&rig.db, id, detail.id, None, detail)
            .await
            .unwrap();
    }
    for detail in franchise {
        metadata_cache::upsert_provider(&rig.db, detail.id, None, detail)
            .await
            .unwrap();
        replace_relations_for_provider(&rig.db, detail.id, detail)
            .await
            .unwrap();
    }
}

/// The AniList ids of the series the sync grabbed for.
async fn grabbed_for(rig: &Rig) -> Vec<i64> {
    sqlx::query_scalar(
        "SELECT s.anilist_id FROM grabbed_torrents g JOIN series s ON s.id = g.series_id",
    )
    .fetch_all(&rig.db)
    .await
    .unwrap()
}

/// A first season's pack is the series', whatever it lists or notes beside
/// it, with the entry of that name in the library or not.
#[tokio::test]
async fn a_first_season_pack_with_its_extras_goes_to_the_series() {
    no_live_providers();
    let synonym = |mut detail: AnimeDetail, name: &str| {
        detail.synonyms = vec![name.to_string()];
        detail
    };
    let queens_blade = "[Group] Queen's Blade: Rurou no Senshi";
    let yamada = "[Group] Yamada-kun to 7-nin no Majo";
    let cases = [
        (
            vec![
                format!("{queens_blade} S01 + Specials [BD 1080p]"),
                format!("{queens_blade} + Specials S01 [BD 1080p]"),
            ],
            entry(
                4719,
                "Queen's Blade: Rurou no Senshi",
                "Queen's Blade: The Exiled Virgin",
                "TV",
                12,
                (2009, 2009),
            ),
            entry(
                6704,
                "Queen's Blade: Rurou no Senshi Specials",
                "Queen's Blade: The Exiled Virgin Specials",
                "SPECIAL",
                6,
                (2009, 2009),
            ),
            "SIDE_STORY",
        ),
        (
            vec!["[Group] Anohana: The Flower We Saw That Day S01 + Movie [BD 1080p]".into()],
            entry(
                9989,
                "Ano Hi Mita Hana no Namae wo Bokutachi wa Mada Shiranai.",
                "Anohana: The Flower We Saw That Day",
                "TV",
                11,
                (2011, 2011),
            ),
            synonym(
                entry(
                    15039,
                    "Ano Hi Mita Hana no Namae wo Bokutachi wa Mada Shiranai. Movie",
                    "Anohana the Movie: The Flower We Saw That Day",
                    "MOVIE",
                    1,
                    (2013, 2013),
                ),
                "Anohana: The Flower We Saw That Day Movie",
            ),
            "ALTERNATIVE",
        ),
        (
            vec![
                format!("{yamada} S01 + OVA [BD 1080p]"),
                format!("{yamada} + OVA S01 [BD 1080p]"),
            ],
            entry(
                20966,
                "Yamada-kun to 7-nin no Majo",
                "Yamada and the Seven Witches",
                "TV",
                12,
                (2015, 2015),
            ),
            entry(
                20740,
                "Yamada-kun to 7-nin no Majo (OVA)",
                "Yamada and the Seven Witches (OVA)",
                "OVA",
                2,
                (2014, 2015),
            ),
            "SIDE_STORY",
        ),
        // Behind the dash before the season, the seasons as a range or one.
        (
            vec![
                "[FLAV1N] Amagami SS - S01-S02+OVA (BD 1080p AV1 Opus) [Dual-Subs]".into(),
                "[Group] Amagami SS - S01+OVA [BD 1080p]".into(),
            ],
            entry(8676, "Amagami SS", "Amagami SS", "TV", 25, (2010, 2010)),
            entry(9117, "Amagami SS OVA", "", "OVA", 6, (2011, 2011)),
            "SIDE_STORY",
        ),
        (
            vec!["[Ironclad] Fate strange Fake - S01+Movie [BD.1080p.AV1] | Fate/Strange Fake (Dual-Audio, Multi-Subs)".into()],
            entry(
                166617,
                "Fate/strange Fake",
                "Fate/strange Fake",
                "TV",
                13,
                (2025, 2026),
            ),
            entry(
                154966,
                "Fate/strange Fake: Whispers of Dawn",
                "Fate/strange Fake -Whispers of Dawn-",
                "SPECIAL",
                1,
                (2023, 2023),
            ),
            "PREQUEL",
        ),
        (
            vec!["[Group] Hidamari Sketch S01+SP [BD 1080p]".into()],
            entry(
                1852,
                "Hidamari Sketch",
                "Hidamari Sketch",
                "TV",
                12,
                (2007, 2007),
            ),
            entry(
                11237,
                "Hidamari Sketch × SP",
                "Hidamari Sketch x SP",
                "SPECIAL",
                2,
                (2011, 2011),
            ),
            "SIDE_STORY",
        ),
        // Another season in the notes.
        (
            vec!["Baki Hanma S01 MULTi 1080p WEB AV1 E-AC-3 -Tsundere-Raws (NF) (VF, FRENCH, VOSTFR, Hanma Baki: Son of Ogre, Baki Saison 3)".into()],
            synonym(
                entry(124195, "Hanma Baki", "Baki Hanma", "ONA", 12, (2021, 2021)),
                "Hanma Baki: SON OF OGRE",
            ),
            synonym(
                entry(
                    146646,
                    "Hanma Baki Season 2",
                    "Baki Hanma Season 2",
                    "ONA",
                    27,
                    (2023, 2023),
                ),
                "Baki Hanma: Son of Ogre 2",
            ),
            "SEQUEL",
        ),
        // The release's year, in which the OVA ended.
        (
            vec!["[PTBR] Seitokai Yakuindomo Season 1 BD + Ovas 2020 ver.".into()],
            entry(
                8675,
                "Seitokai Yakuindomo",
                "Seitokai Yakuindomo",
                "TV",
                13,
                (2010, 2010),
            ),
            entry(
                20826,
                "Seitokai Yakuindomo＊ OVA",
                "Seitokai Yakuindomo Season 2 OVA",
                "OVA",
                10,
                (2014, 2020),
            ),
            "SEQUEL",
        ),
    ];
    let mut wrong: Vec<String> = Vec::new();
    for (titles, series, other, relation) in cases {
        let series = AnimeDetail {
            relations: vec![related(&other, relation)],
            ..series
        };
        let other = AnimeDetail {
            relations: vec![related(&series, "PARENT")],
            ..other
        };
        for (title, both) in titles.iter().flat_map(|t| [(t, false), (t, true)]) {
            let rig = Rig::with_config(config::Config {
                rss_enabled: false,
                allow_non_english: true,
                ..Default::default()
            })
            .await;
            let library = [Some(&series), both.then_some(&other)];
            add_entries(
                &rig,
                &library.into_iter().flatten().collect::<Vec<_>>(),
                &[&series, &other],
            )
            .await;
            rig.serve(&[item(title, &hash(0x31))]).await;
            rig.sync().await;
            let taken_for = grabbed_for(&rig).await;
            if taken_for != [series.id] {
                wrong.push(format!(
                    "taken for {taken_for:?}, not {}, both in the library: {both} | {title}\n{:?}",
                    series.id,
                    rig.decisions().await
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Prowlarr's and Jackett's Nyaa write `S01` after a sequel's name too. The
/// pack is that sequel's or nobody's, whichever season was added to the
/// library first: the oldest row wins the matcher's tie, and to a later
/// season the tag says the first.
#[tokio::test]
async fn a_sequels_pack_tagged_s01_is_never_the_first_seasons_in_any_library_order() {
    no_live_providers();
    // Held to the end: the TVDB seasons are read on every sync.
    let _tables = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[
        (6213, 114921, 1, Some(0)),
        (16049, 114921, 2, Some(0)),
        (104462, 114921, 3, Some(0)),
        (21455, 311900, 1, Some(0)),
        (98292, 311900, 2, Some(0)),
        (6956, 158501, 1, Some(0)),
        (10521, 158501, 2, Some(0)),
        (20819, 158501, 3, Some(0)),
    ])
    .await;
    let railgun = |id, letter: &str, episodes, year| {
        entry(
            id,
            &format!("Toaru Kagaku no Railgun{letter}"),
            &format!("A Certain Scientific Railgun{letter}"),
            "TV",
            episodes,
            (year, year),
        )
    };
    let new_game = |id, title, year| entry(id, title, title, "TV", 12, (year, year));
    let working = |id, title, english, year| entry(id, title, english, "TV", 13, (year, year));
    // Each season with the one before it and the one after.
    let chain = |mut seasons: Vec<AnimeDetail>| {
        for i in 1..seasons.len() {
            let (before, after) = (
                related(&seasons[i - 1], "PREQUEL"),
                related(&seasons[i], "SEQUEL"),
            );
            seasons[i].relations.push(before);
            seasons[i - 1].relations.push(after);
        }
        seasons
    };
    let railguns = chain(vec![
        railgun(6213, "", 24, 2009),
        railgun(16049, " S", 24, 2013),
        railgun(104462, " T", 25, 2020),
    ]);
    let new_games = chain(vec![
        new_game(21455, "NEW GAME!", 2016),
        new_game(98292, "NEW GAME!!", 2017),
    ]);
    let workings = chain(vec![
        working(6956, "WORKING!!", "Wagnaria!!", 2010),
        working(10521, "WORKING'!!", "Wagnaria!!2", 2011),
        working(20819, "WORKING!!!", "Wagnaria!!3", 2015),
    ]);
    let t = "[UQW] Toaru Kagaku no Railgun T S01 [BDRip 1080p AVC-YUV420P10 FLAC]";
    let s = "[MK] A Certain Scientific Railgun S S01 [BD 1080p][Hi10][Dual Audio]";
    let first = "[Exiled-Destiny] A Certain Scientific Railgun S01 [Dual Audio]";
    let two = "[HorribleSubs] New Game!! S01 [Unoffical Batch] [480p]";
    let weekly = "[Nii-sama] New Game!! 12 S01 [720p]";
    let chapters = "[WZF]Working!!!_-_Capitulo_08~10 S01 [HD][X264-AAC][1280x720][Sub_Esp]";
    let own_chapters = "[WZF]WORKING!!_-_Capitulos_02~04 S01 [HD][X264-AAC][1280x720][Sub_Esp]";
    let mut wrong: Vec<String> = Vec::new();
    // The library oldest row first.
    for (seasons, title, library, expected) in [
        (&railguns, t, &[1usize, 0][..], &[][..]),
        (&railguns, t, &[0, 1], &[]),
        (&railguns, t, &[1, 0, 2], &[104462i64]),
        (&railguns, s, &[2, 1, 0], &[16049]),
        (&railguns, s, &[0, 1, 2], &[16049]),
        (&railguns, first, &[2, 1, 0], &[6213]),
        (&new_games, two, &[1, 0], &[98292]),
        (&new_games, two, &[0, 1], &[98292]),
        (&new_games, weekly, &[0], &[]),
        (&new_games, weekly, &[1, 0], &[98292]),
        (&new_games, weekly, &[0, 1], &[98292]),
        (&workings, chapters, &[0], &[]),
        (&workings, chapters, &[0, 1, 2], &[20819]),
        (&workings, chapters, &[2, 1, 0], &[20819]),
        (&workings, own_chapters, &[0], &[6956]),
        (&workings, own_chapters, &[2, 1, 0], &[6956]),
    ] {
        let rig = Rig::new().await;
        let rows: Vec<&AnimeDetail> = library.iter().map(|&i| &seasons[i]).collect();
        add_entries(&rig, &rows, &seasons.iter().collect::<Vec<_>>()).await;
        rig.serve(&[item(title, &hash(0x32))]).await;
        rig.sync().await;
        let taken_for = grabbed_for(&rig).await;
        if taken_for != expected {
            wrong.push(format!(
                "taken for {taken_for:?}, not {expected:?}, of {library:?} | {title}\n{:?}",
                rig.decisions().await
            ));
        }
    }
    anibridge::clear_cache_for_tests().await;
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Oshi no Ko's second season over, `offset` episodes before it.
async fn finished_sequel(rig: &Rig, offset: i32) -> i64 {
    let id = rig
        .series(166531, "Oshi no Ko 2nd Season", 13, "FINISHED")
        .await;
    sqlx::query("UPDATE series SET cumulative_prior_episodes = ? WHERE id = ?")
        .bind(offset)
        .bind(id)
        .execute(&rig.db)
        .await
        .unwrap();
    id
}

/// New-raws posted the whole season as `12~24` after it had ended. It was
/// taken for episodes 12 and 13, and its `S2 - 13` filed as the finale.
#[tokio::test]
async fn a_range_past_the_seasons_end_is_the_season_from_its_first_episode() {
    const WHOLE_SEASON: &str = "[New-raws] Oshi No Ko S2 - 12~24 [1080p] [AMZN].mkv";
    let rig = Rig::new().await;
    finished_sequel(&rig, 11).await;
    rig.serve(&[posted(item(WHOLE_SEASON, &hash(0x24)), 60)])
        .await;
    let summary = rig.sync().await;
    assert_eq!(
        rig.client.added(),
        vec![hash(0x24)],
        "{summary:?}\n{:#?}",
        rig.decisions().await
    );
    let recorded: String = sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
        .fetch_one(&rig.db)
        .await
        .unwrap();
    let mut episodes: Vec<i32> = serde_json::from_str(&recorded).unwrap();
    episodes.sort_unstable();
    assert_eq!(episodes, (1..=13).collect::<Vec<i32>>());
}

/// A range the offset doesn't explain resolves to nothing. That is not a
/// pack that names no range, which a finished series with an empty folder
/// takes.
#[tokio::test]
async fn a_range_no_numbering_explains_is_refused_as_a_pack_too() {
    for title in [
        "[New-raws] Oshi No Ko S2 - 12~24 [1080p] [AMZN].mkv",
        "[Group] Oshi no Ko S2 (12-24) (BD 1080p) [Batch]",
    ] {
        let rig = Rig::new().await;
        finished_sequel(&rig, 12).await;
        rig.serve(&[item(title, &hash(0x25))]).await;
        rig.sync().await;
        let decisions = rig.decisions().await;
        assert_eq!(rig.client.added(), Vec::<String>::new(), "{decisions:#?}");
        assert!(
            decisions
                .iter()
                .any(|d| d.contains("runs past the last episode of the season")),
            "{decisions:#?}"
        );
    }
}

/// With one numbering chosen, or for a split part, every bare number counts
/// on. A pack one past the offset was filed one episode off there too.
#[tokio::test]
async fn a_range_no_offset_explains_is_refused_where_numbers_only_count_on() {
    for (source, setting) in [("walk", "absolute"), ("split", "")] {
        for (title, taken) in [
            ("[Group] Oshi no Ko S2 (14-26) (BD 1080p) [Batch]", false),
            ("[Group] Oshi no Ko S2 (13-25) (BD 1080p) [Batch]", true),
        ] {
            let rig = Rig::new().await;
            let id = finished_sequel(&rig, 12).await;
            sqlx::query(
                "UPDATE series SET cumulative_offset_source = ?, episode_numbering = ? \
                 WHERE id = ?",
            )
            .bind(source)
            .bind(setting)
            .bind(id)
            .execute(&rig.db)
            .await
            .unwrap();
            rig.serve(&[item(title, &hash(0x26))]).await;
            rig.sync().await;
            let decisions = rig.decisions().await;
            assert_eq!(
                rig.client.added().len(),
                usize::from(taken),
                "{decisions:#?}"
            );
        }
    }
}

/// The Final Season Part 2 is TVDB's `S04E17` to `S04E28`. The two specials
/// after it came as `S04E29-35`, and the first file landed as the part's
/// episode 13.
#[tokio::test]
async fn a_range_past_a_later_parts_end_is_not_sent_for_it() {
    const SPECIALS: &str = "Attack on Titan S04E29-35 1080p WEB H.264 AAC -Tsundere-Raws (DSNP) (Shingeki no Kyojin: The Final Season - Kanketsu-hen, Attack on Titan: Final Season - The Final Chapters)";
    const TWO_SPECIALS: &str = "[Group] Attack on Titan S04E29-S04E30 [1080p] [Batch]";
    const THE_END_AND_THEM: &str = "[Group] Attack on Titan S04E28-S04E30 [1080p] [Batch]";
    const NO_TAG: &str = "[Group] Attack on Titan S4 - 29~35 [1080p] [Batch]";
    const PART_2: &str = "[Group] Attack on Titan S04E17-S04E28 [1080p] [Batch]";
    for (n, title, recorded) in [
        (0x26, SPECIALS, None),
        (0x27, TWO_SPECIALS, None),
        (0x29, THE_END_AND_THEM, None),
        (0x2a, NO_TAG, None),
        (0x28, PART_2, Some((1..=12).collect::<Vec<i32>>())),
    ] {
        let rig = Rig::new().await;
        later_part(&rig, &FINAL, &FINAL_PART_2, (4, 59), true).await;
        rig.serve(&[item(title, &hash(n))]).await;
        rig.sync().await;
        let decisions = rig.decisions().await;
        let grabbed: Option<String> =
            sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
                .fetch_optional(&rig.db)
                .await
                .unwrap();
        let grabbed = grabbed.map(|list| {
            let mut episodes = serde_json::from_str::<Vec<i32>>(&list).unwrap();
            episodes.sort_unstable();
            episodes
        });
        assert_eq!(grabbed, recorded, "{title}\n{decisions:#?}");
        assert_eq!(rig.client.added().len(), usize::from(recorded.is_some()));
        assert!(
            recorded.is_some() || decisions[0].contains("runs past the last episode of the season"),
            "{decisions:#?}"
        );
    }
}

/// One of the two entries AniList has a season as.
#[derive(Clone, Copy)]
struct Part {
    id: i64,
    title: &'static str,
    episodes: i32,
    /// The episodes before it in the show, and in its season.
    before: i32,
    in_season: i32,
    season: i32,
}

/// A season in two parts and a pack of both.
struct TwoParts {
    first: Part,
    second: Part,
    pack: &'static str,
}

const MUSHOKU_TENSEI_2: TwoParts = TwoParts {
    first: Part {
        id: 146065,
        title: "Mushoku Tensei: Jobless Reincarnation Season 2",
        episodes: 12,
        before: 23,
        in_season: 0,
        season: 2,
    },
    second: Part {
        id: 166873,
        title: "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
        episodes: 12,
        before: 12,
        in_season: 12,
        season: 2,
    },
    pack: "[SubsPlease] Mushoku Tensei S2 (01-24) (1080p) [Batch]",
};
/// Its second part counts from another number in the show than in the season.
const RE_ZERO_2: TwoParts = TwoParts {
    first: Part {
        id: 108632,
        title: "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
        episodes: 13,
        before: 25,
        in_season: 0,
        season: 2,
    },
    second: Part {
        id: 119661,
        title: "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2",
        episodes: 12,
        before: 38,
        in_season: 13,
        season: 2,
    },
    pack: "[Group] Re Zero kara Hajimeru Isekai Seikatsu S2 (01-25) (1080p) [Batch]",
};

/// A first season. Nothing comes before its first part to count on from.
const EIGHTY_SIX: TwoParts = TwoParts {
    first: Part {
        id: 116589,
        title: "86: Eighty Six",
        episodes: 11,
        before: 0,
        in_season: 0,
        season: 1,
    },
    second: Part {
        id: 131586,
        title: "86: Eighty Six Part 2",
        episodes: 12,
        before: 11,
        in_season: 11,
        season: 1,
    },
    pack: "[SubsPlease] 86 - Eighty Six (01-23) (1080p) [Batch]",
};

/// Adds one of the two parts, the other its `relation`.
async fn add_part(rig: &Rig, own: Part, other: Part, relation: &str) -> i64 {
    let id = rig
        .series(own.id, own.title, own.episodes, "FINISHED")
        .await;
    let in_season = (own.in_season > 0).then_some(own.in_season);
    sqlx::query(
        "UPDATE series SET format = 'TV', cumulative_prior_episodes = ?, \
         cumulative_offset_known = 1, cumulative_offset_source = 'walk', \
         cumulative_offset_season = ?, cumulative_offset_season_prior = ? WHERE id = ?",
    )
    .bind(own.before)
    .bind(in_season.map(|_| own.season))
    .bind(in_season)
    .bind(id)
    .execute(&rig.db)
    .await
    .unwrap();
    cache_detail(
        rig,
        id,
        own.id,
        own.title,
        "TV",
        2023,
        (other.id, other.title, "TV", other.episodes, 2024, relation),
    )
    .await;
    let mut detail = ryokan::models::metadata_cache::get_by_series_id(&rig.db, id)
        .await
        .unwrap()
        .unwrap()
        .detail;
    detail.episodes = Some(own.episodes);
    ryokan::models::metadata_cache::upsert(&rig.db, id, own.id, None, &detail)
        .await
        .unwrap();
    id
}

/// The pack of both parts is the first one's, though a pack of an earlier
/// season and this one has the same numbers.
#[tokio::test]
async fn a_pack_of_a_season_in_two_entries_goes_to_the_first() {
    let TwoParts {
        first,
        second,
        pack,
    } = MUSHOKU_TENSEI_2;
    for (own, other, relation, taken) in [
        (first, second, "SEQUEL", true),
        (second, first, "PREQUEL", false),
    ] {
        let rig = Rig::new().await;
        add_part(&rig, own, other, relation).await;
        rig.serve(&[item(pack, &hash(0x77))]).await;
        rig.sync().await;
        let want: Vec<String> = taken.then(|| hash(0x77)).into_iter().collect();
        let decisions = rig.decisions().await;
        assert_eq!(rig.client.added(), want, "{}\n{decisions:#?}", own.title);
        assert_eq!(
            decisions
                .iter()
                .any(|d| d.contains("Holds earlier seasons too")),
            !taken,
            "{}\n{decisions:#?}",
            own.title
        );
    }
}

/// With both parts in the library it is still the first's, whichever was
/// added first, and only when the first wants it.
#[tokio::test]
async fn a_pack_of_both_parts_is_the_firsts_whichever_was_added_first() {
    for TwoParts {
        first,
        second,
        pack,
    } in [MUSHOKU_TENSEI_2, RE_ZERO_2, EIGHTY_SIX]
    {
        for second_added_first in [false, true] {
            for unmonitored in [None, Some(second.id), Some(first.id)] {
                let rig = Rig::new().await;
                let add_second = async || add_part(&rig, second, first, "PREQUEL").await;
                if second_added_first {
                    add_second().await;
                }
                let first_row = add_part(&rig, first, second, "SEQUEL").await;
                if !second_added_first {
                    add_second().await;
                }
                sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE anilist_id = ?")
                    .bind(unmonitored)
                    .execute(&rig.db)
                    .await
                    .unwrap();
                rig.serve(&[item(pack, &hash(0x78))]).await;
                rig.sync().await;

                let taken_for: Vec<i64> =
                    sqlx::query_scalar("SELECT series_id FROM grabbed_torrents")
                        .fetch_all(&rig.db)
                        .await
                        .unwrap();
                let want = if unmonitored == Some(first.id) {
                    vec![]
                } else {
                    vec![first_row]
                };
                let recorded: Vec<String> =
                    sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
                        .fetch_all(&rig.db)
                        .await
                        .unwrap();
                for list in recorded {
                    let episodes = serde_json::from_str::<Vec<i32>>(&list).unwrap();
                    let has_them = (1..=first.episodes).all(|n| episodes.contains(&n));
                    assert!(has_them, "{pack}: {episodes:?}");
                }
                let decisions = rig.decisions().await;
                assert_eq!(
                    taken_for, want,
                    "{pack}, second first: {second_added_first}, unmonitored: {unmonitored:?}\n{decisions:#?}"
                );
                assert_eq!(rig.client.added().len(), want.len());
            }
        }
    }
}

/// A title that gives the season and no range fits both parts alike. The files
/// say that the pack holds both, and nothing less is taken.
#[tokio::test]
async fn a_season_pack_with_no_range_is_the_firsts_when_its_files_are_both_parts() {
    let TwoParts { first, second, .. } = RE_ZERO_2;
    let title = "[Group] Re Zero kara Hajimeru Isekai Seikatsu S2 [BD 1080p] [Batch]";
    let files = |numbers| numbered("Re Zero - S02E", numbers, ".mkv");
    let second_from_one = [files(1..=13), numbered("Re Zero - S03E", 1..=12, ".mkv")].concat();
    for (n, (files, taken)) in (0x7a..).zip([
        (files(1..=25), true),
        (files(1..=13), false),
        (files(14..=25), false),
        (files(1..=12), false),
        (files(1..=24), false),
        (files(1..=26), false),
        (second_from_one, false),
    ]) {
        for second_added_first in [false, true] {
            let rig = Rig::new().await;
            let mut ids = vec![];
            for is_first in [!second_added_first, second_added_first] {
                let (own, other, relation) = if is_first {
                    (first, second, "SEQUEL")
                } else {
                    (second, first, "PREQUEL")
                };
                let id = add_part(&rig, own, other, relation).await;
                ids.extend(is_first.then_some(id));
            }
            sync_pack(&rig, title, &hash(n), &files).await;
            let taken_for: Vec<i64> = sqlx::query_scalar("SELECT series_id FROM grabbed_torrents")
                .fetch_all(&rig.db)
                .await
                .unwrap();
            let want = if taken { ids } else { vec![] };
            let decisions = rig.decisions().await;
            let case = format!("{} files, second first: {second_added_first}", files.len());
            assert_eq!(taken_for, want, "{case}\n{decisions:#?}");
            assert!(
                taken || decisions[0].contains("as well, also in the library"),
                "{case}\n{decisions:#?}"
            );
        }
    }

    // autobrr's push asks the same.
    let rig = Rig::new().await;
    add_part(&rig, first, second, "SEQUEL").await;
    add_part(&rig, second, first, "PREQUEL").await;
    Mock::given(method("GET"))
        .and(path("/t/pushed-both.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent_of(title, &files(1..=25))))
        .mount(&rig.mock)
        .await;
    let link = format!("{}/t/pushed-both.torrent", rig.mock.uri());
    let cfg = config::Config::default();
    let pushed = ryokan::services::rss::judge_push(&rig.state, &cfg, title, "", &link, 0, None)
        .await
        .map(|grab| grab.series.anilist_id);
    assert_eq!(pushed, Ok(first.id));
}
