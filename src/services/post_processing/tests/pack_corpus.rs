//! Packs of the vendored AnimeTosho corpus imported whole, with the relations
//! and TVDB places vendored beside them and no provider to ask.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::Arc;

use flate2::read::GzDecoder;
use serde_json::Value;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    ScriptedClient, cache_detail, done_file, import_whole_episodes, seeding,
};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, state_and_reason};
use crate::models::pending_grabs::PendingGrab;
use crate::models::{episode_tags, grabbed_torrents, metadata_cache, series};
use crate::services::anilist::{self, AnimeDetail, RelatedEntry};
use crate::services::auto_expand::{self, AutoExpandGrabContext};
use crate::services::download_client::{DownloadClient, DownloadFile};
use crate::services::identify::{FranchiseGraph, GraphNode};
use crate::services::source::ClassificationResult;
use crate::services::{anibridge, anime_relations, grab_commit, post_processing};

fn corpus(file: &str) -> BufReader<GzDecoder<std::fs::File>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/animetosho-corpus")
        .join(file);
    BufReader::new(GzDecoder::new(std::fs::File::open(path).unwrap()))
}

/// The entries AniList counts an episode 0 of
/// (`anibridge::counted_with_zero`), each with that count.
const COUNTED_WITH_ZERO: [(i64, i32); 3] = [(19603, 13), (21221, 13), (146065, 13)];

/// The vendored graph with the counts and TVDB places as Ryokan reads them.
fn graph() -> FranchiseGraph {
    let mut vendored: Value = serde_json::from_reader(corpus("franchises.json.gz")).unwrap();
    let mut graph: FranchiseGraph = serde_json::from_value(vendored["graph"].take()).unwrap();
    let with_zero = COUNTED_WITH_ZERO.into();
    for node in &mut graph.nodes {
        anilist::leave_out_episode_zero(node.id, &mut node.episodes, &with_zero);
    }
    for place in &mut graph.tvdb {
        if with_zero.contains_key(&place.id) {
            place.episode_offset = place.episode_offset.map(|offset| offset + 1);
        }
    }
    graph
}

/// The title and file names of the pack whose title starts so.
fn pack(starts: &str) -> (String, Vec<String>) {
    corpus("file-lists.jsonl.gz")
        .lines()
        .find_map(|line| {
            let row: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let title = row["title"].as_str()?.to_string();
            title.starts_with(starts).then(|| {
                let files = row["files"].as_array().unwrap();
                let names = files.iter().map(|f| f[0].as_str().unwrap().to_string());
                (title, names.collect())
            })
        })
        .unwrap()
}

fn detail(graph: &FranchiseGraph, node: &GraphNode, base: &AnimeDetail) -> AnimeDetail {
    let relations = graph
        .edges
        .iter()
        .filter(|e| e.from == node.id)
        .filter_map(|e| Some((e, graph.nodes.iter().find(|n| n.id == e.to)?)))
        .map(|(edge, to)| RelatedEntry {
            id: to.id,
            id_mal: None,
            title_romaji: to.title_romaji.clone(),
            title_english: to.title_english.clone(),
            title_native: to.title_native.clone(),
            cover_url: String::new(),
            format: to.format.clone(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes: to.episodes,
            relation_type: edge.relation.clone(),
            season_year: to.season_year,
            media_type: "ANIME".to_string(),
        })
        .collect();
    AnimeDetail {
        id: node.id,
        id_mal: None,
        title_romaji: node.title_romaji.clone(),
        title_english: node.title_english.clone(),
        title_native: node.title_native.clone(),
        synonyms: node.synonyms.clone(),
        format: node.format.clone(),
        episodes: node.episodes,
        season_year: node.season_year,
        end_year: node.end_year,
        relations,
        ..base.clone()
    }
}

/// A pack grabbed for an entry whose franchise the caches hold.
struct GrabbedPack {
    fx: ImportFixture,
    hash: &'static str,
    title: String,
    files: Vec<String>,
}

/// The pack for `target`, with the `library` entries there too.
async fn grabbed(hash: &'static str, target: i64, library: &[i64], starts: &str) -> GrabbedPack {
    let graph = graph();
    let entry = graph.nodes.iter().find(|n| n.id == target).unwrap();
    let episodes: Vec<i32> = (1..=entry.episodes.unwrap()).collect();
    grabbed_as(hash, target, library, pack(starts), &episodes).await
}

/// [`grabbed`] for a release given by its title and files, with the grab's
/// own episode list.
async fn grabbed_as(
    hash: &'static str,
    target: i64,
    library: &[i64],
    (title, files): (String, Vec<String>),
    episodes: &[i32],
) -> GrabbedPack {
    let graph = graph();
    let around = graph.around(target).unwrap();
    let node = |id: i64| graph.nodes.iter().find(|n| n.id == id).unwrap();
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    let fx = seed_import_fixture(hash, &title, episodes, true, &names).await;
    cache_detail(&fx, 12).await;
    let base = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap()
        .detail;
    let places: Vec<_> = around
        .tvdb
        .iter()
        .map(|t| (t.id, t.tvdb_id, t.season, t.episode_offset))
        .collect();
    anibridge::seed_tvdb_placements_for_tests(&places).await;
    for node in &around.nodes {
        let detail = detail(&graph, node, &base);
        metadata_cache::upsert_provider(&fx.db, node.id, None, &detail)
            .await
            .unwrap();
        crate::models::local_metadata::replace_relations_for_provider(&fx.db, node.id, &detail)
            .await
            .unwrap();
        // What AniList answers for the relations a grab asks it about.
        anilist::seed_detail_cache_for_tests(node.id, detail).await;
    }
    for id in std::iter::once(&target).chain(library) {
        let node = node(*id);
        let row = if *id == target {
            fx.series_id
        } else {
            crate::test_support::seed_series(&fx.db, *id, &format!("Entry {id}")).await
        };
        sqlx::query(
            "UPDATE series SET anilist_id = ?, title_romaji = ?, title_english = ?, format = ?, \
             episodes = ?, status = 'FINISHED' WHERE id = ?",
        )
        .bind(id)
        .bind(&node.title_romaji)
        .bind(&node.title_english)
        .bind(&node.format)
        .bind(node.episodes)
        .bind(row)
        .execute(&fx.db)
        .await
        .unwrap();
        let detail = detail(&graph, node, &base);
        metadata_cache::upsert(&fx.db, row, *id, None, &detail)
            .await
            .unwrap();
        store_offset(&fx.db, row, *id).await;
    }
    GrabbedPack {
        fx,
        hash,
        title,
        files,
    }
}

/// How many episodes come before the entry's own, stored as the library does.
async fn store_offset(db: &sqlx::SqlitePool, row: i64, id: i64) {
    let (episodes, found) = anime_relations::cumulative_prior_episodes(db, id, None)
        .await
        .unwrap();
    let series = series::get_by_id(db, row).await.unwrap().unwrap();
    let season = found.tag_season_to_store(&series, id, episodes).await;
    series::update_cumulative_prior_episodes(db, row, episodes, found.stored(), season, true)
        .await
        .unwrap();
}

/// Import the pack for `target` with the `library` entries there too. Returns
/// the last part of each imported file's old name by the AniList id of the
/// series it landed in, and the grab's state.
async fn import(
    hash: &'static str,
    target: i64,
    library: &[i64],
    starts: &str,
) -> (BTreeMap<i64, Vec<String>>, String) {
    let pack = grabbed(hash, target, library, starts).await;
    let landed = import_downloaded(&pack, |_| true).await;
    let state = state_and_reason(&pack.fx.db, pack.fx.grab_id).await.0;
    (landed, state)
}

/// [`import`] with only the files `ticked` takes confirmed in the picker.
/// Returns what the target's episodes say of it, by episode, in place of the
/// grab's state.
async fn import_ticked(
    hash: &'static str,
    target: i64,
    library: &[i64],
    starts: &str,
    ticked: impl Fn(&str) -> bool,
) -> (BTreeMap<i64, Vec<String>>, BTreeMap<i32, String>) {
    let pack = grabbed(hash, target, library, starts).await;
    confirm_and_import(&pack, target, ticked).await
}

async fn confirm_and_import(
    pack: &GrabbedPack,
    target: i64,
    ticked: impl Fn(&str) -> bool,
) -> (BTreeMap<i64, Vec<String>>, BTreeMap<i32, String>) {
    let GrabbedPack {
        fx,
        title,
        files,
        hash,
    } = pack;
    // The commit writes the grab's row.
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&fx.db)
        .await
        .unwrap();
    let row = series::get_by_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.anilist_id, target);
    let listed: Vec<Value> = files
        .iter()
        .map(|name| serde_json::json!({ "name": name, "size": 1 }))
        .collect();
    let pending = PendingGrab {
        preview_id: "pv-1".to_string(),
        wanted_indices_json: String::new(),
        info_hash: hash.to_string(),
        client_kind: "qbittorrent".to_string(),
        indexer_id: None,
        series_id: Some(fx.series_id),
        created_at: 0,
        heartbeat_at: 0,
        file_list_json: serde_json::to_string(&listed).unwrap(),
        release_metadata_json: String::new(),
        error_message: String::new(),
        we_added_torrent: true,
        download_client_id: Some(1),
    };
    let wanted: Vec<usize> = (0..files.len()).filter(|i| ticked(&files[*i])).collect();
    let selected = grab_commit::selected_file_names(files.iter().map(String::as_str), &wanted);
    let grab = grab_commit::commit_grab_and_expand(&fx.state, &pending, selected, title, true)
        .await
        .unwrap()
        .unwrap();
    // The expansion runs on after the commit, and writes no route when every
    // file stays with the grab's own series or the import has to look at them:
    // it says so and is soon done.
    let mut tries_left = 200;
    while tries_left > 0 {
        let routes = grabbed_torrents::get_series_routes(&fx.db, grab)
            .await
            .unwrap();
        let none: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logs WHERE message LIKE 'Auto-expand: no siblings%' \
             OR message LIKE 'Auto-expand: % are numbered as %'",
        )
        .fetch_one(&fx.db)
        .await
        .unwrap();
        if !routes.is_empty() {
            break;
        }
        if none > 0 {
            tries_left = tries_left.min(10);
        }
        tries_left -= 1;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let landed = import_downloaded(pack, ticked).await;
    (landed, targets_episodes(fx).await)
}

