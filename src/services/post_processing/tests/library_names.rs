//! Which library files an import retires: only those whose own name says
//! they are the episode. A flat folder holding a batch's specials and
//! extras beside its episodes keeps them through an upgrade.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::OLD_BODY;
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::models::{episode_tags, series};
use crate::services::anibridge;
use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode};
use crate::services::post_processing::{self, library_name_reading, name_is_the_series};
use crate::services::release_title::SeriesAnchors;
use crate::test_support::{YOUJO_SENKI_2, make_sequel};

async fn make_tv(fx: &ImportFixture) {
    sqlx::query("UPDATE series SET format = 'TV', episodes = 12 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
}

/// The series folder with `names` in it flat, episode 1's old file first.
fn flat_library(fx: &ImportFixture, names: &[&str]) -> std::path::PathBuf {
    let dir = fx.media_root.path().join("Show Title");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("[Old] Show Title - 01 [DVD 480p].mkv"), OLD_BODY).unwrap();
    for name in names {
        std::fs::write(dir.join(name), format!("another video: {name}")).unwrap();
    }
    dir
}

/// Episode 1 of a better release, as a single-episode grab.
async fn episode_1_grab(hash: &str) -> ImportFixture {
    let files = ["[Group] Show Title - 01 (BD 1080p).mkv"];
    let fx = seed_import_fixture(
        hash,
        "[Group] Show Title - 01 (BD 1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    make_tv(&fx).await;
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(files[0]), b"video content").unwrap();
    fx
}

fn left_behind<'a>(dir: &std::path::Path, names: &[&'a str]) -> Vec<&'a str> {
    names
        .iter()
        .copied()
        .filter(|name| !dir.join(name).exists())
        .collect()
}

const BESIDE_EPISODE_1: [&str; 13] = [
    "[Old] Show Title - 02 [DVD 480p].mkv",
    "[Old] Show Title - OVA 01 [DVD 480p].mkv",
    "[Old] Show Title - SP1 [DVD 480p].mkv",
    "[Old] Show Title - Special 01 [DVD 480p].mkv",
    "[Old] Show Title - Picture Drama 01 [DVD 480p].mkv",
    "[Old] Show Title - Recap 01 [DVD 480p].mkv",
    "[Old] Show Title - Movie 1 [DVD 480p].mkv",
    "[Old] Show Title - Mini Anime 01 [DVD 480p].mkv",
    "[Old] Show Title S2 - 01 [DVD 480p].mkv",
    "[Old] Show Title 2nd Season - 01 [DVD 480p].mkv",
    "[Old] Show Title - Bonus 01 [DVD 480p].mkv",
    "[Old] Show Title R2 - 01 [DVD 480p].mkv",
    "[Old] Show Title II - 01 [DVD 480p].mkv",
];

/// A person's pick, no recycle bin: episode 1's old file goes, nothing
/// else that reads as number 1 does.
#[tokio::test]
async fn an_upgrade_retires_only_the_episode_s_own_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = episode_1_grab("libnames1").await;
    let dir = flat_library(&fx, &BESIDE_EPISODE_1);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(
        !dir.join("[Old] Show Title - 01 [DVD 480p].mkv").exists(),
        "episode 1's old file was replaced"
    );
    assert!(dir.join("Season 01/Show Title - S01E01.mkv").exists());
    let gone = left_behind(&dir, &BESIDE_EPISODE_1);
    assert!(
        gone.is_empty(),
        "deleted with episode 1's old file: {gone:?}"
    );
}

/// The upgrade search or RSS: the release is judged an upgrade over each
/// file it would retire, so the list itself must hold only the episode.
#[tokio::test]
async fn an_automatic_upgrade_retires_only_the_episode_s_own_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = episode_1_grab("libnames2").await;
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    crate::models::grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    let dir = flat_library(&fx, &BESIDE_EPISODE_1);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(!dir.join("[Old] Show Title - 01 [DVD 480p].mkv").exists());
    let gone = left_behind(&dir, &BESIDE_EPISODE_1);
    assert!(
        gone.is_empty(),
        "deleted with episode 1's old file: {gone:?}"
    );
}

