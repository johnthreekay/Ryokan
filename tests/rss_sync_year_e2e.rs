//! A release dated after the library series of its name had ended, through
//! the whole RSS sync loop (`services::rss::sync_once`), with the series
//! read out of the metadata caches as in production. The titles are real
//! (Nyaa, December 2026): the 2023 Pocket Monsters series numbers its
//! episodes into the 1997 series' 276.

use async_trait::async_trait;
use ryokan::models::direct_rss_feeds::{self, DirectRssFeedForm};
use ryokan::models::{grabbed_torrents, rss};
use ryokan::services::anilist::AnimeDetail;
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

const WEEKLY: &str = "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]";
const BATCH: &str = "[Some-Stuffs] Pocket Monsters (2023) 137-150 (1080p) [Mini-Batch]";
const OWN: &str = "[Group] Pocket Monsters - 160 [480p]";
/// The 2026 Keroro remake's episode 11 as groups title it, with its year
/// and without.
const REMAKE_DATED: &str = "[SubsPlease] Keroro Gunsou (2026) - 11 (1080p) [C54BEC78].mkv";
const REMAKE_BARE: &str = "[Doomdos] - Keroro Gunsou - S01E11 [1080p IQ WEB-DL] [Keroro]";

struct RecordingClient {
    hashes: Mutex<Vec<String>>,
}

