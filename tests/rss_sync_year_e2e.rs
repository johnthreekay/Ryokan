//! A release of another show of the library series' name (a later one, by
//! its year, or a sequel, by the words after the name) through the whole
//! RSS sync loop (`services::rss::sync_once`), with the series read out of
//! the metadata caches as in production. The titles are real
//! (Nyaa, December 2026): the 2023 Pocket Monsters series numbers its
//! episodes into the 1997 series' 276, and the 2005 Doraemon began in the
//! year the 1979 one ended. Titles by `[Group]` are made up.

use async_trait::async_trait;
use ryokan::models::direct_rss_feeds::{self, DirectRssFeedForm};
use ryokan::models::{grabbed_torrents, rss};
use ryokan::services::anibridge;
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
/// The 2019 series, whose first 136 numbers the 2023 one has as well.
const PACK_2019: &str = "[Pokefans] Pocket Monsters (2019) 01-40";
const MINI_BATCH_2019: &str = "[Some-Stuffs] Pocket Monsters (2019) (1080p) 071-136 [Mini-Batch] (PM19 | PM2019 | Pokemon 2019 | Pokémon Journeys The Series)";
const EPISODE_1997: &str = "Pocket Monsters (1997) [TSHS] episode 072 [BF917360].mp4";
const EARLY_2023: &str = "[Some-Stuffs] Pocket Monsters (2023) 005 (1080p)";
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
        url: &str,
        hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        self.add_torrent(url, hash).await?;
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

