//! A release of another show of the library series' name (a later one, by
//! its year, or a sequel, by the words after the name) through the whole
//! RSS sync loop (`services::rss::sync_once`), with the series read out of
//! the metadata caches as in production. The titles are real
//! (Nyaa, December 2026): the 2023 Pocket Monsters series numbers its
//! episodes into the 1997 series' 276.

use async_trait::async_trait;
use ryokan::models::direct_rss_feeds::{self, DirectRssFeedForm};
use ryokan::models::{grabbed_torrents, rss};
use ryokan::services::anilist::AnimeDetail;
use ryokan::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
};
use ryokan::services::rss::{SyncSummary, match_library_title, sync_once};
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
/// Packs of three Pocket Monsters series, none with a year: the words after
/// the bracketed name say which one it is.
const DIAMOND_PEARL_PACK: &str = "[SOSSubs] Pocket Monsters (Pokemon) - Full Diamond & Pearl (Eps 1-193 + Movies 10-23 + Specials and Bonus Content) ENG SOFTSUB";
const ADVANCED_PACK: &str = "[SOSSubs] Pocket Monsters (Pokemon) - Full Advanced Generation Series (Eps 1-192 + Movies 6-9 + Specials and Bonus Content) SOFTSUB";
const OWN_PACK: &str =
    "[SOSSubs] Pocket Monsters (Pokemon) - Indigo League (Eps 01-82 + Movie 01, 20 & 21) HARDSUB";
/// The 2026 Keroro remake's episode 11 as groups title it, with its year
/// and without.
const REMAKE_DATED: &str = "[SubsPlease] Keroro Gunsou (2026) - 11 (1080p) [C54BEC78].mkv";
const REMAKE_BARE: &str = "[Doomdos] - Keroro Gunsou - S01E11 [1080p IQ WEB-DL] [Keroro]";