/// The state of each of the target's episodes that says anything.
async fn targets_episodes(fx: &ImportFixture) -> BTreeMap<i32, String> {
    let tags = episode_tags::get_for_series(&fx.db, fx.series_id)
        .await
        .unwrap();
    tags.into_iter().map(|(n, tag)| (n, tag.state)).collect()
}

/// What the log says of episodes the grab named and the download lacked.
async fn short_import_warnings(fx: &ImportFixture) -> Vec<String> {
    sqlx::query_scalar("SELECT message FROM logs WHERE message LIKE '%the grab named'")
        .fetch_all(&fx.db)
        .await
        .unwrap()
}

/// Import what `wanted` takes of the pack, all of it downloaded.
async fn import_downloaded(
    pack: &GrabbedPack,
    wanted: impl Fn(&str) -> bool,
) -> BTreeMap<i64, Vec<String>> {
    let fx = &pack.fx;
    for name in pack.files.iter().filter(|name| wanted(name)) {
        let path = fx.source_dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, name).unwrap();
    }
    let listed = pack
        .files
        .iter()
        .map(|name| DownloadFile {
            wanted: wanted(name),
            ..done_file(name)
        })
        .collect();
    let client = Arc::new(
        ScriptedClient::new(vec![seeding(pack.hash, &fx.source_dir)])
            .with_file_list(pack.hash, listed),
    );
    install_pool(
        &fx.state,
        vec![(1, client as Arc<dyn DownloadClient>, true)],
    )
    .await;

    import_whole_episodes(fx).await;
    landed_by_series(fx).await
}

/// Each library file is a copy that holds its old name. Specials are left out.
async fn landed_by_series(fx: &ImportFixture) -> BTreeMap<i64, Vec<String>> {
    landed_in(fx, "Season 01").await
}

async fn landed_in(fx: &ImportFixture, subfolder: &str) -> BTreeMap<i64, Vec<String>> {
    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT anilist_id, folder_name FROM series")
        .fetch_all(&fx.db)
        .await
        .unwrap();
    let mut out = BTreeMap::new();
    for (id, folder) in rows {
        let season = fx.media_root.path().join(folder).join(subfolder);
        let mut paths: Vec<_> = std::fs::read_dir(season)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "mkv"))
            .collect();
        paths.sort();
        let names = paths.iter().map(|p| {
            let name = std::fs::read_to_string(p).unwrap();
            name.rsplit('/').next().unwrap().to_string()
        });
        out.insert(id, names.collect());
    }
    out
}

/// The `S01E01` tags of the files a series got.
fn tags(landed: &BTreeMap<i64, Vec<String>>, id: i64) -> Vec<String> {
    let tag = regex_lite::Regex::new(r"S\d\dE\d\d").unwrap();
    let names = landed.get(&id).into_iter().flatten();
    names
        .map(|name| tag.find(name).unwrap().as_str().to_string())
        .collect()
}