/// A feed's releases by title, each with the day it was posted when the feed
/// gives one.
fn feed_body(releases: &[(&str, Option<&str>)]) -> String {
    let items: String = releases
        .iter()
        .enumerate()
        .map(|(n, (title, posted))| {
            let hash = hash(n + 1);
            let title = title.replace('&', "&amp;");
            let posted = posted.map_or(String::new(), |day| format!("<pubDate>{day}</pubDate>"));
            format!(
                "<item><title>{title}</title><link>https://feed.example/view/{n}</link>\
                 <guid>guid-{n}</guid>{posted}\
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
/// add's hydration leaves it. One with no end year is on the air: `episodes`
/// have aired, and their count isn't known.
async fn seed_cached(
    db: &sqlx::SqlitePool,
    id: i64,
    (romaji, english): (&str, &str),
    episodes: i32,
    (start, end): (i32, impl Into<Option<i32>>),
) -> i64 {
    let end = end.into();
    let (status, count, next) = match end {
        Some(_) => ("FINISHED", Some(episodes), None),
        None => ("RELEASING", None, Some(episodes + 1)),
    };
    let series_id = seed_series(db, id, romaji).await;
    sqlx::query(
        "UPDATE series SET title_english = ?, format = 'TV', status = ?, episodes = ?, \
         season_year = ?, end_year = ?, monitor_mode = 'all' WHERE id = ?",
    )
    .bind(english)
    .bind(status)
    .bind(count)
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
        status_display: String::new(),
        episodes: count,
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
        next_airing_episode: next,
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
    let undated: Vec<_> = titles.iter().map(|title| (*title, None)).collect();
    sync_dated(db, &undated).await
}

async fn sync_dated(
    db: &sqlx::SqlitePool,
    releases: &[(&str, Option<&str>)],
) -> (SyncSummary, Vec<String>, Vec<rss::RssDecision>) {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(feed_body(releases))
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

/// The cached relation of a series to a later show of its name.
async fn relate_later(
    db: &sqlx::SqlitePool,
    original: i64,
    relation: &str,
    (later, title, year): (i64, &str, i32),
) {
    relate(
        db,
        original,
        relation,
        (later, (title, ""), "TV", None, year),
    )
    .await;
}

/// Nothing in a new release of the bare name says which of the two it is, so
/// neither takes it, whichever was added first.
#[tokio::test]
async fn a_bare_name_two_library_shows_have_is_neithers() {
    let _serial = SYNC_SERIAL.lock().await;
    for newest_first in [true, false] {
        let db = in_memory_pool().await;
        let original = ("Pocket Monsters", "Pokémon");
        let (of_1997, of_2023) = if newest_first {
            let of_2023 = seed_2023(&db).await;
            let of_1997 = seed_cached(&db, 527, original, 276, (1997, 2002)).await;
            (of_1997, of_2023)
        } else {
            let of_1997 = seed_cached(&db, 527, original, 276, (1997, 2002)).await;
            (of_1997, seed_2023(&db).await)
        };
        let of_the_year = "[Group] Pocket Monsters (1997) - 121 [480p]";
        let (summary, _, decisions) =
            sync(&db, &["[Group] Pocket Monsters - 120", WEEKLY, of_the_year]).await;
        let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        let mut taken: Vec<(String, i64)> = pending
            .iter()
            .map(|grab| (grab.hash.clone(), grab.series_id))
            .collect();
        taken.sort_unstable();
        assert_eq!(
            taken,
            [(hash(2), of_2023), (hash(3), of_1997)],
            "{summary:?}\n{decisions:#?}"
        );
        let bare = decisions
            .iter()
            .find(|d| d.title == "[Group] Pocket Monsters - 120")
            .expect("a decision on the bare name");
        assert!(
            bare.reason
                .starts_with("Could be Pocket Monsters (2023), a later show of the same name"),
            "{}",
            bare.reason
        );
    }
}

/// Posted before the later show began, the bare name is taken for the
/// original's. A feed made from a search lists such releases for years.
#[tokio::test]
async fn a_bare_name_posted_before_the_later_show_is_the_originals() {
    let _serial = SYNC_SERIAL.lock().await;
    let old = "[animeisdead] Pocket Monsters - 001 [0200E555]";
    let since = "Pocket Monsters - 031 - Digder ga ippai! [v2-RAW-WinxBloom1980][664D0050].mp4";
    let releases = [
        (old, Some("Thu, 01 Mar 2018 12:00:00 -0000")),
        (since, Some("Sun, 22 Sep 2024 12:00:00 -0000")),
    ];
    for newest_first in [true, false] {
        let db = in_memory_pool().await;
        let of_1997 = if newest_first {
            seed_2023(&db).await;
            seed_1997(&db).await
        } else {
            let of_1997 = seed_1997(&db).await;
            seed_2023(&db).await;
            of_1997
        };
        let (summary, hashes, decisions) = sync_dated(&db, &releases).await;
        assert_eq!(hashes, [hash(1)], "{summary:?}\n{decisions:#?}");
        let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        assert_eq!(pending[0].series_id, of_1997);
        assert_eq!(pending[0].episode_numbers, [1]);
        let left = decisions.iter().find(|d| d.title == since).unwrap();
        let why = "Could be Pocket Monsters (2023), a later show of the same name";
        assert!(left.reason.starts_with(why), "{}", left.reason);
    }

    // Before the 2019 series began it is not that one's either.
    let db = in_memory_pool().await;
    seed_2019(&db).await;
    seed_2023(&db).await;
    let (_, hashes, decisions) = sync_dated(&db, &releases).await;
    assert!(hashes.is_empty(), "{decisions:#?}");
}

/// With one of the two in the library there is no choice to make.
#[tokio::test]
async fn a_bare_name_one_library_show_has_is_its() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let of_2023 = seed_2023(&db).await;
    let (summary, hashes, decisions) = sync(&db, &["[Group] Pocket Monsters - 120"]).await;
    assert_eq!(hashes, [hash(1)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert_eq!(pending[0].series_id, of_2023);
}

async fn seed_1997(db: &sqlx::SqlitePool) -> i64 {
    seed_cached(db, 527, ("Pocket Monsters", "Pokémon"), 276, (1997, 2002)).await
}
/// The 2023 and the 2019 series, each titled with its year. AniList links
/// neither to the other.
async fn seed_2023(db: &sqlx::SqlitePool) -> i64 {
    let titles = ("Pocket Monsters (2023)", "Pokémon Horizons: The Series");
    seed_cached(db, 158871, titles, 160, (2023, None)).await
}
async fn seed_2019(db: &sqlx::SqlitePool) -> i64 {
    let titles = ("Pocket Monsters (2019)", "Pokémon Journeys: The Series");
    seed_cached(db, 112153, titles, 136, (2019, 2022)).await
}

#[tokio::test]
async fn a_series_titled_with_a_year_takes_nothing_of_the_one_titled_with_another() {
    let _serial = SYNC_SERIAL.lock().await;
    let titles = [PACK_2019, MINI_BATCH_2019, EARLY_2023, WEEKLY];
    for of_2023 in [true, false] {
        let db = in_memory_pool().await;
        let (tracked, own) = if of_2023 {
            (seed_2023(&db).await, [hash(3), hash(4)])
        } else {
            (seed_2019(&db).await, [hash(1), hash(2)])
        };
        let (summary, mut hashes, decisions) = sync(&db, &titles).await;
        hashes.sort_unstable();
        assert_eq!(hashes, own, "{summary:?}\n{decisions:#?}");
        let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        assert!(pending.iter().all(|grab| grab.series_id == tracked));
    }
}

#[tokio::test]
async fn shows_titled_with_their_years_each_take_their_own_releases() {
    let _serial = SYNC_SERIAL.lock().await;
    let titles = [PACK_2019, MINI_BATCH_2019, BATCH, WEEKLY];
    for newest_first in [true, false] {
        let db = in_memory_pool().await;
        let (of_2019, of_2023) = if newest_first {
            let of_2023 = seed_2023(&db).await;
            (seed_2019(&db).await, of_2023)
        } else {
            (seed_2019(&db).await, seed_2023(&db).await)
        };
        let (summary, _, decisions) = sync(&db, &titles).await;
        let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        let mut taken: Vec<(String, i64)> = pending
            .iter()
            .map(|grab| (grab.hash.clone(), grab.series_id))
            .collect();
        taken.sort_unstable();
        let expected = [
            (hash(1), of_2019),
            (hash(2), of_2019),
            (hash(3), of_2023),
            (hash(4), of_2023),
        ];
        assert_eq!(taken, expected, "{summary:?}\n{decisions:#?}");
    }
}

/// TVDB files every Pocket Monsters series as a season of one show of 1997,
/// and groups write a show's first year on its later seasons. The year still
/// says which of these it is, whichever was added first, and with or without
/// the chain of sequels from the 1997 series to the 2019 one (`linked`).
#[tokio::test]
async fn shows_tvdb_files_as_one_each_take_the_releases_of_their_year() {
    let _serial = SYNC_SERIAL.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[
        (527, 76703, 1, Some(0)),
        (527, 76703, 2, Some(-82)),
        (112153, 76703, 19, Some(0)),
        (158871, 76703, 20, None),
    ])
    .await;
    let releases = [
        (1997, EPISODE_1997),
        (2019, PACK_2019),
        (2019, MINI_BATCH_2019),
        (2023, BATCH),
        (2023, WEEKLY),
    ];
    let titles = releases.map(|(_, title)| title);
    let of_1997 = (527, ("Pocket Monsters", "Pokémon"), "TV", Some(276), 1997);
    let advanced = (
        1564,
        ("Pocket Monsters Advanced Generation", ""),
        "TV",
        Some(192),
        2002,
    );
    let of_2019 = (
        112153,
        ("Pocket Monsters (2019)", ""),
        "TV",
        Some(136),
        2019,
    );
    let master = (
        158870,
        ("Pocket Monsters: Mezase Pokémon Master", ""),
        "TV",
        Some(11),
        2023,
    );
    let of_2023 = (158871, ("Pocket Monsters (2023)", ""), "TV", None, 2023);
    let concierge = (162147, ("Pokémon Concierge", ""), "ONA", Some(8), 2023);
    // As AniList has them, but for the five series after `advanced`. The
    // cache holds each from both ends.
    let relations = [
        (of_1997, "SEQUEL", advanced, "PREQUEL"),
        (of_2019, "SEQUEL", master, "PREQUEL"),
        (of_2023, "SPIN_OFF", concierge, "PARENT"),
        (advanced, "SEQUEL", of_2019, "PREQUEL"),
    ];
    let mut failed = Vec::new();
    for (case, (added, linked)) in [
        (&[1997, 2023][..], false),
        (&[2023, 1997], true),
        (&[2019, 2023], false),
        (&[2023, 2019], false),
        (&[1997, 2019], true),
        (&[2019, 1997], false),
        (&[1997, 2019, 2023], false),
        (&[2023, 2019, 1997], true),
    ]
    .into_iter()
    .enumerate()
    {
        let db = in_memory_pool().await;
        let mut row_of = std::collections::HashMap::new();
        for year in added {
            let row = match year {
                1997 => seed_1997(&db).await,
                2019 => seed_2019(&db).await,
                _ => seed_2023(&db).await,
            };
            row_of.insert(*year, row);
        }
        for (from, relation, to, back) in &relations[..if linked { 4 } else { 3 }] {
            relate(&db, from.0, relation, *to).await;
            relate(&db, to.0, back, *from).await;
        }
        // The process keeps built franchises by the row counts of a database
        // and the second of its last write, which two of these can share.
        for n in 0..3 * case as i64 {
            let other = (900_100 + n, ("Unrelated", ""), "TV", Some(12), 2000);
            relate(&db, 900_000 + n, "SEQUEL", other).await;
        }
        let (_, _, decisions) = sync(&db, &titles).await;
        let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        for (n, (year, title)) in releases.iter().enumerate() {
            let taken = pending
                .iter()
                .find(|grab| grab.hash == hash(n + 1))
                .map(|grab| grab.series_id);
            if taken != row_of.get(year).copied() {
                let why = decisions.iter().find(|d| d.title == *title);
                let why = why.map(|d| d.reason.as_str());
                failed.push(format!("{added:?} {linked} {title}: {taken:?} ({why:?})"));
            }
        }
    }
    anibridge::clear_cache_for_tests().await;
    assert!(failed.is_empty(), "{}", failed.join("\n"));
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

/// Season 2's second part, whose episode 1 SubsPlease posted as `S2 - 13`.
#[tokio::test]
async fn a_weekly_numbered_on_through_the_season_is_the_second_parts() {
    let _serial = SYNC_SERIAL.lock().await;
    let first = (
        "Mushoku Tensei II: Isekai Ittara Honki Dasu",
        "Mushoku Tensei: Jobless Reincarnation Season 2",
    );
    let second = (
        "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
        "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
    );
    let next = "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv";
    let own = "[SubsPlease] Mushoku Tensei S2 - 05 (1080p) [E691CDB3].mkv";
    for with_first in [true, false] {
        let db = in_memory_pool().await;
        let of_first = if with_first {
            Some(seed_cached(&db, 146065, first, 12, (2023, 2023)).await)
        } else {
            None
        };
        let of_second = seed_cached(&db, 166873, second, 12, (2024, 2024)).await;
        relate(
            &db,
            146065,
            "SEQUEL",
            (166873, second, "TV", Some(12), 2024),
        )
        .await;
        relate(
            &db,
            166873,
            "PREQUEL",
            (146065, first, "TV", Some(12), 2023),
        )
        .await;
        // The curated rule's 12 before it, all in TVDB's season 2.
        sqlx::query(
            "UPDATE series SET cumulative_prior_episodes = 12, \
             cumulative_offset_source = 'rule', cumulative_offset_season = 2, \
             cumulative_offset_season_prior = 12 WHERE id = ?",
        )
        .bind(of_second)
        .execute(&db)
        .await
        .unwrap();

        let (summary, _, decisions) = sync(&db, &[next, own]).await;
        let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        let mut taken: Vec<(String, i64, Vec<i32>)> = pending
            .iter()
            .map(|grab| {
                (
                    grab.hash.clone(),
                    grab.series_id,
                    grab.episode_numbers.clone(),
                )
            })
            .collect();
        taken.sort_unstable();
        let mut expected = vec![(hash(1), of_second, vec![1])];
        expected.extend(of_first.map(|id| (hash(2), id, vec![5])));
        assert_eq!(taken, expected, "{summary:?}\n{decisions:#?}");

        // autobrr's push of the week after.
        let state = build_test_app_state(db, None);
        let cfg = ryokan::models::config::Config::default();
        let title = "[SubsPlease] Mushoku Tensei S2 - 14 (1080p).mkv";
        let pushed = ryokan::services::rss::judge_push(&state, &cfg, title, "", "", None)
            .await
            .map(|grab| (grab.series.id, grab.episodes));
        assert_eq!(pushed, Ok((of_second, vec![2])));
    }
}

/// Only the marks tell the two seasons' names apart, and only the second is
/// in the library.
#[tokio::test]
async fn a_release_with_the_first_seasons_exact_name_is_not_the_seconds() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let second = seed_cached(&db, 98292, ("NEW GAME!!", "NEW GAME!!"), 12, (2017, 2017)).await;
    let first = ("NEW GAME!", "NEW GAME!");
    relate(&db, 98292, "PREQUEL", (21455, first, "TV", Some(12), 2016)).await;

    let firsts = "[Group] New Game! - 05 [1080p].mkv";
    let dated = "[Group] New Game! (2017) - 06 [1080p].mkv";
    let unmarked = "[Group] New Game - 07 [1080p].mkv";
    let own = "[Group] New Game!! - 08 [1080p].mkv";
    let (summary, hashes, decisions) = sync(&db, &[firsts, dated, unmarked, own]).await;
    let mut taken = hashes.clone();
    taken.sort_unstable();
    assert_eq!(
        taken,
        [hash(2), hash(3), hash(4)],
        "{summary:?}\n{decisions:#?}"
    );
    let why = "Has the exact name of NEW GAME!";
    let decision = decisions.iter().find(|d| d.title == firsts).unwrap();
    assert_eq!(decision.decision, "rejected");
    assert!(decision.reason.starts_with(why), "{}", decision.reason);

    // autobrr's push asks the same.
    let state = build_test_app_state(db, None);
    let cfg = ryokan::models::config::Config::default();
    let push = async |title: &str| {
        ryokan::services::rss::judge_push(&state, &cfg, title, "", "", None)
            .await
            .map(|grab| (grab.series.id, grab.episodes))
    };
    assert_eq!(
        push("[Group] New Game! - 09 [1080p].mkv").await,
        Err(why.to_string())
    );
    assert_eq!(
        push("[Group] New Game!! - 09 [1080p].mkv").await,
        Ok((second, vec![9]))
    );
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
        162,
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
    relate_later(&db, 516, "ALTERNATIVE", (216557, "Keroro Gunsou☆", 2026)).await;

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
    relate_later(
        &db,
        120,
        "ALTERNATIVE",
        (105334, "Fruits Basket: 1st Season", 2019),
    )
    .await;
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
    relate_later(
        &db,
        120,
        "ALTERNATIVE",
        (105334, "Fruits Basket: 1st Season", 2019),
    )
    .await;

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
    relate_later(&db, 501, "SEQUEL", (2471, "Doraemon (1979)", 1979)).await;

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

/// The 2005 series' episode 946 as two groups title it, and an episode of
/// the 1979 one.
const DORAEMON_2005: [&str; 2] = [
    "[Ommex] Doraemon (2005) Episode 946 [ENG SUB][1080p x265 AAC]",
    "[NanakoRaws] Doraemon (2005) - 946 (NBN TV 1080p HEVC AAC)",
];
const DORAEMON_1979: &str = "[BlueMoon] Doraemon (1979) - 1769 [480p][647B1F17].mkv";

/// The 1979 series in the library, its sequel of 2005 a cached relation.
async fn seed_doraemon_1979(db: &sqlx::SqlitePool) -> i64 {
    let names = ("Doraemon (1979)", "Doraemon");
    let series_id = seed_cached(db, 2471, names, 1787, (1979, 2005)).await;
    relate_later(db, 2471, "SEQUEL", (8687, "Doraemon (2005)", 2005)).await;
    series_id
}

#[tokio::test]
async fn a_series_takes_nothing_of_the_one_that_began_in_its_last_year() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    let original = seed_doraemon_1979(&db).await;

    let titles = [DORAEMON_2005[0], DORAEMON_2005[1], DORAEMON_1979];
    let (summary, hashes, decisions) = sync(&db, &titles).await;

    assert_eq!(hashes, [hash(3)], "{summary:?}\n{decisions:#?}");
    let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].series_id, original);
    assert_eq!(pending[0].episode_numbers, [1769]);
    for title in DORAEMON_2005 {
        let decision = decisions
            .iter()
            .find(|d| d.title == title)
            .unwrap_or_else(|| panic!("no decision for {title}"));
        assert_eq!(decision.decision, "rejected");
        assert!(
            decision
                .reason
                .starts_with("Looks like Doraemon (2005) (structure: "),
            "{}",
            decision.reason
        );
    }
}

#[tokio::test]
async fn the_series_a_year_names_takes_its_releases_from_both_earlier_ones() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    // The first series, of 1973, has the bare name.
    seed_cached(&db, 501, ("Doraemon", ""), 26, (1973, 1973)).await;
    relate_later(&db, 501, "SEQUEL", (2471, "Doraemon (1979)", 1979)).await;
    let original = seed_doraemon_1979(&db).await;
    let current = seed_cached(&db, 8687, ("Doraemon (2005)", ""), 946, (2005, None)).await;

    let (summary, hashes, decisions) = sync(&db, &[DORAEMON_2005[0], DORAEMON_1979]).await;

    assert_eq!(hashes.len(), 2, "{summary:?}\n{decisions:#?}");
    let mut pending: Vec<(i64, Vec<i32>)> = grabbed_torrents::get_all_pending(&db)
        .await
        .unwrap()
        .into_iter()
        .map(|grab| (grab.series_id, grab.episode_numbers))
        .collect();
    pending.sort();
    let mut expected = vec![(original, vec![1769]), (current, vec![946])];
    expected.sort();
    assert_eq!(pending, expected, "{decisions:#?}");
}

/// Whichever of the two was added first.
#[tokio::test]
async fn a_series_the_title_names_keeps_its_release_from_the_one_that_began_in_its_last_year() {
    let _serial = SYNC_SERIAL.lock().await;
    for later_first in [false, true] {
        let db = in_memory_pool().await;
        let seed_later = async || {
            let names = ("Cardfight!! Vanguard (2018)", "CARDFIGHT!! VANGUARD");
            seed_cached(&db, 101594, names, 52, (2018, 2019)).await
        };
        let added_before = if later_first {
            Some(seed_later().await)
        } else {
            None
        };
        // On the air from October 2017 to April 2018, when the next one began.
        let names = ("Cardfight!! Vanguard G: Z", "Cardfight!! Vanguard G: Z");
        let own = seed_cached(&db, 99733, names, 24, (2017, 2018)).await;
        let later = (101594, "Cardfight!! Vanguard (2018)", 2018);
        relate_later(&db, 99733, "ALTERNATIVE", later).await;
        let current = match added_before {
            Some(id) => id,
            None => seed_later().await,
        };

        let titles = [
            "[Group] Cardfight!! Vanguard G Z (2018) - 14 [1080p]",
            "[Group] Cardfight!! Vanguard G Z S01 (2018) - 15 [1080p]",
            "[Group] Cardfight!! Vanguard (2018) - 16 [1080p]",
        ];
        let (summary, _, decisions) = sync(&db, &titles).await;

        let mut pending: Vec<(i64, Vec<i32>)> = grabbed_torrents::get_all_pending(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|grab| (grab.series_id, grab.episode_numbers))
            .collect();
        pending.sort();
        let mut expected = vec![(own, vec![14]), (own, vec![15]), (current, vec![16])];
        expected.sort();
        assert_eq!(pending, expected, "{summary:?}\n{decisions:#?}");
    }
}

#[tokio::test]
async fn a_first_seasons_disc_of_the_next_year_is_not_grabbed_for_the_second() {
    let _serial = SYNC_SERIAL.lock().await;
    for second_first in [false, true] {
        let db = in_memory_pool().await;
        let second = ("Tokyo Ghoul √A", "Tokyo Ghoul √A");
        if second_first {
            seed_cached(&db, 20850, second, 12, (2015, 2015)).await;
        }
        let names = ("Tokyo Ghoul", "Tokyo Ghoul");
        seed_cached(&db, 20605, names, 12, (2014, 2014)).await;
        relate_later(&db, 20605, "SEQUEL", (20850, "Tokyo Ghoul √A", 2015)).await;
        if !second_first {
            seed_cached(&db, 20850, second, 12, (2015, 2015)).await;
        }

        let title = "[Group] Tokyo Ghoul S01E05 (2015) [BDRip 1080p]";
        let (summary, hashes, decisions) = sync(&db, &[title]).await;

        // Nothing here says which season the second one is, so it is a tie.
        assert!(hashes.is_empty(), "{summary:?}\n{decisions:#?}");
        let pending = grabbed_torrents::get_all_pending(&db).await.unwrap();
        assert!(pending.is_empty(), "{decisions:#?}");
        let reason = &decisions[0].reason;
        assert!(reason.starts_with("Fits Tokyo Ghoul"), "{decisions:#?}");
        assert!(
            reason.contains("as well, also in the library"),
            "{decisions:#?}"
        );
    }
}

#[tokio::test]
async fn a_running_series_titled_with_its_year_takes_a_later_years_episode() {
    let _serial = SYNC_SERIAL.lock().await;
    let db = in_memory_pool().await;
    seed_2023(&db).await;
    let title = "[Group] Pocket Monsters (2025) - 120 (1080p)";
    let (summary, hashes, decisions) = sync(&db, &[title]).await;
    assert_eq!(hashes, [hash(1)], "{summary:?}\n{decisions:#?}");
}
