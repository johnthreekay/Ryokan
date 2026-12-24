use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use super::*;
use crate::AppState;
use crate::models::grabbed_torrents::{self, ChosenBy, GrabbedTorrent};
use crate::models::{local_metadata, metadata_cache, series};
use crate::services::anilist::RelatedEntry;
use crate::services::download_client::{DownloadClient, DownloadFile};
use crate::services::grab_send::{About, Grab, Outcome};
use crate::services::source::ClassificationResult;
use crate::services::{anibridge, auto_expand, grab_narrowing};
use crate::test_support::{
    build_test_app_state, count_series, finished_detail, in_memory_pool, seed_indexer, seed_series,
};

/// AniList id, names, episodes, and where TVDB has it: season and the
/// episodes of that season before it.
type Part = (i64, &'static str, &'static str, i32, i32, i32);

const TITAN: [Part; 4] = [
    (16498, "Shingeki no Kyojin", "Attack on Titan", 25, 1, 0),
    (
        20958,
        "Shingeki no Kyojin Season 2",
        "Attack on Titan Season 2",
        12,
        2,
        0,
    ),
    (
        99147,
        "Shingeki no Kyojin Season 3",
        "Attack on Titan Season 3",
        12,
        3,
        0,
    ),
    (
        104578,
        "Shingeki no Kyojin Season 3 Part 2",
        "Attack on Titan Season 3 Part 2",
        10,
        3,
        12,
    ),
];
const S2: usize = 1;
const S3: usize = 2;
const S3_PART_2: usize = 3;

/// Season 2 to the end of season 3, numbered through the show: files 0 to 11
/// are season 2's, 12 to 23 season 3's and 24 to 33 its part 2's.
const PACK: &str = "[Group] Attack on Titan (26-59) [1080p][Batch]";
const HASH: &str = "00112233445566778899aabbccddeeff00112233";

fn pack_files() -> Vec<String> {
    (26..=59)
        .map(|n| format!("[Group] Attack on Titan - {n:02} [1080p].mkv"))
        .collect()
}

/// A client that has the pack's file list at once.
struct Client {
    files: Mutex<Vec<DownloadFile>>,
    calls: Mutex<Vec<String>>,
    refuses: Mutex<bool>,
}

impl Client {
    fn with(names: &[String]) -> Arc<Self> {
        let files = names.iter().map(|name| DownloadFile {
            name: name.clone(),
            size: 13,
            progress: 0.0,
            wanted: true,
        });
        Arc::new(Self {
            files: Mutex::new(files.collect()),
            calls: Mutex::new(Vec::new()),
            refuses: Mutex::new(false),
        })
    }

    fn wanted(&self) -> Vec<usize> {
        let files = self.files.lock().unwrap();
        (0..files.len()).filter(|&i| files[i].wanted).collect()
    }

    /// What it downloaded so far is there.
    fn finish(&self) {
        for file in self.files.lock().unwrap().iter_mut().filter(|f| f.wanted) {
            file.progress = 1.0;
        }
    }
}

#[async_trait]
impl crate::test_support::FakeClient for Client {
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(self.files.lock().unwrap().clone())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push("start".into());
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
        self.calls
            .lock()
            .unwrap()
            .push(if wanted { "take" } else { "skip" }.into());
        for &i in ids {
            self.files.lock().unwrap()[i].wanted = wanted;
        }
        Ok(())
    }
}

struct Library {
    state: AppState,
    client: Arc<Client>,
    ids: BTreeMap<usize, i64>,
    root: tempfile::TempDir,
}