const CODE_GEASS: [&str; 2] = [
    "Code Geass: Hangyaku no Lelouch",
    "Code Geass: Lelouch of the Rebellion",
];

fn reading(name: &str, aliases: &[&str], specials_are_episodes: bool) -> Option<Option<i32>> {
    let anchors = SeriesAnchors::new(aliases).with_specials_as_episodes(specials_are_episodes);
    library_name_reading(name, &anchors, specials_are_episodes)
}

#[test]
fn names_that_say_they_are_the_episode() {
    for name in [
        "Show Title - S01E01 - The First Day.mkv",
        "Season 01/Show Title - S01E01.mkv",
        "[Group] Show Title - 01 [1080p].mkv",
        "[Group] Show Title - 01v2 (BD 1080p).mkv",
        "Show Title - 01 - The First Day.mkv",
        "[Group] Show Title [01][1080p].mkv",
        "[Group]Show_Title_01_[1080p].mkv",
        "Show Title 01.mkv",
        "Show Title - S01E01.strm",
    ] {
        assert_eq!(reading(name, &["Show Title"], false), Some(None), "{name}");
    }
    // An OVA entry's `OVA 01` is its episode 1.
    assert_eq!(
        reading(
            "[Group] Show Title - OVA 01 [BD].mkv",
            &["Show Title"],
            true
        ),
        Some(None)
    );
    assert_eq!(
        reading(
            "[Group] Kaiju No. 8 - 08 [1080p].mkv",
            &["Kaiju No. 8"],
            false
        ),
        Some(None)
    );
    // A shorter name, and Ryokan's own sanitized one.
    for name in [
        "[Old] Code Geass - Hangyaku no Lelouch - 01 [DVD].mkv",
        "[Old] Code Geass - 01 [DVD].mkv",
        "Code Geass_ Hangyaku no Lelouch - 01.mkv",
        "Code Geass - Lelouch of the Rebellion - 01 - The Day a New Demon was Born.mkv",
    ] {
        assert_eq!(reading(name, &CODE_GEASS, false), Some(None), "{name}");
    }
}

#[test]
fn names_that_do_not() {
    for name in [
        "[Old] Show Title - OVA 01 [DVD].mkv",
        "[Old] Show Title - SP1 [DVD].mkv",
        "[Old] Show Title - Special 01 [DVD].mkv",
        "[Old] Show Title - 01 OVA [DVD].mkv",
        "[Old] Show Title - Picture Drama 01 [DVD].mkv",
        "[Old] Show Title - Recap 01 [DVD].mkv",
        "[Old] Show Title - Movie 1 [DVD].mkv",
        "[Old] Show Title - Mini Anime 01 [DVD].mkv",
        "[Old] Show Title - Bonus 01 [DVD].mkv",
        "[Old] Show Title - NCOP1v2 [DVD].mkv",
    ] {
        assert_eq!(reading(name, &["Show Title"], false), None, "{name}");
    }
    // Another entry's name.
    for name in [
        "[Old] Code Geass R2 - 01 [DVD].mkv",
        "[Old] Code Geass - Hangyaku no Lelouch R2 - 01 [DVD].mkv",
    ] {
        assert_eq!(reading(name, &CODE_GEASS, false), None, "{name}");
    }
    // The number is the name's own.
    assert_eq!(
        reading("Kaiju No. 8 - Mission Recon.mkv", &["Kaiju No. 8"], false),
        None
    );
}

#[test]
fn a_season_marker_outside_a_tag_is_handed_back() {
    assert_eq!(
        reading("[Old] Show Title S2 - 01 [DVD].mkv", &["Show Title"], false),
        Some(Some(2))
    );
    assert_eq!(
        reading("[Old] Show Title II - 01 [DVD].mkv", &["Show Title"], false),
        Some(Some(2))
    );
    assert_eq!(
        reading(
            "[Old] Show Title 2nd Season - 01 [DVD].mkv",
            &["Show Title"],
            false
        ),
        Some(Some(2))
    );
    assert_eq!(
        reading(
            "[Group] Show Title S1 - 01 [1080p].mkv",
            &["Show Title"],
            false
        ),
        Some(None)
    );
    // A sequel's own marker, whatever its names call the season.
    for name in [
        "[Group] Show Title S2 - 01 [1080p].mkv",
        "[Group] Show Title II - 01 [1080p].mkv",
        "[Group] Show Title Season 2 - 01 [1080p].mkv",
    ] {
        assert_eq!(
            reading(name, &["Show Title 2nd Season"], false),
            Some(Some(2)),
            "{name}"
        );
    }
}