/// Three seasons of the 2019 Fruits Basket, whose first season AniList
/// has as an alternative of the 2001 series.
const REMAKE_PACK: &str = "[sekkusu&ok] Fruits Basket (2019) S1 & S2 & S3 (The Final) - [Multi-Subs + VOSTFR] [1080p WEB-DL]";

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
            let title = title.replace('&', "&amp;");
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
/// add's hydration leaves it. With no episode count it is on the air,
/// episode 163 next.
async fn seed_cached(
    db: &sqlx::SqlitePool,
    id: i64,
    (romaji, english): (&str, &str),
    episodes: impl Into<Option<i32>>,
    (start, end): (i32, impl Into<Option<i32>>),
) -> i64 {
    let (episodes, end) = (episodes.into(), end.into());
    let (status, status_display) = match episodes {
        Some(_) => ("FINISHED", "Finished"),
        None => ("RELEASING", "Releasing"),
    };
    let series_id = seed_series(db, id, romaji).await;
    sqlx::query(
        "UPDATE series SET title_english = ?, format = 'TV', status = ?, episodes = ?, \
         season_year = ?, end_year = ?, monitor_mode = 'all' WHERE id = ?",
    )
    .bind(english)
    .bind(status)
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
        status: status.into(),
        status_display: status_display.into(),
        episodes,
        duration: Some(24),
        season: String::new(),
        season_year: Some(start),
        end_year: end,
        is_adult: false,
        description: String::new(),
        genres: vec![],
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: episodes.is_none().then_some(163),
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

/// The cached relation of a series to its remake.
async fn relate_remake(db: &sqlx::SqlitePool, original: i64, remake: i64, title: &str, year: i32) {
    let remake = (remake, (title, ""), "TV", None, year);
    relate(db, original, "ALTERNATIVE", remake).await;
}

/// A cached relation: `to` (its id, romaji and English titles, format,
/// episodes and year) is `from`'s `relation`.
async fn relate(
    db: &sqlx::SqlitePool,
    from: i64,
    relation: &str,
    to: (i64, (&str, &str), &str, Option<i32>, i32),
) {
    let (id, (romaji, english), format, episodes, year) = to;
    sqlx::query(
        "INSERT INTO provider_relations_cache (provider_id, related_provider_id, relation_type, \
         title_romaji, title_english, format, episodes, season_year, media_type) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'ANIME')",
    )
    .bind(from)
    .bind(id)
    .bind(relation)
    .bind(romaji)
    .bind(english)
    .bind(format)
    .bind(episodes)
    .bind(year)
    .execute(db)
    .await
    .unwrap();
}

/// The 1997 series' sequels in the relation cache, as the walk an add
/// starts leaves them.
async fn relate_sequels(db: &sqlx::SqlitePool) {
    for (from, to, romaji, english, episodes, year) in [
        (
            527,
            1564,
            "Pocket Monsters Advanced Generation",
            "Pokémon: Advanced",
            192,
            2002,
        ),
        (
            1564,
            1565,
            "Pocket Monsters Diamond & Pearl",
            "Pokémon the Series: Diamond and Pearl",
            191,
            2006,
        ),
    ] {
        sqlx::query(
            "INSERT INTO provider_relations_cache (provider_id, related_provider_id,              relation_type, title_romaji, title_english, format, status, episodes, season_year,              media_type) VALUES (?, ?, 'SEQUEL', ?, ?, 'TV', 'FINISHED', ?, ?, 'ANIME')",
        )
        .bind(from)
        .bind(to)
        .bind(romaji)
        .bind(english)
        .bind(episodes)
        .bind(year)
        .execute(db)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_series_with_no_files_takes_no_pack_named_after_its_sequel() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let original = seed_cached(&db, 527, ("Pocket Monsters", "Pokémon"), 276, (1997, 2002)).await;
    relate_sequels(&db).await;

    let (summary, hashes, decisions) =
        sync(&db, &[DIAMOND_PEARL_PACK, ADVANCED_PACK, OWN_PACK]).await;

    assert_eq!(hashes, [hash(3)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].series_id, original);
    let mut episodes = pending[0].episode_numbers.clone();
    episodes.sort_unstable();
    assert_eq!(episodes, (1..=82).collect::<Vec<i32>>());
    for (title, sequel) in [
        (DIAMOND_PEARL_PACK, "Pocket Monsters Diamond & Pearl"),
        (ADVANCED_PACK, "Pocket Monsters Advanced Generation"),
    ] {
        let decision = decisions
            .iter()
            .find(|d| d.title == title)
            .unwrap_or_else(|| panic!("no decision for {title}: {decisions:#?}"));
        assert_eq!(decision.decision, "rejected");
        assert!(
            decision
                .reason
                .starts_with(&format!("Looks like {sequel} (names_fully: ")),
            "{}",
            decision.reason
        );
    }
}

#[tokio::test]
async fn a_pack_named_after_a_sequel_in_the_library_is_not_the_originals() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    seed_cached(&db, 527, ("Pocket Monsters", "Pokémon"), 276, (1997, 2002)).await;
    let sequel = seed_cached(
        &db,
        1564,
        ("Pocket Monsters Advanced Generation", "Pokémon: Advanced"),
        192,
        (2002, 2006),
    )
    .await;
    relate_sequels(&db).await;

    let (summary, _, decisions) = sync(&db, &[ADVANCED_PACK]).await;

    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert!(
        pending.iter().all(|grab| grab.series_id == sequel),
        "{summary:?}\n{decisions:#?}"
    );
}

/// The mirror of the first test: here the year is on the series, and the
/// release has none. AniList links the 2023 series to no older one.
#[tokio::test]
async fn a_series_titled_with_a_year_takes_no_pack_of_the_older_ones() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let horizons = seed_cached(
        &db,
        158871,
        ("Pocket Monsters (2023)", "Pokémon Horizons: The Series"),
        None,
        (2023, None),
    )
    .await;
    sqlx::query(
        "INSERT INTO provider_relations_cache (provider_id, related_provider_id, relation_type, \
         title_romaji, title_english, format, status, episodes, season_year, media_type) \
         VALUES (158871, 162147, 'SPIN_OFF', 'Pokémon Concierge', 'Pokémon Concierge', 'ONA', \
         'FINISHED', 8, 2023, 'ANIME')",
    )
    .execute(&db)
    .await
    .unwrap();

    let (summary, hashes, decisions) = sync(
        &db,
        &[DIAMOND_PEARL_PACK, ADVANCED_PACK, OWN_PACK, WEEKLY, BATCH],
    )
    .await;

    // Its own episode and its own pack are still grabbed, and only those.
    assert_eq!(hashes, [hash(4), hash(5)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert!(pending.iter().all(|grab| grab.series_id == horizons));
    for (title, show) in [
        (DIAMOND_PEARL_PACK, "Pocket Monsters Full Diamond & Pearl"),
        (
            ADVANCED_PACK,
            "Pocket Monsters Full Advanced Generation Series",
        ),
        (OWN_PACK, "Pocket Monsters Indigo League"),
    ] {
        let decision = decisions
            .iter()
            .find(|d| d.title == title)
            .unwrap_or_else(|| panic!("no decision for {title}: {decisions:#?}"));
        assert_eq!(decision.decision, "rejected");
        assert!(
            decision
                .reason
                .starts_with(&format!("Looks like {show} (names_fully: ")),
            "{}",
            decision.reason
        );
    }
}

#[tokio::test]
async fn an_ended_series_takes_nothing_of_a_remake_on_the_air() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    seed_cached(&db, 516, ("Keroro Gunsou", "Sgt. Frog"), 358, (2004, 2011)).await;
    let remake = (216557, ("Keroro Gunsou☆", "KERORO☆"), "TV", None, 2026);
    relate(&db, 516, "ALTERNATIVE", remake).await;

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
    let titles = (remake.as_str(), "Rurouni Kenshin (2023)");
    let remake = (142877, titles, "TV", None, 2023);
    relate(&db, 45, "ALTERNATIVE", remake).await;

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

#[tokio::test]
async fn an_ended_series_takes_nothing_of_a_remake_only_its_films_lead_to() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let titles = ("Kenpuu Denki Berserk", "Berserk");
    let original = seed_cached(&db, 33, titles, 25, (1997, 1998)).await;
    // As AniList has them: the 2016 series follows the last of the films
    // that retell the 1997 one.
    let film = "Berserk: Ougon Jidai-hen III - Kourin";
    for (from, relation, to) in [
        (
            33,
            "ALTERNATIVE",
            (12115, (film, ""), "MOVIE", Some(1), 2013),
        ),
        (
            12115,
            "SEQUEL",
            (21560, ("Berserk", "Berserk (2016)"), "TV", Some(12), 2016),
        ),
        (
            21560,
            "SEQUEL",
            (97643, ("Berserk 2", "Berserk 2"), "TV", Some(12), 2017),
        ),
    ] {
        relate(&db, from, relation, to).await;
    }

    let first = "[HorribleSubs] Berserk - 05 [720p].mkv";
    // The 2017 season, numbered on from the 2016 one.
    let second = "[HorribleSubs] Berserk - 17 [720p].mkv";
    let own = "[Group] Kenpuu Denki Berserk - 06 [480p]";
    let (summary, hashes, decisions) = sync(&db, &[first, second, own]).await;

    assert_eq!(hashes, [hash(3)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].series_id, original);
    assert_eq!(pending[0].episode_numbers, [6]);
    for title in [first, second] {
        let decision = decisions
            .iter()
            .find(|d| d.title == title)
            .unwrap_or_else(|| panic!("no decision for {title}"));
        assert_eq!(decision.decision, "rejected");
        let why = "Could be Berserk (2016), a later show of the same name";
        assert!(decision.reason.starts_with(why), "{}", decision.reason);
    }
}

#[tokio::test]
async fn an_ended_series_takes_no_pack_of_its_remakes_seasons() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let original = seed_cached(
        &db,
        120,
        ("Fruits Basket", "Fruits Basket"),
        26,
        (2001, 2001),
    )
    .await;
    relate_remake(&db, 120, 105334, "Fruits Basket: 1st Season", 2019).await;
    let own = "[Group] Fruits Basket (2001) S1 [480p] [Batch]";

    // The Search page links no grab of it to the 2001 series, whose
    // episodes the import would replace.
    let link = async |title| match_library_title(&db, title, true).await.map(|m| m.0.id);
    assert_eq!(link(REMAKE_PACK).await, None);
    assert_eq!(link(own).await, Some(original));

    let (summary, hashes, decisions) = sync(&db, &[REMAKE_PACK, own]).await;

    assert_eq!(hashes, [hash(2)], "{summary:?}\n{decisions:#?}");
    let decision = decisions.iter().find(|d| d.title == REMAKE_PACK).unwrap();
    assert!(
        decision
            .reason
            .starts_with("Looks like Fruits Basket: 1st Season (structure: "),
        "{}",
        decision.reason
    );
}

