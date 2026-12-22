//! Which library files an import retires: only those whose own name says
//! they are the episode. A flat folder holding a batch's specials and
//! extras beside its episodes keeps them through an upgrade.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::OLD_BODY;
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason};
use crate::services::post_processing::{self, library_name_reading};
use crate::services::release_title::SeriesAnchors;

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