/// The first season's episode 2 as Ryokan and two groups name it. Every
/// word is in the second season's name, and `S01` is on every season.
const FIRST_SEASONS_EPISODE_2: [&str; 3] = [
    "[HorribleSubs] Youjo Senki - 02 [1080p].mkv",
    "[Judas] Youjo Senki - S01E02.mkv",
    "Season 01/Saga of Tanya the Evil - S01E02.mkv",
];

/// Episode 2 of Youjo Senki II, in a folder that holds the first season's
/// too.
async fn youjo_senki_2_grab(hash: &str) -> ImportFixture {
    anibridge::seed_tvdb_placements_for_tests(&[(YOUJO_SENKI_2.anilist_id, 1, 2, Some(0))]).await;
    let files = ["[SubsPlease] Youjo Senki S2 - 02 (1080p).mkv"];
    let title = "[SubsPlease] Youjo Senki S2 - 02 (1080p)";
    let fx = seed_import_fixture(hash, title, &[2], false, &files).await;
    make_sequel(&fx.db, fx.series_id, &YOUJO_SENKI_2).await;
    write_sources(&fx, &files);
    for name in FIRST_SEASONS_EPISODE_2 {
        write_beside(&fx, name);
    }
    fx
}

fn write_beside(fx: &ImportFixture, name: &str) -> std::path::PathBuf {
    let path = fx.media_root.path().join("Show Title").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("another video: {name}")).unwrap();
    path
}

#[tokio::test]
async fn an_upgrade_in_a_sequels_folder_leaves_the_first_seasons_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let fx = youjo_senki_2_grab("sequelfolder").await;
    let old = [
        write_beside(&fx, "[Erai-raws] Youjo Senki II - 02 [480p].mkv"),
        write_beside(&fx, "Season 1/Youjo Senki II - S01E02.mkv"),
    ];

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    for path in &old {
        assert!(!path.exists(), "{} is still there", path.display());
    }
    let dir = fx.media_root.path().join("Show Title");
    let gone = left_behind(&dir, &FIRST_SEASONS_EPISODE_2);
    assert!(gone.is_empty(), "the first season's went too: {gone:?}");
}

/// The same while only the film between the two seasons is known to come
/// before: a refresh caches the series' own relations first, and a throttled
/// AniList can leave the film's for the next sweep.
#[tokio::test]
async fn the_first_seasons_episode_stays_before_that_season_is_cached() {
    use crate::test_support::Sequel;
    const FILM_FIRST: Sequel = Sequel {
        prequel_id: 100878,
        prequel_romaji: "Youjo Senki Movie",
        prequel_english: "Saga of Tanya the Evil - the Movie -",
        prequel_episodes: 1,
        ..YOUJO_SENKI_2
    };
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let fx = youjo_senki_2_grab("sequelhalfwalked").await;
    make_sequel(&fx.db, fx.series_id, &FILM_FIRST).await;
    sqlx::query("DELETE FROM provider_relations_cache WHERE related_provider_id = 21613")
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM provider_metadata_cache WHERE provider_id = 21613")
        .execute(&fx.db)
        .await
        .unwrap();
    let old = [
        write_beside(&fx, "[Erai-raws] Youjo Senki II - 02 [480p].mkv"),
        write_beside(&fx, "Season 1/Youjo Senki II - S01E02.mkv"),
        write_beside(&fx, "Season 1/Saga of Tanya the Evil Season 2 - S01E02.mkv"),
    ];

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    for path in &old {
        assert!(!path.exists(), "{} is still there", path.display());
    }
    let dir = fx.media_root.path().join("Show Title");
    let gone = left_behind(&dir, &FIRST_SEASONS_EPISODE_2);
    assert!(gone.is_empty(), "the first season's went too: {gone:?}");
}