#[tokio::test]
async fn the_remake_in_the_library_takes_the_pack_of_its_seasons() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    seed_cached(
        &db,
        120,
        ("Fruits Basket", "Fruits Basket"),
        26,
        (2001, 2001),
    )
    .await;
    let remake = seed_cached(
        &db,
        105334,
        ("Fruits Basket: 1st Season", "Fruits Basket (2019)"),
        25,
        (2019, 2019),
    )
    .await;
    relate_remake(&db, 120, 105334, "Fruits Basket: 1st Season", 2019).await;

    let (summary, hashes, decisions) = sync(&db, &[REMAKE_PACK]).await;

    assert_eq!(hashes, [hash(1)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].series_id, remake);
}

#[tokio::test]
async fn an_ended_series_takes_no_pack_of_a_later_series_on_its_chain() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    // AniList has the 1979 series as the 1973 one's sequel.
    seed_cached(&db, 501, ("Doraemon", "Doraemon"), 26, (1973, 1973)).await;
    let later = (2471, ("Doraemon (1979)", ""), "TV", None, 1979);
    relate(&db, 501, "SEQUEL", later).await;

    let pack = "Doraemon (1979) - S01-S04 - Hindi+Tamil+Telugu dub (India) [ATTKC]";
    let (summary, hashes, decisions) = sync(&db, &[pack]).await;

    assert!(hashes.is_empty(), "{summary:?}\n{decisions:#?}");
    assert!(
        decisions[0]
            .reason
            .starts_with("Looks like Doraemon (1979) (structure: "),
        "{}",
        decisions[0].reason
    );
}
