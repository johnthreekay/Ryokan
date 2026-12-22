//! What the RSS sync (`services::rss::sync_once`) takes and leaves, driven
//! through a real direct feed and a recording download client: monitoring,
//! what is already downloading, the blocklist, and the search's own
//! eligibility rules. Nyaa's own feed is off in the seeded config.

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

/// `sync_once` takes the process-wide `RSS_SYNC_LOCK` with `try_lock`;
/// tests sharing a process (plain `cargo test`) hold this while they sync.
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

    rig.serve(&[item("[GroupB] DEATH NOTE - 11 (BD 1080p).mkv", &hash(0x12))])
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
            .any(|d| d.contains("- 08") && d.contains("error: The release's download link")),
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
async fn a_missing_episode_is_not_filled_with_the_dub_when_subs_are_preferred() {
    let media_root = tempfile::tempdir().unwrap();
    let subs = item(EXPLORER_SUBSPLEASE, &hash(0xa0));
    let dual = item(EXPLORER_OTHERS[2].0, &hash(0xa3));
    let dub = item(EXPLORER_DUB, &hash(0xa4));

    // Whatever else is on offer is taken before the dub, with no Custom
    // Formats to tell them apart: a subbed release, or on a tie the one
    // that has the original audio too.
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

    // Alone it is still taken: the setting scores and filters nothing.
    let rig = explorer_rig(media_root.path()).await;
    rig.serve(std::slice::from_ref(&dub)).await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0xa4)]);

    // And for someone who prefers dubs it wins.
    let rig = explorer_rig(media_root.path()).await;
    let mut cfg = config::get_config(&rig.db).await.unwrap().unwrap();
    cfg.prefer_subs = false;
    config::save_config(&rig.db, &cfg).await.unwrap();
    rig.serve(&[subs, dub]).await;
    rig.sync().await;
    assert_eq!(rig.client.added(), vec![hash(0xa4)]);
}

// ── Hashes and Usenet ────────────────────────────────────────────────

/// A feed item whose only download is `url` (no hash, no magnet).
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
    ryokan::models::grabbed_torrents::mark_failed_with_reason(&rig.db, grab, "client_error")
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

// ── A title another entry can claim ──────────────────────────────────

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
    related: (i64, &str, &str, i32, i32, &str),
) {
    use ryokan::services::anilist::{AnimeDetail, RelatedEntry};
    let (rel_id, rel_title, rel_format, rel_episodes, rel_year, relation) = related;
    let detail = AnimeDetail {
        is_adult: false,
        id: anilist_id,
        id_mal: None,
        title_romaji: title.to_string(),
        title_english: title.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: format.to_string(),
        status: "FINISHED".to_string(),
        status_display: String::new(),
        episodes: Some(1),
        duration: None,
        season: String::new(),
        season_year: Some(year),
        end_year: Some(year),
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
            id: rel_id,
            id_mal: None,
            title_romaji: rel_title.to_string(),
            title_english: rel_title.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: rel_format.to_string(),
            status: "FINISHED".to_string(),
            status_display: String::new(),
            episodes: Some(rel_episodes),
            relation_type: relation.to_string(),
            season_year: Some(rel_year),
            media_type: "ANIME".to_string(),
        }],
    };
    ryokan::models::metadata_cache::upsert(&rig.db, series_id, anilist_id, None, &detail)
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