/// The number behind `before` in the names of the files a series got, in the
/// library's order.
fn numbers(landed: &BTreeMap<i64, Vec<String>>, id: i64, before: &str) -> Vec<i32> {
    let names = landed.get(&id).into_iter().flatten();
    names
        .map(|name| {
            let (_, rest) = name.split_once(before).unwrap_or_else(|| panic!("{name}"));
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().unwrap_or_else(|_| panic!("{name}"))
        })
        .collect()
}

fn run(season: i32, episodes: std::ops::RangeInclusive<i32>) -> Vec<String> {
    episodes.map(|n| format!("S{season:02}E{n:02}")).collect()
}

/// The 2000 OVA is season 2 of a TVDB show of its own, and its seven episodes
/// are not the first seven of the 2012 series' second season.
#[tokio::test]
async fn a_season_goes_to_the_shows_own_and_not_to_an_ova_of_that_number() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, stardust, egypt, ova) = (14719, 20474, 20799, 665);
    let (landed, state) = import(
        "jojopack",
        first,
        &[egypt, ova],
        "[Sergio00166] JoJo's Bizarre Adventure 001-190 (BD",
    )
    .await;

    assert_eq!(state, "imported");
    assert_eq!(tags(&landed, first), run(1, 1..=26));
    assert_eq!(tags(&landed, stardust), run(2, 1..=24));
    assert_eq!(tags(&landed, egypt), run(2, 25..=48));
    assert_eq!(tags(&landed, ova), Vec::<String>::new());
}

/// The first season has ten episodes and its OVA is tagged `S01E11`: not the
/// spin-off's eleventh, and not a second file for the second season's OVA.
/// The second season's `S02E11` stays with it: a number alone does not say
/// which one-episode entry a file is.
#[tokio::test]
async fn an_ova_numbered_past_its_season_stays_in_the_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second, ova, spin_off) = (21202, 21699, 97996, 151803);
    let (landed, state) = import(
        "konosubapack",
        second,
        &[spin_off],
        "[Cerberus] Kono Subarashii Sekai ni Shukufuku wo! (KonoSuba)",
    )
    .await;

    assert_eq!(state, "imported");
    assert_eq!(tags(&landed, second), run(2, 1..=11));
    assert_eq!(tags(&landed, first), run(1, 1..=10));
    assert_eq!(tags(&landed, ova), Vec::<String>::new());
    assert_eq!(tags(&landed, spin_off), Vec::<String>::new());
}

/// `Dragon Ball Z - S01E01` says nothing Dragon Ball Z Kai is not called too.
/// The pack's other seasons say whose it is.
#[tokio::test]
async fn a_first_season_goes_with_the_later_ones_of_its_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let kai = 6033;
    let (landed, _) = import("dbzpack", kai, &[], "Dragon Ball Z Complete").await;
    assert_eq!(landed[&kai], Vec::<String>::new());
}

/// Of `Mob Psycho 100 II - 01` to `- 13`, only the last is past the first
/// season's twelve.
#[tokio::test]
async fn a_named_second_season_keeps_its_own_numbers() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (21507, 101338);
    let (landed, state) = import("mobpack", first, &[], "[Breeze] Mob Psycho 100 Season 1+2").await;

    assert_eq!(state, "imported");
    assert_eq!(tags(&landed, first), run(1, 1..=12));
    let second = numbers(&landed, second, " II - ");
    assert_eq!(second, (1..=13).collect::<Vec<_>>());
}

/// Its files ticked alone say nothing of another season. The rest of the
/// client's list does.
#[tokio::test]
async fn a_second_season_ticked_alone_goes_to_its_series() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (21507, 101338);
    for (hash, starts, folder, before) in [
        (
            "mobticked",
            "[Breeze] Mob Psycho 100 Season 1+2",
            "Season 2/",
            " II - ",
        ),
        (
            "mobtickedtoo",
            "[ShafinKun] Mob Psycho 100 Complete",
            "Mob Psycho 100 (Season 2)",
            " S2 - ",
        ),
    ] {
        let ticked = |name: &str| name.starts_with(folder);
        let (landed, first_says) = import_ticked(hash, first, &[second], starts, ticked).await;

        assert_eq!(landed[&first], Vec::<String>::new(), "{starts}");
        assert_eq!(first_says, BTreeMap::new(), "{starts}");
        let second = numbers(&landed, second, before);
        assert_eq!(second, (1..=13).collect::<Vec<_>>(), "{starts}");
    }
}

/// The second cour's `13` to `25` name no other entry than the first's `01` to
/// `12` do. The first cour's page says nothing of them, whether it gets files
/// of its own or none.
#[tokio::test]
async fn a_next_cour_told_by_number_leaves_nothing_on_the_first() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (140960, 142838);
    let starts = "[SweetSpot] Spy x Family (01-38)";
    let before = "Family - ";
    for (hash, ticked_from) in [("spynext", 13), ("spylastandnext", 12), ("spyboth", 1)] {
        let ticked = |name: &str| {
            let number = name.split_once(before).and_then(|(_, rest)| rest.get(..2));
            let number = number.and_then(|n| n.parse::<i32>().ok());
            number.is_some_and(|n| n >= ticked_from)
        };
        let (landed, first_says) = import_ticked(hash, first, &[second], starts, ticked).await;

        let own: Vec<i32> = (ticked_from..=12).collect();
        assert_eq!(numbers(&landed, first, before), own, "{hash}");
        let next = numbers(&landed, second, before);
        assert_eq!(next, (13..=25).collect::<Vec<_>>(), "{hash}");
        let completed = own.iter().map(|n| (*n, "completed".to_string())).collect();
        assert_eq!(first_says, completed, "{hash}");
    }
}