impl Library {
    /// The parts `there` in the library with nothing on disk, and every part
    /// in the caches, as finished refreshes leave them.
    async fn of(there: &[usize], names: &[String]) -> Self {
        let client = Client::with(names);
        let db = in_memory_pool().await;
        let root = tempfile::tempdir().unwrap();
        let cfg = config::Config {
            media_root: root.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        config::save_config(&db, &cfg).await.unwrap();
        let mut ids = BTreeMap::new();
        for (at, part) in TITAN.iter().enumerate() {
            let &(id, romaji, english, episodes, season, before) = part;
            let mut detail = finished_detail(id, romaji, english, episodes);
            let beside = [
                (at.checked_sub(1), "PREQUEL"),
                (Some(at + 1).filter(|n| *n < TITAN.len()), "SEQUEL"),
            ];
            for (n, relation) in beside {
                detail
                    .relations
                    .extend(n.map(|n| related(&TITAN[n], relation)));
            }
            metadata_cache::upsert_provider(&db, id, None, &detail)
                .await
                .unwrap();
            local_metadata::replace_relations_for_provider(&db, id, &detail)
                .await
                .unwrap();
            if !there.contains(&at) {
                continue;
            }
            let row = seed_series(&db, id, romaji).await;
            let prior: i32 = TITAN[..at].iter().map(|part| part.3).sum();
            sqlx::query(
                "UPDATE series SET title_english = ?, format = 'TV', status = 'FINISHED', \
                 episodes = ?, cumulative_prior_episodes = ?, cumulative_offset_source = 'walk', \
                 cumulative_offset_season = ?, cumulative_offset_season_prior = ? WHERE id = ?",
            )
            .bind(english)
            .bind(episodes)
            .bind(prior)
            .bind(season)
            .bind(before)
            .bind(row)
            .execute(&db)
            .await
            .unwrap();
            metadata_cache::upsert(&db, row, id, None, &detail)
                .await
                .unwrap();
            ids.insert(at, row);
        }
        let placements = TITAN.map(|(id, .., season, before)| (id, 1, season, Some(before)));
        anibridge::seed_tvdb_placements_for_tests(&placements).await;
        let state = build_test_app_state(db, Some(client.clone() as Arc<dyn DownloadClient>));
        Self {
            state,
            client,
            ids,
            root,
        }
    }

    /// Put `episodes` of a part on disk.
    fn holds(&self, part: usize, episodes: std::ops::RangeInclusive<i32>) {
        let folder = self.root.path().join(TITAN[part].1);
        std::fs::create_dir_all(&folder).unwrap();
        for n in episodes {
            let name = format!("{} - S01E{n:02}.mkv", TITAN[part].1);
            std::fs::write(folder.join(name), b"x").unwrap();
        }
    }

    /// Grab `title` for a part, as every grab path does, and wait for its
    /// files to be settled.
    async fn grab(&self, part: usize, chosen_by: ChosenBy, indexer_id: Option<i64>) -> Outcome {
        self.send(PACK, part, chosen_by, indexer_id).await
    }

    async fn send(
        &self,
        title: &str,
        part: usize,
        chosen_by: ChosenBy,
        indexer_id: Option<i64>,
    ) -> Outcome {
        let db = &self.state.db;
        let client = self.client.clone() as Arc<dyn DownloadClient>;
        let begun = Grab {
            client: &client,
            client_id: 1,
            series_id: Some(self.ids[&part]),
            title,
            info_hash: HASH,
            url: "https://nyaa.example/download/1.torrent",
            is_batch: true,
            indexer_id,
            usenet_post: None,
            chosen_by,
            chosen_under: None,
        }
        .begin(db)
        .await
        .unwrap();
        let sent = begun.send(db, None).await.unwrap();
        let episodes: Vec<i32> = (1..=TITAN[part].3).collect();
        let recorded = sent.record(db, &episodes).await;
        let about = About {
            classification: &ClassificationResult::unknown(),
            group: "Group",
            size_bytes: 1,
            score: None,
            match_provenance: None,
            source_name: None,
            detail: None,
        };
        recorded.finish(&self.state, about).await;
        self.settled().await;
        recorded.outcome
    }

    async fn settled(&self) {
        for _ in 0..200 {
            if !grabbed_torrents::is_narrowing_owed(&self.state.db, self.row().await.id).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the grab still owes its split");
    }

    async fn row(&self) -> GrabbedTorrent {
        let id = sqlx::query_scalar("SELECT id FROM grabbed_torrents WHERE hash = ?")
            .bind(HASH)
            .fetch_one(&self.state.db)
            .await
            .unwrap();
        let row = grabbed_torrents::get_by_id(&self.state.db, id).await;
        row.unwrap().unwrap()
    }

    async fn own_files(&self) -> Option<Vec<usize>> {
        grabbed_torrents::own_files(&self.state.db, self.row().await.id).await
    }

    /// The files each series gets, by its part.
    async fn routes(&self) -> BTreeMap<i64, Vec<usize>> {
        let grab = self.row().await.id;
        let routes = grabbed_torrents::get_series_routes(&self.state.db, grab).await;
        let mut out = BTreeMap::new();
        for route in routes.unwrap() {
            let row = series::get_by_id(&self.state.db, route.series_id).await;
            out.insert(row.unwrap().unwrap().anilist_id, route.file_indices);
        }
        out
    }
}

fn related(&(id, romaji, english, episodes, ..): &Part, relation: &str) -> RelatedEntry {
    RelatedEntry {
        id,
        id_mal: None,
        title_romaji: romaji.into(),
        title_english: english.into(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".into(),
        status: "FINISHED".into(),
        status_display: String::new(),
        episodes: Some(episodes),
        relation_type: relation.into(),
        season_year: Some(2018),
        media_type: "ANIME".into(),
    }
}

fn range(files: std::ops::Range<usize>) -> Vec<usize> {
    files.collect()
}

#[tokio::test]
async fn a_pack_ryokan_chose_brings_the_series_it_was_grabbed_for() {
    let lib = Library::of(&[S3_PART_2], &pack_files()).await;
    lib.grab(S3_PART_2, ChosenBy::BatchSearch, None).await;
    assert_eq!(lib.client.wanted(), range(24..34));
    assert_eq!(lib.own_files().await, Some(range(24..34)));
    assert_eq!(
        lib.routes().await,
        BTreeMap::from([(TITAN[S3_PART_2].0, range(24..34))])
    );
    assert_eq!(count_series(&lib.state.db).await, 1);
}

#[tokio::test]
async fn it_brings_what_other_series_of_the_library_are_missing() {
    let lib = Library::of(&[S2, S3, S3_PART_2], &pack_files()).await;
    lib.holds(S2, 1..=5);
    lib.holds(S3, 1..=12);
    // Its episode 6 is on its way.
    crate::models::episode_tags::record_grab(
        &lib.state.db,
        lib.ids[&S2],
        6,
        &ClassificationResult::unknown(),
        "[Other] Attack on Titan S2 - 06",
        "Other",
        1,
        false,
    )
    .await
    .unwrap();
    lib.grab(S3_PART_2, ChosenBy::Ryokan, None).await;
    let needed: Vec<usize> = (6..12).chain(24..34).collect();
    assert_eq!(lib.client.wanted(), needed);
    assert_eq!(
        lib.routes().await,
        BTreeMap::from([
            (TITAN[S2].0, range(6..12)),
            (TITAN[S3_PART_2].0, range(24..34)),
        ])
    );
    let coming = crate::models::episode_tags::downloading_episodes(&lib.state.db, lib.ids[&S2]);
    assert_eq!(coming.await, (6..=12).collect());
}

#[tokio::test]
async fn a_pack_a_person_picked_brings_every_series_in_it() {
    let lib = Library::of(&[S3_PART_2], &pack_files()).await;
    lib.grab(S3_PART_2, ChosenBy::Person, None).await;
    assert_eq!(lib.client.wanted(), range(0..34));
    assert_eq!(lib.own_files().await, None);
    assert_eq!(count_series(&lib.state.db).await, 3);
    assert_eq!(
        lib.routes().await,
        BTreeMap::from([
            (TITAN[S2].0, range(0..12)),
            (TITAN[S3].0, range(12..24)),
            (TITAN[S3_PART_2].0, range(24..34)),
        ])
    );
}

#[tokio::test]
async fn a_tracker_that_wants_it_whole_gets_all_of_it_downloaded() {
    let lib = Library::of(&[S3_PART_2], &pack_files()).await;
    let indexer = seed_indexer(&lib.state.db, true).await;
    lib.grab(S3_PART_2, ChosenBy::BatchSearch, Some(indexer))
        .await;
    assert_eq!(lib.client.wanted(), range(0..34));
    assert_eq!(lib.own_files().await, Some(range(24..34)));
    assert_eq!(count_series(&lib.state.db).await, 1);
}

/// Grabbed again for another of its seasons, the torrent has what the first
/// grab had it skip.
#[tokio::test]
async fn the_same_pack_for_another_season_takes_that_season_too() {
    let lib = Library::of(&[S3, S3_PART_2], &pack_files()).await;
    lib.holds(S3, 1..=12);
    lib.grab(S3_PART_2, ChosenBy::Ryokan, None).await;
    assert_eq!(lib.client.wanted(), range(24..34));
    lib.client.finish();
    lib.holds(S3_PART_2, 1..=10);
    crate::test_support::mark_imported(&lib.state.db, lib.row().await.id)
        .await
        .unwrap();
    std::fs::remove_dir_all(lib.root.path().join(TITAN[S3].1)).unwrap();
    lib.client.calls.lock().unwrap().clear();
    lib.grab(S3, ChosenBy::Ryokan, None).await;
    assert_eq!(lib.client.wanted(), range(12..34));
    assert_eq!(lib.own_files().await, Some(range(12..24)));
    assert_eq!(*lib.client.calls.lock().unwrap(), ["take", "start"]);
}

/// Picked from the list while Ryokan's own grab takes a part of it.
#[tokio::test]
async fn a_person_who_picks_the_running_pack_gets_all_of_it() {
    let lib = Library::of(&[S3_PART_2], &pack_files()).await;
    lib.grab(S3_PART_2, ChosenBy::Ryokan, None).await;
    assert_eq!(lib.client.wanted(), range(24..34));
    let outcome = lib.grab(S3_PART_2, ChosenBy::Person, None).await;
    assert!(matches!(outcome, Outcome::Joined), "{outcome:?}");
    assert_eq!(lib.client.wanted(), range(0..34));
    assert_eq!(lib.own_files().await, None);
    assert_eq!(count_series(&lib.state.db).await, 3);
}

/// The process stopped before the client had listed the files, or before it
/// was told of them.
#[tokio::test]
async fn a_pass_settles_what_a_restart_left() {
    for told in [false, true] {
        let lib = Library::of(&[S3_PART_2], &pack_files()).await;
        let db = &lib.state.db;
        let episodes: Vec<i32> = (1..=10).collect();
        let id =
            grabbed_torrents::record_grab(db, HASH, PACK, lib.ids[&S3_PART_2], &episodes, true)
                .await
                .unwrap()
                .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET automatic = 1, download_client_id = 1")
            .execute(db)
            .await
            .unwrap();
        grabbed_torrents::owe_split(db, id).await.unwrap();
        if told {
            // The split is on the row and the client did not answer.
            *lib.client.refuses.lock().unwrap() = true;
            grab_narrowing::settle_owed(&lib.state).await;
            assert!(grabbed_torrents::is_narrowing_owed(db, id).await);
            assert_eq!(lib.own_files().await, Some(range(24..34)));
            *lib.client.refuses.lock().unwrap() = false;
        }
        grab_narrowing::settle_owed(&lib.state).await;
        assert!(!grabbed_torrents::is_narrowing_owed(db, id).await);
        assert_eq!(lib.client.wanted(), range(24..34), "{told}");
        assert_eq!(count_series(db).await, 1);
        // A client that comes back without its settings is told again.
        lib.client
            .files
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|f| f.wanted = true);
        grabbed_torrents::owe_what_the_client_lost(db, id)
            .await
            .unwrap();
        grab_narrowing::settle_owed(&lib.state).await;
        assert_eq!(lib.client.wanted(), range(24..34), "{told}");
    }
}

/// A usenet pack is there whole by the time its files are known.
#[tokio::test]
async fn an_unpacked_pack_adds_no_series_either() {
    let lib = Library::of(&[S3, S3_PART_2], &pack_files()).await;
    let db = &lib.state.db;
    let series_id = lib.ids[&S3_PART_2];
    let episodes: Vec<i32> = (1..=10).collect();
    let id = grabbed_torrents::record_grab(db, HASH, PACK, series_id, &episodes, true)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET automatic = 1")
        .execute(db)
        .await
        .unwrap();
    let detail = grab_narrowing::cached_detail(db, series_id).await.unwrap();
    let row = series::get_by_id(db, series_id).await.unwrap().unwrap();
    let files = pack_files();
    auto_expand::expand_from_files_at_import(
        db,
        &files,
        &files,
        &detail,
        series_id,
        &episodes,
        id,
        PACK,
        PACK,
        &auto_expand::AutoExpandGrabContext::unread(),
        row.numbering(),
        "/downloads/pack",
        &HashSet::new(),
    )
    .await;
    assert_eq!(count_series(db).await, 2);
    assert_eq!(
        lib.routes().await,
        BTreeMap::from([
            (TITAN[S3].0, range(12..24)),
            (TITAN[S3_PART_2].0, range(24..34)),
        ])
    );
    assert!(grabbed_torrents::imports_routed_files_only(db, id).await);
}

/// How groups title such packs, with the number of the first file. What no
/// name or number places is skipped with the rest.
#[tokio::test]
async fn however_the_pack_is_titled_the_asked_part_is_what_comes() {
    let whole_show = "[Group] Attack on Titan (01-59) [1080p][Batch]";
    let two_seasons = "[Group] Attack on Titan S2+S3 (26-59) [1080p][Batch]";
    let one_season = "[MiniMTBB] Shingeki no Kyojin S3 (BD 1080p) | Attack on Titan S3";
    for (title, first, there, part, wanted) in [
        (whole_show, 1, &[S3_PART_2][..], S3_PART_2, 50..=59),
        (whole_show, 1, &[S3], S3, 38..=49),
        (whole_show, 1, &[S3, S3_PART_2], S3, 38..=59),
        (two_seasons, 26, &[S3_PART_2], S3_PART_2, 50..=59),
        (two_seasons, 26, &[S2], S2, 26..=37),
        (one_season, 38, &[S3_PART_2], S3_PART_2, 50..=59),
        (one_season, 38, &[S3], S3, 38..=49),
        (one_season, 38, &[S3, S3_PART_2], S3, 38..=59),
        // Nothing in it is season 2's: which episodes these are is open.
        (one_season, 38, &[S2], S2, 38..=59),
    ] {
        let show = match title {
            _ if title == one_season => "[MiniMTBB] Shingeki no Kyojin",
            _ => "[Group] Attack on Titan",
        };
        let numbers = (first..=59).map(|n| format!("{show} - {n:02} (1080p).mkv"));
        let lib = Library::of(there, &numbers.collect::<Vec<_>>()).await;
        lib.send(title, part, ChosenBy::BatchSearch, None).await;
        let numbers = lib.client.wanted().into_iter().map(|i| i as i32 + first);
        let numbers: Vec<i32> = numbers.collect();
        assert_eq!(numbers, wanted.collect::<Vec<_>>(), "{title} for {part}");
        assert_eq!(count_series(&lib.state.db).await, there.len() as i64);
    }
}

/// The pack is all of a series that is not in the library. By their numbers
/// its files would be episodes of the one it was grabbed for.
#[tokio::test]
async fn a_pack_with_nothing_the_library_needs_files_nothing() {
    let db = in_memory_pool().await;
    let id = seed_series(&db, 801, "JoJo no Kimyou na Bouken").await;
    let sequel = (
        802,
        "JoJo no Kimyou na Bouken: Stardust Crusaders",
        "JoJo's Bizarre Adventure: Stardust Crusaders",
        24,
        1,
        0,
    );
    let mut detail = finished_detail(
        801,
        "JoJo no Kimyou na Bouken",
        "JoJo's Bizarre Adventure",
        26,
    );
    detail.relations.push(related(&sequel, "SEQUEL"));
    let names = [1, 2, 3]
        .map(|n| format!("[Group] JoJo no Kimyou na Bouken - Stardust Crusaders - {n:02}.mkv"));
    let title = "[Group] JoJo no Kimyou na Bouken [BD 1080p][Batch]";
    let episodes: Vec<i32> = (1..=26).collect();
    let grab = grabbed_torrents::record_grab(&db, HASH, title, id, &episodes, true)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET automatic = 1")
        .execute(&db)
        .await
        .unwrap();
    let ctx = auto_expand::AutoExpandGrabContext::unread();
    auto_expand::expand_from_files(&db, &names, &detail, id, &episodes, grab, title, &ctx).await;
    assert_eq!(count_series(&db).await, 1);
    let routes = grabbed_torrents::get_series_routes(&db, grab).await;
    assert!(routes.unwrap().is_empty());
    assert!(grabbed_torrents::imports_routed_files_only(&db, grab).await);
}

#[test]
fn an_extra_goes_with_the_episodes_beside_it() {
    let names: Vec<String> = [
        "Pack/S1/Show S1 - 01.mkv",
        "Pack/S1/Extras/NCOP.mkv",
        "Pack/S2/Show S2 - 01.mkv",
        "Pack/S2/Extras/NCOP.mkv",
        "Pack/S2/Extras/readme.txt",
        "Pack/Trailer.mkv",
    ]
    .map(String::from)
    .to_vec();
    let candidates = [1, 3, 4, 5];
    let episodes = HashSet::from([0, 2]);
    let left = |skipped| extras_beside(&names, &candidates, &episodes, &HashSet::from([skipped]));
    assert_eq!(left(0), [1]);
    assert_eq!(left(2), [3]);
}