#[async_trait]
impl DownloadClient for RecordingClient {
    async fn test(&self) -> Result<String, String> {
        Ok("mock".into())
    }
    async fn add_torrent(&self, _url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        self.hashes.lock().unwrap().push(info_hash.to_string());
        Ok(AddOutcome::Added)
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
        Ok(vec![])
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
}

fn hash(n: usize) -> String {
    format!("{n:040x}")
}

fn feed_body(titles: &[&str]) -> String {
    let items: String = titles
        .iter()
        .enumerate()
        .map(|(n, title)| {
            let hash = hash(n + 1);
            format!(
                "<item><title>{title}</title><link>https://feed.example/view/{n}</link>\
                 <guid>guid-{n}</guid>\
                 <nyaa:magneturi>magnet:?xt=urn:btih:{hash}</nyaa:magneturi>\
                 <nyaa:infohash>{hash}</nyaa:infohash></item>"
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel>{items}</channel></rss>"#
    )
}

/// A monitored library series with its AniList detail cached, as the
/// add's hydration leaves it.
async fn seed_cached(
    db: &sqlx::SqlitePool,
    id: i64,
    (romaji, english): (&str, &str),
    episodes: i32,
    (start, end): (i32, i32),
) -> i64 {
    let series_id = seed_series(db, id, romaji).await;
    sqlx::query(
        "UPDATE series SET title_english = ?, format = 'TV', status = 'FINISHED', episodes = ?, \
         season_year = ?, end_year = ?, monitor_mode = 'all' WHERE id = ?",
    )
    .bind(english)
    .bind(episodes)
    .bind(start)
    .bind(end)
    .bind(series_id)
    .execute(db)
    .await
    .unwrap();
    let detail = AnimeDetail {
        id,
        id_mal: None,
        title_romaji: romaji.into(),
        title_english: english.into(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: "Finished".into(),
        episodes: Some(episodes),
        duration: Some(24),
        season: String::new(),
        season_year: Some(start),
        end_year: Some(end),
        is_adult: false,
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
    ryokan::models::metadata_cache::upsert(db, series_id, id, None, &detail)
        .await
        .unwrap();
    series_id
}

async fn sync(
    db: &sqlx::SqlitePool,
    titles: &[&str],
) -> (SyncSummary, Vec<String>, Vec<rss::RssDecision>) {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(feed_body(titles))
                .insert_header("content-type", "application/rss+xml"),
        )
        .mount(&mock)
        .await;
    ryokan::models::config::save_config(
        db,
        &ryokan::models::config::Config {
            rss_enabled: false,
            ..Default::default()
        },
    )
    .await
    .expect("seed config with the Nyaa feed off");
    direct_rss_feeds::insert(
        db,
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
    let client = Arc::new(RecordingClient {
        hashes: Mutex::new(Vec::new()),
    });
    let state = build_test_app_state(db.clone(), Some(client.clone() as Arc<dyn DownloadClient>));
    let summary = sync_once(&state, "manual").await.expect("sync runs");
    let hashes = client.hashes.lock().unwrap().clone();
    let decisions = rss::recent_decisions(db, 20).await.unwrap();
    (summary, hashes, decisions)
}

#[tokio::test]
async fn an_ended_series_takes_nothing_of_a_later_show_of_its_name() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let original = seed_cached(&db, 527, ("Pocket Monsters", "Pokémon"), 276, (1997, 2002)).await;

    let (summary, hashes, decisions) = sync(&db, &[WEEKLY, BATCH, OWN]).await;

    // Its own release is still grabbed, and only that.
    assert_eq!(hashes, [hash(3)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].series_id, original);
    assert_eq!(pending[0].episode_numbers, [160]);
    for title in [WEEKLY, BATCH] {
        let decision = decisions
            .iter()
            .find(|d| d.title == title)
            .unwrap_or_else(|| panic!("no decision for {title}"));
        assert_eq!(decision.decision, "rejected");
        assert!(
            decision
                .reason
                .starts_with("Looks like Pocket Monsters (2023) (structure: "),
            "{}",
            decision.reason
        );
    }
}

#[tokio::test]
async fn the_later_show_in_the_library_takes_its_own_releases() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    seed_cached(&db, 527, ("Pocket Monsters", "Pokémon"), 276, (1997, 2002)).await;
    let horizons = seed_cached(
        &db,
        158871,
        ("Pocket Monsters (2023)", "Pokémon Horizons: The Series"),
        162,
        (2023, 2026),
    )
    .await;

    let (summary, hashes, decisions) = sync(&db, &[WEEKLY]).await;

    assert_eq!(hashes, [hash(1)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].series_id, horizons);
    assert_eq!(pending[0].episode_numbers, [161]);
}

/// The 1994 show's episode 5 still downloading keeps none of the 2026
/// show's out.
#[tokio::test]
async fn a_remakes_weekly_is_taken_while_the_original_downloads_the_same_number() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let original = seed_cached(
        &db,
        435,
        ("Mahou Kishi Rayearth", "Magic Knight Rayearth"),
        20,
        (1994, 1995),
    )
    .await;
    let remake = seed_cached(
        &db,
        178868,
        (
            "Mahou Kishi Rayearth (2026)",
            "Magic Knight Rayearth (2026)",
        ),
        12,
        (2026, 2026),
    )
    .await;
    grabbed_torrents::record_grab(
        &db,
        &hash(0x99),
        "[Mokona]_Mahou_Kishi_Rayearth_05[DVD]",
        original,
        &[5],
        false,
    )
    .await
    .unwrap()
    .expect("recorded");

    let weekly = "[SubsPlease] Magic Knight Rayearth (2026) - 05 (1080p) [D91F3830].mkv";
    let (summary, hashes, decisions) = sync(&db, &[weekly]).await;

    assert_eq!(hashes, [hash(1)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    let grab = pending.iter().find(|g| g.hash == hash(1)).unwrap();
    assert_eq!(
        (grab.series_id, &grab.episode_numbers[..]),
        (remake, &[5][..])
    );
}

/// The cached relation of a series to its remake.
async fn relate_remake(
    db: &sqlx::SqlitePool,
    original: i64,
    remake: i64,
    (romaji, english): (&str, &str),
    year: i32,
) {
    sqlx::query(
        "INSERT INTO provider_relations_cache (provider_id, related_provider_id, relation_type, \
         title_romaji, title_english, format, status, season_year, media_type) \
         VALUES (?, ?, 'ALTERNATIVE', ?, ?, 'TV', 'RELEASING', ?, 'ANIME')",
    )
    .bind(original)
    .bind(remake)
    .bind(romaji)
    .bind(english)
    .bind(year)
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn an_ended_series_takes_nothing_of_a_remake_on_the_air() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    seed_cached(&db, 516, ("Keroro Gunsou", "Sgt. Frog"), 358, (2004, 2011)).await;
    relate_remake(&db, 516, 216557, ("Keroro Gunsou☆", "KERORO☆"), 2026).await;

    let own = "[Group] Keroro Gunsou (2004) - 12 [480p]";
    let (summary, hashes, decisions) = sync(&db, &[REMAKE_DATED, REMAKE_BARE, own]).await;

    assert_eq!(hashes, [hash(3)], "{summary:?}\n{decisions:#?}");
    for (title, reason) in [
        (REMAKE_DATED, "Looks like Keroro Gunsou☆ (structure: "),
        (
            REMAKE_BARE,
            "Could be Keroro Gunsou☆ (2026), a later show of the same name",
        ),
    ] {
        let decision = decisions
            .iter()
            .find(|d| d.title == title)
            .unwrap_or_else(|| panic!("no decision for {title}"));
        assert_eq!(decision.decision, "rejected");
        assert!(decision.reason.starts_with(reason), "{}", decision.reason);
    }
}

#[tokio::test]
async fn an_ended_series_takes_nothing_of_a_remakes_first_season() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let name = "Rurouni Kenshin: Meiji Kenkaku Romantan";
    seed_cached(&db, 45, (name, "Rurouni Kenshin"), 94, (1996, 1998)).await;
    let remake = format!("{name} (2023)");
    relate_remake(&db, 45, 142877, (&remake, "Rurouni Kenshin (2023)"), 2023).await;

    let remakes = [
        "Rurouni Kenshin S01E21 Meiji Swordsman Romantic Story Act Zero Part Two 1080p CR WEB-DL AAC2.0 H 264-VARYG (Rurouni Kenshin: Meiji Kenkaku Romantan, Dual-Audio, Multi-Subs)",
        "Rurouni Kenshin - Meiji Kenkaku Romantan - S01E24 - MULTi 1080p WEB x264 -NanDesuKa (CR).mkv (Japanese, Spanish, Portuguese, English, Hindi Dubs)",
    ];
    let own = "[Group] Rurouni Kenshin (1996) - 25 [480p]";
    let (summary, hashes, decisions) = sync(&db, &[remakes[0], remakes[1], own]).await;

    assert_eq!(hashes, [hash(3)], "{summary:?}\n{decisions:#?}");
    for title in remakes {
        let decision = decisions
            .iter()
            .find(|d| d.title == title)
            .unwrap_or_else(|| panic!("no decision for {title}"));
        assert_eq!(decision.decision, "rejected");
        let reason = "Could be Rurouni Kenshin: Meiji Kenkaku Romantan (2023), a later show";
        assert!(decision.reason.starts_with(reason), "{}", decision.reason);
    }
}