/// Taken by its title, the pack is listed as `01` to `38` for each of its
/// three entries, and the season after the two cours counts from 1 again. No
/// page says anything of a number none of its files has, whether the files are
/// read when the client lists them or at the import.
#[tokio::test]
async fn a_pack_taken_by_its_title_fails_no_number_past_an_entrys_end() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second, next_season) = (140960, 142838, 158927);
    let starts = "[SweetSpot] Spy x Family (01-38)";
    for (hash, target, before, files, at_grab) in [
        ("spywhole", first, "Family - ", 1..=12, true),
        ("spycour", second, "Family - ", 13..=25, false),
        ("spyseason", next_season, "Family S2 - ", 1..=12, true),
    ] {
        let others: Vec<i64> = [first, second, next_season]
            .into_iter()
            .filter(|id| *id != target)
            .collect();
        let pack = grabbed(hash, target, &others, starts).await;
        let fx = &pack.fx;
        let listed = grab_commit::grab_episode_list(
            &pack.title,
            &grab_commit::GrabSeries::load(&fx.db, fx.series_id).await,
            grab_commit::GrabFor::Whole,
            true,
        );
        let own: Vec<i32> = (1..=files.clone().count() as i32).collect();
        assert!(listed.len() > own.len(), "{hash}: {listed:?}");
        grabbed_torrents::update_episode_coverage(&fx.db, fx.grab_id, &listed, true)
            .await
            .unwrap();
        fx.seed_grab_tags(&pack.title, &listed).await;
        let all = |state: &str| -> BTreeMap<i32, String> {
            own.iter().map(|n| (*n, state.to_string())).collect()
        };

        if at_grab {
            let detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
                .await
                .unwrap()
                .unwrap()
                .detail;
            auto_expand::expand_from_files(
                &fx.db,
                &pack.files,
                &detail,
                fx.series_id,
                &listed,
                fx.grab_id,
                &pack.title,
                &AutoExpandGrabContext {
                    classification: ClassificationResult::unknown(),
                    release_group: String::new(),
                    size_bytes: 0,
                },
            )
            .await;
            assert_eq!(targets_episodes(fx).await, all("grabbed"), "{hash}");
        }
        let landed = import_downloaded(&pack, |_| true).await;

        let got = numbers(&landed, target, before);
        assert_eq!(got, files.collect::<Vec<_>>(), "{hash}");
        assert_eq!(targets_episodes(fx).await, all("completed"), "{hash}");
        let grab = grabbed_torrents::get_by_id(&fx.db, fx.grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, own, "{hash}");
        assert_eq!(short_import_warnings(fx).await, Vec::<String>::new());
    }
}

/// `S02E11 OVA` is past the second season's ten, and no reason to file that
/// season's first ten anywhere else.
#[tokio::test]
async fn an_ova_past_the_second_season_leaves_the_season_whole() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (21202, 21699);
    let (landed, state) = import(
        "konosubafirst",
        first,
        &[],
        "[Cerberus] Kono Subarashii Sekai ni Shukufuku wo! (KonoSuba)",
    )
    .await;

    assert_eq!(state, "imported");
    assert_eq!(tags(&landed, first)[..10], run(1, 1..=10));
    assert_eq!(tags(&landed, second), run(2, 1..=10));
}

/// Both packs count from the show's first episode, and the page they are
/// grabbed from is the second season's.
#[tokio::test]
async fn a_pack_counted_from_the_first_season_is_split_where_the_second_begins() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (10087, 11741);
    let (landed, state) = import("fatepack", second, &[], "Fate/Zero + SP").await;
    assert_eq!(state, "imported");
    let of = |id| numbers(&landed, id, "Fate_Zero_-_");
    assert_eq!(of(first), (1..=13).collect::<Vec<_>>());
    assert_eq!(of(second), (14..=25).collect::<Vec<_>>());

    let (first, second, third) = (140960, 142838, 158927);
    let starts = "[SweetSpot] Spy x Family (01-38)";
    let (landed, state) = import("spypack", second, &[], starts).await;
    assert_eq!(state, "imported");
    let of = |id, before| numbers(&landed, id, before);
    assert_eq!(of(first, "Family - "), (1..=12).collect::<Vec<_>>());
    assert_eq!(of(second, "Family - "), (13..=25).collect::<Vec<_>>());
    assert_eq!(of(third, "Family S2 - "), (1..=12).collect::<Vec<_>>());
}

/// `[Coalgirls]_Aikatsu_001-114` has the first show's name on every file and
/// stops thirteen episodes into the third.
#[tokio::test]
async fn a_pack_under_the_first_shows_name_is_split_where_each_begins() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second, third) = (15061, 20181, 20794);
    let starts = "[Coalgirls]_Aikatsu_001-114";
    let (landed, state) = import("aikatsupack", second, &[], starts).await;
    assert_eq!(state, "imported");
    let of = |id| numbers(&landed, id, "Aikatsu_");
    assert_eq!(of(first), (1..=50).collect::<Vec<_>>());
    assert_eq!(of(second), (51..=101).collect::<Vec<_>>());
    assert_eq!(of(third), (102..=114).collect::<Vec<_>>());
    assert_eq!(landed.len(), 3, "{landed:?}");
}

/// Two seasons under one name, in packs of the second, which its number 25
/// ends. One is confirmed in the picker.
#[tokio::test]
async fn a_pack_of_two_seasons_under_one_name_is_split_where_the_second_begins() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, first, second, show, before, picked) in [
        ("fatethrough", 10087, 11741, "Fate/Zero", 13, true),
        ("spythrough", 140960, 142838, "Spy x Family", 12, false),
    ] {
        let title = format!("[Group] {show} (01-25) (1080p) [Batch]");
        let show = show.replace('/', " ");
        let files = (1..=25).map(|n| format!("[Group] {show} - {n:02} (1080p).mkv"));
        let release = (title, files.collect());
        let pack = grabbed_as(hash, second, &[], release, &[]).await;
        let landed = if picked {
            let (landed, episodes) = confirm_and_import(&pack, second, |_| true).await;
            assert_eq!(
                episodes.into_keys().collect::<Vec<_>>(),
                Vec::from_iter(1..=12)
            );
            landed
        } else {
            import_downloaded(&pack, |_| true).await
        };
        let of = |id| numbers(&landed, id, &format!("{show} - "));
        assert_eq!(landed.keys().collect::<Vec<_>>(), [&first, &second]);
        assert_eq!(of(first), (1..=before).collect::<Vec<_>>());
        assert_eq!(of(second), (before + 1..=25).collect::<Vec<_>>());
    }
}