/// A file Ryokan imported for the series is the series' own, whatever name
/// the series had then.
#[tokio::test]
async fn a_file_ryokan_imported_is_retired_under_any_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let fx = youjo_senki_2_grab("sequelimported").await;
    let name = "Season 01/Youjo Senki - S01E02.mkv";
    write_beside(&fx, name);
    let release = "[Erai-raws] Youjo Senki II - 02 [480p]";
    let class = crate::services::source::classify_release_sync(release, None);
    episode_tags::record_grab(&fx.db, fx.series_id, 2, &class, release, "", 1, false)
        .await
        .unwrap();
    episode_tags::mark_grab_history_completed(
        &fx.db,
        fx.series_id,
        2,
        "Youjo Senki - S01E02.mkv",
        1,
    )
    .await
    .unwrap();
    let row = series::get_by_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap();
    let root = fx.media_root.path().to_string_lossy().into_owned();
    let files = crate::services::media::scan_series_folder(&root, "Show Title").await;
    assert_eq!(files.len(), 4, "{files:?}");

    let retired = post_processing::files_to_retire(
        &fx.db,
        crate::models::log::LogCategory::Library,
        &row,
        files,
        "E02",
    )
    .await;

    let names: Vec<&str> = retired.iter().map(|f| f.filename.as_str()).collect();
    assert_eq!(names, vec![name]);
}

/// Whose a file is that says no season: judged against the rest of the
/// franchise, and never the series' on a guess.
#[test]
fn a_name_without_a_season_is_compared_with_the_franchise() {
    let node = |id: i64, romaji: &str, english: &str| GraphNode {
        id,
        title_romaji: romaji.to_string(),
        title_english: english.to_string(),
        format: "TV".to_string(),
        episodes: Some(12),
        ..Default::default()
    };
    let edge = |from: i64, to: i64| GraphEdge {
        from,
        to,
        relation: "SEQUEL".to_string(),
    };
    let graph = FranchiseGraph {
        nodes: vec![
            node(21613, "Youjo Senki", "Saga of Tanya the Evil"),
            node(135865, "Youjo Senki II", "Saga of Tanya the Evil Season 2"),
            node(140960, "SPY×FAMILY", "SPY x FAMILY"),
            node(142838, "SPY×FAMILY Part 2", "SPY x FAMILY Cour 2"),
            node(18897, "Nisekoi", "Nisekoi"),
            node(20876, "Nisekoi:", "Nisekoi:"),
        ],
        edges: vec![
            edge(21613, 135865),
            edge(140960, 142838),
            edge(18897, 20876),
        ],
        ..Default::default()
    };
    for (series, later, name, own) in [
        (
            135865,
            true,
            "[HorribleSubs] Youjo Senki - 02 [1080p].mkv",
            false,
        ),
        (135865, true, "[Judas] Youjo Senki - S01E02.mkv", false),
        (
            135865,
            true,
            "Season 01/Youjo Senki II - S01E02 - Title.mkv",
            true,
        ),
        (
            135865,
            true,
            "Saga of Tanya the Evil Season 2 - S01E02.mkv",
            true,
        ),
        (
            21613,
            false,
            "[HorribleSubs] Youjo Senki - 02 [1080p].mkv",
            true,
        ),
        (21613, false, "[Judas] Youjo Senki - S01E02.mkv", true),
        // Ryokan's name for the second season's, in the first one's folder.
        (21613, false, "Youjo Senki II - S01E02 - Title.mkv", false),
        (142838, true, "SPY x FAMILY - S01E02.mkv", false),
        (142838, true, "SPY x FAMILY Part 2 - S01E02.mkv", true),
        // Only a mark tells them apart, and a file name can drop one.
        (20876, false, "Nisekoi - S01E02.mkv", false),
        // Nothing but the number says whose it is.
        (135865, true, "S01E02.mkv", false),
        (21613, false, "S01E02.mkv", true),
    ] {
        let franchise = graph.build(series, &[]).unwrap();
        assert_eq!(
            name_is_the_series(Some(&franchise), name, later),
            own,
            "{series}: {name}"
        );
    }
    // With no metadata cached, a later season's folder is given nothing.
    assert!(name_is_the_series(None, "Show Title - S01E02.mkv", false));
    assert!(!name_is_the_series(None, "Show Title - S01E02.mkv", true));
}