/// A few of an earlier season's files ticked alone could be read in its own
/// numbers: My Hero Academia's second season has 25 episodes, and a disc of a
/// season of twelve can have a thirteenth.
#[tokio::test]
async fn files_of_an_earlier_season_ticked_in_part_count_from_where_it_begins() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, target, season, title, last, ticked, held) in [
        (
            "heropart",
            100166,
            21856,
            "[Group] Boku no Hero Academia (01-63) (1080p)",
            63,
            14..=25,
            1..=12,
        ),
        (
            "heromiddle",
            100166,
            21856,
            "[Group] Boku no Hero Academia (01-63) (1080p)",
            63,
            20..=24,
            7..=11,
        ),
        (
            "kanojoone",
            154745,
            124410,
            "[Group] Kanojo, Okarishimasu (01-36) (1080p)",
            36,
            13..=13,
            1..=1,
        ),
    ] {
        let (show, _) = title.split_once(" (").unwrap();
        let files = (1..=last).map(|n| format!("{show} - {n:02} (1080p).mkv"));
        let release = (title.to_string(), files.collect());
        let pack = grabbed_as(hash, target, &[], release, &[]).await;
        let is_ticked = |name: &str| ticked.clone().any(|n| name.contains(&format!("- {n:02} ")));
        let (landed, _) = confirm_and_import(&pack, target, is_ticked).await;

        let before = format!("{} - ", show.trim_start_matches("[Group] "));
        let landed = numbers(&landed, season, &before);
        assert_eq!(landed, ticked.clone().collect::<Vec<_>>(), "{hash}");
        let row = series::get_by_anilist_id(&pack.fx.db, season)
            .await
            .unwrap()
            .unwrap();
        let tags = episode_tags::get_for_series(&pack.fx.db, row.id)
            .await
            .unwrap();
        let mut episodes: Vec<i32> = tags.into_keys().collect();
        episodes.sort_unstable();
        assert_eq!(episodes, held.collect::<Vec<_>>(), "{hash}");
    }
}

/// The whole of Stone Ocean confirmed in the picker for its second part: the
/// files past that part's 26 are no later series', however many are ticked.
#[tokio::test]
async fn a_pack_of_every_part_confirmed_for_the_second_goes_to_no_later_series() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let part_two = 146722;
    let title = "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 1+2+3) \
                 [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub] [Batch]";
    let before = "JoJo's Bizarre Adventure Part 6 - Stone Ocean - ";
    for (hash, ticked) in [
        ("stoneall", (1..=38).collect::<Vec<i32>>()),
        ("stonesome", vec![1, 20, 31, 38]),
    ] {
        let files = (1..=38).map(|n| format!("{before}{n:02}.mkv"));
        let release = (title.to_string(), files.collect());
        let pack = grabbed_as(hash, part_two, &[], release, &[]).await;
        let is_ticked = |name: &str| {
            ticked
                .iter()
                .any(|n| name.ends_with(&format!("- {n:02}.mkv")))
        };
        let (landed, episodes) = confirm_and_import(&pack, part_two, is_ticked).await;

        let own: Vec<i32> = ticked.into_iter().filter(|n| *n > 12).collect();
        assert_eq!(numbers(&landed, part_two, before), own, "{hash}");
        assert_eq!(landed.len(), 1, "{landed:?}");
        let own: Vec<i32> = own.into_iter().map(|n| n - 12).collect();
        assert_eq!(episodes.into_keys().collect::<Vec<_>>(), own, "{hash}");
    }
}

/// Break Time is shorts TVDB keeps with Re:Zero's specials. Confirmed for one
/// of them, the show's own seasons stay out of it, also when only one file is
/// ticked and nothing else is there for its episode. The specials still land.
#[tokio::test]
async fn a_shows_seasons_confirmed_for_its_shorts_are_not_filed_for_them() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (show, first, second) = (21355, 21780, 120700);
    let files: Vec<String> = [(0, 12), (1, 25), (2, 25)]
        .into_iter()
        .flat_map(|(season, last)| {
            (1..=last).map(move |n| format!("Season {season}/ReZERO - S{season:02}E{n:02}.mkv"))
        })
        .collect();
    for (hash, target, ticked, of_the_show, specials) in [
        (
            "shortsboth",
            second,
            &["S01E05", "S02E05"][..],
            &["S01E05"][..],
            0,
        ),
        ("shortsone", second, &["S02E05"][..], &[][..], 0),
        (
            "shortsfirst",
            first,
            &["S00", "S01E05", "S02E05"][..],
            &[][..],
            12,
        ),
    ] {
        let title = "[Group] Re Zero S1+S2+OVAs+Movies [BD][1080p]";
        let release = (title.to_string(), files.clone());
        let pack = grabbed_as(hash, target, &[], release, &[]).await;
        let is_ticked = |name: &str| ticked.iter().any(|tag| name.contains(tag));
        let (landed, episodes) = confirm_and_import(&pack, target, is_ticked).await;

        assert_eq!(landed[&target], Vec::<String>::new(), "{hash}");
        assert_eq!(episodes, BTreeMap::new(), "{hash}");
        let theirs = landed.get(&show).cloned().unwrap_or_default();
        let expected: Vec<String> = of_the_show
            .iter()
            .map(|tag| format!("ReZERO - {tag}.mkv"))
            .collect();
        assert_eq!(theirs, expected, "{hash}");
        let in_specials = landed_in(&pack.fx, "Specials").await;
        assert_eq!(in_specials[&target].len(), specials, "{hash}");
    }
}

/// A usenet job's folder can hold other jobs' episodes. They are no pack that
/// the one grabbed belongs to, also when one of them is another season's by
/// its name and the files are looked through again for it.
#[tokio::test]
async fn a_single_episode_is_not_judged_by_other_jobs_files() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (113813, 124410);
    let name = |n: i32| format!("[Group] Kanojo, Okarishimasu - {n:02} (1080p).mkv");
    let of_the_third = |n: i32| format!("[Group] Kanojo, Okarishimasu 3rd Season - {n:02}.mkv");
    for (hash, others, third, grabbed) in [
        ("SABnzbd_nzo_few", 5..=12, false, 14),
        ("SABnzbd_nzo_all", 1..=16, false, 17),
        ("SABnzbd_nzo_mix", 1..=16, true, 17),
    ] {
        let title = format!("[Group] Kanojo, Okarishimasu - {grabbed} (1080p)");
        let release = (title, vec![name(grabbed)]);
        let pack = grabbed_as(hash, second, &[], release, &[grabbed - 12]).await;
        let fx = &pack.fx;
        sqlx::query("UPDATE grabbed_torrents SET is_batch = 0")
            .execute(&fx.db)
            .await
            .unwrap();
        std::fs::create_dir_all(&fx.source_dir).unwrap();
        let thirds = (1..=2).filter(|_| third).map(of_the_third);
        for file in others.chain([grabbed]).map(name).chain(thirds) {
            std::fs::write(fx.source_dir.join(&file), &file).unwrap();
        }
        let mut client = ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]);
        client.protocol = "usenet";
        install_pool(
            &fx.state,
            vec![(1, Arc::new(client) as Arc<dyn DownloadClient>, true)],
        )
        .await;
        post_processing::run_once(&fx.state).await;

        let landed = landed_by_series(fx).await;
        assert!(!landed.contains_key(&first), "{landed:?}");
        if grabbed == 14 {
            assert_eq!(numbers(&landed, second, "Okarishimasu - "), [14]);
        }
    }
}

/// `Clannad After Story 2x01` to `2x24` is the target's by name, however many
/// episodes Clannad has before it. `2x25` is an entry of its own on AniList.
#[tokio::test]
async fn a_pack_of_two_tagged_seasons_is_filed_from_the_second() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (2167, 4181);
    let (landed, state) = import("clannadpack", second, &[first], "[Cerberus] Clannad").await;

    assert_eq!(state, "imported");
    let firsts = numbers(&landed, first, "Clannad 1x");
    assert_eq!(firsts, (1..=23).collect::<Vec<_>>());
    let seconds = numbers(&landed, second, "After Story 2x");
    assert_eq!(seconds[..24], (1..=24).collect::<Vec<_>>());
}

/// `Kizumonogatari 1-3` narrowed to the third film. The numbers are the three
/// films', and the third has one episode, so none is missing.
#[tokio::test]
async fn a_film_of_a_numbered_pack_misses_none_of_the_others() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (second, third) = (21399, 21400);
    let title = "[a-S_subs] Kizumonogatari 1-3 (BDRip 1080p x265 AC3)";
    let files = [
        "Kizumonogatari [HD]/kizumonogatari_-_01_-_iron-blooded.mkv",
        "Kizumonogatari [HD]/kizumonogatari_-_02_-_hot-blooded.mkv",
        "Kizumonogatari [HD]/kizumonogatari_-_03_-_cold-blooded.mkv",
    ];
    let release = (title.to_string(), files.map(str::to_string).to_vec());
    let pack = grabbed_as("kizuthird", third, &[second], release, &[1, 2, 3]).await;
    let fx = &pack.fx;
    fx.seed_grab_tags(title, &[1, 2, 3]).await;

    let landed = import_downloaded(&pack, |name| name == files[2]).await;

    let (state, _, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "imported");
    assert_eq!(landed[&second], Vec::<String>::new());
    assert_eq!(landed[&third].len(), 1, "{landed:?}");
    let episodes = targets_episodes(fx).await;
    assert_eq!(episodes, BTreeMap::from([(1, "completed".to_string())]));
    assert_eq!(short_import_warnings(fx).await, Vec::<String>::new());
}

/// `[Nekomoe kissaten&VCB-Studio] Kage no Jitsuryokusha ni Naritakute!`, both
/// seasons, each with an OVA numbered from 1.
fn eminence_in_shadow() -> (String, Vec<String>) {
    let title = "[喵萌奶茶屋&VCB-Studio] 想要成为影之实力者！ / Kage no Jitsuryokusha ni Naritakute! / 陰の実力者になりたくて! 10-bit 1080p HEVC BDRip [S1-S2 Reseed Fin]";
    let mut files = Vec::new();
    for (season, episodes) in [("", 20), (" S2", 12)] {
        let show =
            format!("[Nekomoe kissaten&VCB-Studio] Kage no Jitsuryokusha ni Naritakute!{season}");
        let folder = format!("[VCB-Studio] Kagejitsu/{show} [Ma10p_1080p]");
        let file = |number: &str| format!("{show} [{number}][Ma10p_1080p][x265_flac].mkv");
        files.extend((1..=episodes).map(|n| format!("{folder}/{}", file(&format!("{n:02}")))));
        files.push(format!("{folder}/SPs/{}", file("SP01")));
    }
    (title.to_string(), files)
}

/// The pack's title fits both seasons, and the Search page takes the first.
/// The second season's OVA is the second season's all the same.
#[tokio::test]
async fn a_seasons_ova_lands_in_that_seasons_specials() {
    const FIRST: i64 = 130298;
    const SECOND: i64 = 161964;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let ova = |season: &str| {
        vec![format!(
            "[Nekomoe kissaten&VCB-Studio] Kage no Jitsuryokusha ni Naritakute!{season} [SP01][Ma10p_1080p][x265_flac].mkv"
        )]
    };

    let firsts: Vec<i32> = (1..=20).collect();
    let seconds: Vec<i32> = (1..=12).collect();
    let release = eminence_in_shadow();
    let pack = grabbed_as("onlytheova", FIRST, &[SECOND], release, &firsts).await;
    let (landed, _) = confirm_and_import(&pack, FIRST, |name| name.contains("S2 [SP01]")).await;
    assert!(landed.values().all(Vec::is_empty), "{landed:?}");
    let specials = landed_in(&pack.fx, "Specials").await;
    assert_eq!(specials[&SECOND], ova(" S2"));
    assert_eq!(specials[&FIRST], Vec::<String>::new());
    let tags: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags")
        .fetch_one(&pack.fx.db)
        .await
        .unwrap();
    assert_eq!(tags, 0, "an OVA is no episode");

    for (hash, target, other, episodes) in [
        ("wholefirst", FIRST, SECOND, &firsts),
        ("wholesecond", SECOND, FIRST, &seconds),
    ] {
        let release = eminence_in_shadow();
        let pack = grabbed_as(hash, target, &[other], release, episodes).await;
        let landed = import_downloaded(&pack, |_| true).await;
        assert_eq!((landed[&FIRST].len(), landed[&SECOND].len()), (20, 12));
        let specials = landed_in(&pack.fx, "Specials").await;
        assert_eq!(specials[&FIRST], ova(""), "{hash}");
        assert_eq!(specials[&SECOND], ova(" S2"), "{hash}");
        let state = state_and_reason(&pack.fx.db, pack.fx.grab_id).await.0;
        assert_eq!(state, "imported", "{hash}");
    }
}

/// `[Judas] Clannad (Seasons 1-2 + OVAs)`: its specials are tagged `S02OVA01`,
/// in one word. Two entries of their own have the OVAs' names, and no file does.
#[tokio::test]
async fn an_ova_glued_to_its_season_lands_in_that_seasons_specials() {
    const FIRST: i64 = 2167;
    const SECOND: i64 = 4181;
    const TOMOYO: i64 = 4059;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Judas] Clannad (Seasons 1-2 + OVAs) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs] (Batch)";
    let folder =
        "[Judas] Clannad (Season 1-2 + OVAs) [BD1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs]";
    let ovas = |season: i32| [1, 2].map(|n| format!("[Judas] Clannad - S{season:02}OVA{n:02}.mkv"));
    let mut files = Vec::new();
    for (season, episodes) in [(1, 22), (2, 23)] {
        let folder = format!("{folder}/[Judas] Clannad S{season}");
        files.extend(
            (1..=episodes).map(|n| format!("{folder}/[Judas] Clannad - S{season:02}E{n:02}.mkv")),
        );
        files.extend(ovas(season).map(|name| format!("{folder}/Extras/{name}")));
    }
    for (hash, target, others, episodes) in [
        ("clannadfirst", FIRST, [SECOND, TOMOYO], 23),
        ("clannadsecond", SECOND, [FIRST, TOMOYO], 24),
    ] {
        let release = (title.to_string(), files.clone());
        let episodes: Vec<i32> = (1..=episodes).collect();
        let pack = grabbed_as(hash, target, &others, release, &episodes).await;
        let landed = import_downloaded(&pack, |_| true).await;
        assert_eq!((landed[&FIRST].len(), landed[&SECOND].len()), (22, 23));
        assert_eq!(landed[&TOMOYO], Vec::<String>::new(), "{hash}");
        let specials = landed_in(&pack.fx, "Specials").await;
        assert_eq!(specials[&FIRST], ovas(1), "{hash}");
        assert_eq!(specials[&SECOND], ovas(2), "{hash}");
        let state = state_and_reason(&pack.fx.db, pack.fx.grab_id).await.0;
        assert_eq!(state, "imported", "{hash}");
    }
}

/// `Mushoku Tensei` fits every entry of the franchise, and no file is called
/// anything else. The numbers alone say where the second cour begins.
#[tokio::test]
async fn a_pack_of_both_cours_under_one_name_is_split_by_its_numbers() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (108465, 127720);
    let title = "[SubsPlease] Mushoku Tensei (01-23) (540p) [Batch]";
    let files = [
        "01v2 (540p) [29FBA711]",
        "02v2 (540p) [314DDF37]",
        "03v2 (540p) [D46D4B8E]",
        "04v2 (540p) [C0F6CAC3]",
        "05v2 (540p) [261123BE]",
        "06v2 (540p) [4393A581]",
        "07v2 (540p) [258A6926]",
        "08v2 (540p) [BD1CB7A9]",
        "09v2 (540p) [19F4E2B6]",
        "10v2 (540p) [6288AD3B]",
        "11v2 (540p) [C113FAA6]",
        "12v2 (540p) [A2EB9A7C]",
        "13v2 (540p) [4F0CEF4C]",
        "14 (540p) [A1949050]",
        "15v2 (540p) [24A7C3BB]",
        "16v2 (540p) [4A76B947]",
        "17v2 (540p) [49FF64D4]",
        "18v2 (540p) [D78D2778]",
        "19v2 (540p) [3F32D047]",
        "20v2 (540p) [6553B6E7]",
        "21v2 (540p) [B0807D59]",
        "22 (540p) [F228E046]",
        "23 (540p) [80100CC7]",
    ]
    .map(|rest| format!("{title}/[SubsPlease] Mushoku Tensei - {rest}.mkv"));
    let release = (title.to_string(), files.to_vec());
    let episodes: Vec<i32> = (1..=23).collect();
    let pack = grabbed_as("mushokupack", first, &[], release, &episodes).await;
    let landed = import_downloaded(&pack, |_| true).await;

    assert_eq!(
        state_and_reason(&pack.fx.db, pack.fx.grab_id).await.0,
        "imported"
    );
    let of = |id| numbers(&landed, id, "Tensei - ");
    assert_eq!(of(first), (1..=11).collect::<Vec<_>>());
    assert_eq!(of(second), (12..=23).collect::<Vec<_>>());
}

/// The first two seasons numbered from 1 and grabbed for the second: `13` to
/// `24` are its own, not the third season's.
#[tokio::test]
async fn a_pack_from_the_first_season_on_adds_nothing_after_the_second() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (113813, 124410);
    let title = "[Group] Kanojo, Okarishimasu (01-24) (1080p) [Batch]";
    let files: Vec<String> = (1..=24)
        .map(|n| format!("{title}/[Group] Kanojo, Okarishimasu - {n:02} (1080p).mkv"))
        .collect();
    let release = (title.to_string(), files);
    let pack = grabbed_as("kanokaripack", second, &[], release, &[]).await;
    let landed = import_downloaded(&pack, |_| true).await;

    let of = |id| numbers(&landed, id, "Okarishimasu - ");
    assert_eq!(landed.keys().collect::<Vec<_>>(), [&first, &second]);
    assert_eq!(of(first), (1..=12).collect::<Vec<_>>());
    assert_eq!(of(second), (13..=24).collect::<Vec<_>>());
}

/// `[BlueLobster] Bananya (01-26)` (nyaa.si/view/1208412, posted in 2019) is
/// the seasons of 2016 and 2019 under one name.
async fn bananya(hash: &'static str, target: i64, library: &[i64]) -> BTreeMap<i64, Vec<i32>> {
    let title = "[BlueLobster] Bananya (01-26) [1080p] (Batch)";
    let files = (1..=26)
        .map(|n| format!("{title}/[BlueLobster] Bananya - {n:02} [1080p].mkv"))
        .collect();
    let release = (title.to_string(), files);
    let episodes: Vec<i32> = (1..=26).collect();
    let pack = grabbed_as(hash, target, library, release, &episodes).await;
    let landed = import_downloaded(&pack, |_| true).await;
    let of = |id: &i64| (*id, numbers(&landed, *id, "Bananya - "));
    landed.keys().map(of).collect()
}

/// AniList has the season of 2019 as a PREQUEL of the first and that of 2024
/// as its SEQUEL. All three have 13 episodes.
#[tokio::test]
async fn a_season_set_earlier_is_not_skipped_for_the_one_after_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, third) = (21704, 180599);
    let landed = bananya("bananyafirst", first, &[]).await;
    assert_eq!(landed[&first], (1..=13).collect::<Vec<_>>());
    assert_eq!(landed.get(&third), None);
}

/// The season of 2019 lists the one of 2016 as its SEQUEL, so AniList has no
/// episode before it. TVDB has the 13 the pack begins with.
#[tokio::test]
async fn a_sequel_that_aired_first_counts_on_from_the_season_behind_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (21704, 110881);
    let landed = bananya("bananyasecond", second, &[first]).await;
    assert_eq!(landed[&first], (1..=13).collect::<Vec<_>>());
    assert_eq!(landed[&second], (14..=26).collect::<Vec<_>>());
}

/// A pack titled `release` of files numbered from 1 to `last` under the name
/// `file`, taken for `target` with only that in the library: the numbers in
/// the old names of what landed where. Each series' are its episodes from 1.
async fn numbered_through(
    target: i64,
    (release, file): (&str, &str),
    last: i32,
) -> (GrabbedPack, BTreeMap<i64, Vec<i32>>) {
    let hash = format!("through{target}to{last}").leak();
    let title = format!("[Group] {release} (01-{last}) (1080p) [Batch]");
    let files = (1..=last)
        .map(|n| format!("{title}/[Group] {file} - {n:02} (1080p).mkv"))
        .collect();
    let pack = grabbed_as(hash, target, &[], (title, files), &[]).await;
    let landed = import_downloaded(&pack, |_| true).await;
    let before = format!("{file} - ");
    let mut numbered = BTreeMap::new();
    for id in landed.keys() {
        let numbers = numbers(&landed, *id, &before);
        let filed: Vec<i32> = sqlx::query_scalar(
            "SELECT t.episode_number FROM episode_quality_tags t JOIN series s ON s.id = t.series_id \
             WHERE s.anilist_id = ? AND t.state = 'completed' ORDER BY t.episode_number",
        )
        .bind(id)
        .fetch_all(&pack.fx.db)
        .await
        .unwrap();
        assert_eq!(
            filed,
            (1..=numbers.len() as i32).collect::<Vec<_>>(),
            "{id}"
        );
        numbered.insert(*id, numbers);
    }
    (pack, numbered)
}

/// The second season's offset has the 25 episodes of Fate/Zero in it, which
/// the show's own releases do not count.
#[tokio::test]
async fn a_show_that_follows_another_counts_from_its_own_first_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (19603, 20792);
    let show = "Fate stay night Unlimited Blade Works";
    let (_, landed) = numbered_through(second, (show, show), 25).await;
    assert_eq!(
        landed,
        BTreeMap::from([(first, (1..=12).collect()), (second, (13..=25).collect())])
    );
}

/// The old paths of the files in a series' folder.
async fn old_paths(fx: &ImportFixture, id: i64) -> Vec<String> {
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE anilist_id = ?")
        .bind(id)
        .fetch_one(&fx.db)
        .await
        .unwrap();
    let season = fx.media_root.path().join(folder).join("Season 01");
    let mut paths: Vec<_> = std::fs::read_dir(season)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "mkv"))
        .collect();
    paths.sort();
    let old = paths.iter().map(|p| std::fs::read_to_string(p).unwrap());
    old.collect()
}

/// Three seasons in folders of their own, each counted from 1 under the show's
/// name. The third has 16 episodes, more than the 13 before the second, and
/// the numbers of all three are no one run from the first season on.
#[tokio::test]
async fn a_season_in_a_folder_of_its_own_is_taken_beside_a_longer_one() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (second, show) = (112323, "Arifureta Shokugyou de Sekai Saikyou");
    let title = format!("[Group] {show} (Season 1-3) (1080p) [Batch]");
    let name = |season: i32, n: i32| {
        format!("{title}/Season {season}/[Group] {show} - {n:02} (1080p).mkv")
    };
    let files = [(1, 13), (2, 12), (3, 16)]
        .into_iter()
        .flat_map(|(season, last)| (1..=last).map(move |n| (season, n)))
        .map(|(season, n)| name(season, n))
        .collect();
    let release = (title.clone(), files);
    let pack = grabbed_as("arifuretafolders", second, &[], release, &[]).await;
    import_downloaded(&pack, |_| true).await;

    let own: Vec<String> = (1..=12).map(|n| name(2, n)).collect();
    assert_eq!(old_paths(&pack.fx, second).await, own);
}

/// The second part's files are the ones past the first part's episodes, which
/// stay in the download. That is so where the files state the season, and
/// where only the pack's title does.
#[rstest::rstest]
#[case::the_files_state_the_season(166873, "Mushoku Tensei S2", "Mushoku Tensei S2", 12, 12)]
#[case::the_title_alone_does(
    119661,
    "Re Zero kara Hajimeru Isekai Seikatsu S2",
    "Re Zero kara Hajimeru Isekai Seikatsu",
    13,
    12
)]
#[case::with_a_season_after_it(104578, "Shingeki no Kyojin S3", "Shingeki no Kyojin", 12, 10)]
#[case::with_no_season_after_it(155168, "Hataraku Maou-sama! S2", "Hataraku Maou-sama!", 12, 12)]
#[tokio::test]
async fn a_season_pack_gives_its_second_part_its_own_files(
    #[case] second: i64,
    #[case] release: &str,
    #[case] file: &str,
    #[case] before: i32,
    #[case] count: i32,
) {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let end = before + count;
    let (pack, landed) = numbered_through(second, (release, file), end).await;
    assert_eq!(
        landed,
        BTreeMap::from([(second, (before + 1..=end).collect())])
    );
    let (state, ..) = state_and_reason(&pack.fx.db, pack.fx.grab_id).await;
    assert_eq!(state, "imported");
}

/// One file short or one over, the numbers no longer say which are the second
/// part's.
#[rstest::rstest]
#[case::one_short(23)]
#[case::one_over(25)]
#[tokio::test]
async fn a_season_pack_that_does_not_fit_gives_its_second_part_nothing(#[case] last: i32) {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let second = 166873;
    let names = ("Mushoku Tensei S2", "Mushoku Tensei");
    let (pack, landed) = numbered_through(second, names, last).await;
    assert_eq!(landed, BTreeMap::from([(second, Vec::new())]));
    let (state, ..) = state_and_reason(&pack.fx.db, pack.fx.grab_id).await;
    assert_eq!(state, "pending");
}

/// Taken for the second part by the name of the first, an alternate title of
/// it here: `(01-25)` holds the first part's 13 episodes and its own 12.
#[rstest::rstest]
#[case::no_alternate_title("")]
#[case::the_first_parts_name("TIGER & BUNNY 2")]
#[case::the_shows_name("TIGER & BUNNY")]
#[tokio::test]
async fn an_alternate_title_leaves_the_first_part_its_files(#[case] alternate: &str) {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, second) = (117197, 151803);
    let title = "[Group] TIGER & BUNNY 2 (01-25) (1080p) [Batch]".to_string();
    let files = (1..=25)
        .map(|n| format!("{title}/[Group] TIGER & BUNNY 2 - {n:02} (1080p).mkv"))
        .collect();
    let hash = format!("alternate{}", alternate.len()).leak();
    let pack = grabbed_as(hash, second, &[], (title, files), &[]).await;
    sqlx::query("UPDATE series SET alternate_titles = ? WHERE id = ?")
        .bind(alternate)
        .bind(pack.fx.series_id)
        .execute(&pack.fx.db)
        .await
        .unwrap();
    let landed = import_downloaded(&pack, |_| true).await;
    let of = |id| numbers(&landed, id, "TIGER & BUNNY 2 - ");
    assert_eq!(of(first), (1..=13).collect::<Vec<_>>());
    assert_eq!(of(second), (14..=25).collect::<Vec<_>>());
}
