//! Which library files an import retires: only those whose own name says
//! they are the episode. A flat folder holding a batch's specials and
//! extras beside its episodes keeps them through an upgrade.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::OLD_BODY;
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::models::{episode_tags, series};
use crate::services::anibridge;
use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode};
use crate::services::post_processing::{
    self, episode_is_in_doubt, library_name_reading, name_is_the_series,
    without_the_titles_brackets,
};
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

/// An automatic upgrade when `automatic`, else a person's pick, over
/// `files` in the season folder, written in that order (which of two files a
/// folder lists first is the disk's to say). The library scan has put the
/// episode on record first. Returns how the grab ended, and the videos that
/// are there after it with whether each is the new one.
async fn upgraded_over(
    hash: &str,
    automatic: bool,
    files: &[&str],
) -> (String, Vec<(String, bool)>) {
    let fx = episode_1_grab(hash).await;
    sqlx::query("DELETE FROM episode_quality_tags")
        .execute(&fx.db)
        .await
        .unwrap();
    if automatic {
        sqlx::query(
            "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
        )
        .execute(&fx.db)
        .await
        .unwrap();
        crate::models::grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
            .await
            .unwrap();
    }
    let season = fx.media_root.path().join("Show Title/Season 01");
    std::fs::create_dir_all(&season).unwrap();
    for name in files {
        std::fs::write(season.join(name), format!("another video: {name}")).unwrap();
    }
    post_processing::scan_library_for_unclassified(&fx.state).await;
    // An import's file has a name without a quality, and its row has one.
    sqlx::query(
        "UPDATE episode_quality_tags SET source = 'Web', resolution = '720p',
             web_kind = 'WEB-DL', quality_tag = 'WEB-720p' WHERE source = 'Unknown'",
    )
    .execute(&fx.db)
    .await
    .unwrap();

    post_processing::run_once(&fx.state).await;

    let mut left: Vec<(String, bool)> = std::fs::read_dir(&season)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext != "nfo"))
        .map(|path| {
            let is_new = std::fs::read(&path).unwrap() == b"video content";
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                is_new,
            )
        })
        .collect();
    left.sort();
    (state_and_reason(&fx.db, fx.grab_id).await.0, left)
}

/// The commentary of an episode kept beside it stays, whoever chose the
/// release and whatever the two files are named. The episode's old file goes
/// if its name says it is the episode.
#[tokio::test]
async fn an_upgrade_leaves_the_commentary_beside_the_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    const NEW: &str = "Show Title - S01E01.mkv";
    let copies = [
        "Show Title - S01E01 [Commentary].mkv",
        "Show Title - S01E01 - A Title - Commentary.mkv",
        "Show Title - S01E01 [1080p BluRay] [Commentary].mkv",
        "Show Title - 01 (Audio Commentary) [BD].mkv",
        "[Old] Show Title 01 [DVD 480p].Audio Commentary.mp4",
    ];
    let mut wrong = Vec::new();
    for (at, copy) in copies.into_iter().enumerate() {
        for (which, (old, goes)) in [
            // By the name the new file gets, and by another.
            (NEW, true),
            ("Show Title - S01E01 [DVD 480p].mkv", true),
            ("01 [DVD 480p].mkv", false),
        ]
        .into_iter()
        .enumerate()
        {
            for automatic in [false, true] {
                let files = match (at + which) % 2 {
                    0 => [old, copy],
                    _ => [copy, old],
                };
                let hash = format!("commentary{at}{which}{automatic}");
                let left = upgraded_over(&hash, automatic, &files).await;
                let mut expected = vec![(NEW.to_string(), true), (copy.to_string(), false)];
                expected.extend((!goes).then(|| (old.to_string(), false)));
                expected.sort();
                if left != ("imported".to_string(), expected) {
                    wrong.push(format!("automatic={automatic} {files:?}: {left:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// With no other file of the episode, the commentary is the episode's file
/// for the page and for Delete, and so for an upgrade.
#[tokio::test]
async fn an_upgrade_replaces_a_commentary_with_no_episode_beside_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let beside = "Show Title - S01E02 [DVD 480p].mkv";
    for automatic in [false, true] {
        let copy = "Show Title - S01E01 [DVD 480p] [Commentary].mkv";
        let hash = format!("lonecommentary{automatic}");
        let left = upgraded_over(&hash, automatic, &[copy, beside]).await;
        let expected = [("Show Title - S01E01.mkv", true), (beside, false)];
        let expected = expected.map(|(name, new)| (name.to_string(), new)).to_vec();
        assert_eq!(left, ("imported".to_string(), expected));
    }
}

/// The download is the commentary itself, which is in the library: it is
/// not put in the episode's place.
#[tokio::test]
async fn a_commentary_grabbed_again_does_not_replace_the_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = episode_1_grab("commentaryagain").await;
    let copy = "Show Title - S01E01 [Commentary].mkv";
    let dir = flat_library(&fx, &[]);
    std::fs::write(dir.join(copy), b"video content").unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let old = dir.join("[Old] Show Title - 01 [DVD 480p].mkv");
    assert_eq!(std::fs::read_to_string(old).unwrap(), OLD_BODY);
    assert!(dir.join(copy).exists());
    assert!(!dir.join("Season 01/Show Title - S01E01.mkv").exists());
}

/// An unrelated show's episode 1 in the folder, tagged or not, is no old
/// file of the series' episode 1, for a person's pick or an automatic one.
#[tokio::test]
async fn an_upgrade_leaves_another_show_s_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let theirs = [
        "JoJo's Bizarre Adventure - S01E01 [480p].mkv",
        "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 01 [480p].mkv",
    ];
    for (hash, automatic) in [("libnames376a", false), ("libnames376b", true)] {
        let fx = episode_1_grab(hash).await;
        if automatic {
            sqlx::query(
                "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' \
                 WHERE id = 1",
            )
            .execute(&fx.db)
            .await
            .unwrap();
            crate::models::grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
                .await
                .unwrap();
        }
        let dir = flat_library(&fx, &theirs);
        post_processing::run_once(&fx.state).await;
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert!(!dir.join("[Old] Show Title - 01 [DVD 480p].mkv").exists());
        let gone = left_behind(&dir, &theirs);
        assert!(gone.is_empty(), "deleted: {gone:?}");
    }
}

/// The same after a Re-classify of the episode, which puts the file on
/// record under its path in the series folder.
#[tokio::test]
async fn an_upgrade_leaves_another_show_s_file_that_was_reclassified() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, automatic) in [("libnames376c", false), ("libnames376d", true)] {
        let fx = episode_1_grab(hash).await;
        if automatic {
            sqlx::query(
                "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' \
                 WHERE id = 1",
            )
            .execute(&fx.db)
            .await
            .unwrap();
            crate::models::grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
                .await
                .unwrap();
        }
        let season = fx.media_root.path().join("Show Title/Season 1");
        std::fs::create_dir_all(&season).unwrap();
        let theirs = season.join("JoJo's Bizarre Adventure - S01E01 [DVD 480p].mkv");
        std::fs::write(&theirs, OLD_BODY).unwrap();
        sqlx::query("DELETE FROM episode_quality_tags")
            .execute(&fx.db)
            .await
            .unwrap();
        crate::handlers::library::crud::reclassify_on_disk_episode(&fx.state, fx.series_id, 1)
            .await
            .unwrap();
        post_processing::run_once(&fx.state).await;
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert!(theirs.exists(), "automatic={automatic}: deleted");
    }
}

/// JUJUTSU KAISEN 23 is titled "The Origin of Blind Obedience: 2". Kept by
/// hand under a name that puts the episode first, its file read as episode
/// 2, and importing episode 2 deleted it.
#[tokio::test]
async fn a_number_in_an_episode_title_does_not_retire_the_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let others = [
        "Jujutsu Kaisen - Episode 23 - The Origin of Blind Obedience - 2.mkv",
        "Jujutsu Kaisen E23 - The Origin of Blind Obedience - 2.mkv",
        "Jujutsu Kaisen 23 - The Origin of Blind Obedience - 2.mkv",
        "23 - The Origin of Blind Obedience - 2.mkv",
        "23. The Origin of Blind Obedience - 2.mkv",
        // These read as episode 2 still, and the import leaves them alone.
        "Jujutsu Kaisen - 23 The Origin of Blind Obedience - 2.mkv",
        "[EMBER] Jujutsu Kaisen - 23 The Origin of Blind Obedience - 2 [1080p].mkv",
        "Jujutsu Kaisen - 23. The Origin of Blind Obedience - 2.mkv",
        "Jujutsu Kaisen - [23] The Origin of Blind Obedience - 2.mkv",
        "Jujutsu Kaisen [23] - The Origin of Blind Obedience - 2.mkv",
        "Jujutsu Kaisen (23) - The Origin of Blind Obedience - 2.mkv",
        "Jujutsu Kaisen 07 The Origin of Blind Obedience - 2.mkv",
        "Jujutsu Kaisen 23, The Origin of Blind Obedience - 2.mkv",
        "Jujutsu Kaisen - 23 Fortress Battle, Round #2!.mkv",
        "Jujutsu Kaisen - 23 The Origin of Blind Obedience [2].mkv",
    ];
    let own = [
        "Jujutsu Kaisen - Episode 02 - For Myself.mkv",
        "Jujutsu Kaisen - 02 For Myself.mkv",
        "[Old] Jujutsu Kaisen - 02 [720p].mkv",
    ];
    let files = ["[Judas] Jujutsu Kaisen - S01E02.mkv"];
    let fx = seed_import_fixture("eptitle", files[0], &[2], false, &files).await;
    sqlx::query(
        "UPDATE series SET format = 'TV', episodes = 24, title = 'JUJUTSU KAISEN' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(files[0]), b"video content").unwrap();
    let dir = fx.media_root.path().join("Show Title");
    std::fs::create_dir_all(&dir).unwrap();
    for name in others.iter().chain(&own) {
        std::fs::write(dir.join(name), format!("another video: {name}")).unwrap();
    }

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let gone = left_behind(&dir, &others);
    assert!(gone.is_empty(), "deleted with episode 2: {gone:#?}");
    assert_eq!(left_behind(&dir, &own), own, "episode 2's old files");
}

const MARGINAL_4: &str = "MARGINAL#4: KISS kara Tsukuru Big Bang";

/// Files of the same folder that are not the imported episode: a show whose
/// own name holds an episode mark, and a sequel named by the first show's
/// name and a number.
#[tokio::test]
async fn a_number_in_a_show_s_name_does_not_retire_its_other_files() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let marginal = |n: i32, res: &str| {
        format!("[HorribleSubs] Marginal#4 - Kiss kara Tsukuru Big Bang - {n:02} [{res}].mkv")
    };
    let owned = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    for (tag, series, episode, download, old, others) in [
        (
            "marginal4",
            MARGINAL_4,
            4,
            marginal(4, "1080p"),
            marginal(4, "720p"),
            (5..=12).map(|n| marginal(n, "720p")).collect::<Vec<_>>(),
        ),
        (
            "digimon02",
            "Digimon Adventure",
            2,
            "Digimon Adventure - S01E02.mkv".to_string(),
            "Digimon Adventure - 02 - The Birth of Greymon.mkv".to_string(),
            owned(&[
                "Digimon Adventure 02 - 10 The Captive Digimon.mkv",
                "Digimon Adventure 02 - 13 His Master's Voice.mkv",
                "Digimon Adventure 02/Digimon Adventure 02 - 14 The Samurai of Sincerity.mkv",
            ]),
        ),
        (
            "blackjack21",
            "Black Jack",
            21,
            "Black Jack - S01E21.mkv".to_string(),
            "Black Jack - 21 - Some Title.mkv".to_string(),
            owned(&[
                "Black Jack 21 - 5 Some Title.mkv",
                "Black Jack 21 - 10 Some Title.mkv",
            ]),
        ),
    ] {
        let files: [&'static str; 1] = [Box::leak(download.into_boxed_str())];
        let fx = seed_import_fixture(tag, files[0], &[episode], false, &files).await;
        sqlx::query(
            "UPDATE series SET format = 'TV', episodes = 54, title = ?, title_romaji = ? WHERE id = ?",
        )
        .bind(series)
        .bind(series)
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
        std::fs::create_dir_all(&fx.source_dir).unwrap();
        std::fs::write(fx.source_dir.join(files[0]), b"video content").unwrap();
        let dir = fx.media_root.path().join("Show Title");
        for file in others.iter().chain([&old]) {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("{file} body")).unwrap();
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        let gone: Vec<_> = others.iter().filter(|f| !dir.join(f).exists()).collect();
        assert!(gone.is_empty(), "{tag}: deleted {gone:?}");
        assert!(!dir.join(&old).exists(), "{tag}: the old file was replaced");
    }
}

const CODE_GEASS: [&str; 2] = [
    "Code Geass: Hangyaku no Lelouch",
    "Code Geass: Lelouch of the Rebellion",
];

fn reading(name: &str, aliases: &[&str], specials_are_episodes: bool) -> Option<Option<i32>> {
    let anchors = SeriesAnchors::new(aliases).with_specials_as_episodes(specials_are_episodes);
    library_name_reading(name, &anchors, specials_are_episodes, false)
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
    // The episode's own title may hold a number, and the show's own name an
    // episode mark.
    for (name, show) in [
        (
            "Show Title - Episode 23 - The Origin of Blind Obedience - 2.mkv",
            "Show Title",
        ),
        (
            "Marginal#4 - Kiss kara Tsukuru Big Bang - 05.mkv",
            MARGINAL_4,
        ),
        (
            "Marginal#4 - Kiss kara Tsukuru Big Bang - 5.mkv",
            MARGINAL_4,
        ),
        ("Marginal#4 - 05.mkv", MARGINAL_4),
        ("Marginal#4 - Episode 04 - The Road.mkv", MARGINAL_4),
        ("Persona 4 - Episode 4 - The Road.mkv", "Persona 4"),
        // A number before the episode that is the show's, a season's or a
        // year.
        ("Mob Psycho 100 - 05 Some Title.mkv", "Mob Psycho 100"),
        ("3-gatsu no Lion - 05.mkv", "3-gatsu no Lion"),
        (
            "Fairy Tail - 100 Years Quest - 05.mkv",
            "Fairy Tail: 100 Years Quest",
        ),
        ("Show Title - Season 1 - 05.mkv", "Show Title"),
        (
            "Serial Experiments Lain [VHSRip] Vol.2 Knights - E07 Society.mkv",
            "Serial Experiments Lain",
        ),
        (
            "Serial Experiments Lain [VHSRip] Vol.2 Knights - 07.mkv",
            "Serial Experiments Lain",
        ),
        ("Cyborg 009 (1979) - 01.mkv", "Cyborg 009"),
        ("Show Title (2020) - 05 Some Title.mkv", "Show Title"),
        // Numbers after it are its title's.
        ("Show Title - 05 - 100 Years Later.mkv", "Show Title"),
        ("Show Title [05] The Plan 2.mkv", "Show Title"),
    ] {
        assert_eq!(reading(name, &[show], false), Some(None), "{name}");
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

/// What a person's Delete refuses: the number, never the show's name.
#[test]
fn only_a_second_number_leaves_the_episode_open() {
    let in_doubt = |name: &str, show: &str| {
        let anchors = SeriesAnchors::new(&[show]).with_specials_as_episodes(false);
        episode_is_in_doubt(name, &anchors, false)
    };
    for (name, show) in [
        ("05.mkv", "Jujutsu Kaisen"),
        ("JJK - 05.mkv", "Jujutsu Kaisen"),
        ("[Old] Jujutsu Kaisen - 02 [720p].mkv", "Jujutsu Kaisen"),
        (
            "Jujutsu Kaisen - S01E23 - The Origin of Blind Obedience - 2.mkv",
            "Jujutsu Kaisen",
        ),
        (
            "Jujutsu Kaisen - 23 - The Origin of Blind Obedience.mkv",
            "Jujutsu Kaisen",
        ),
        ("Mob Psycho 100 - 05 Some Title.mkv", "Mob Psycho 100"),
        ("Cyborg 009 (1979) - 01.mkv", "Cyborg 009"),
        ("Marginal#4 - 05.mkv", MARGINAL_4),
    ] {
        assert!(!in_doubt(name, show), "{name}");
    }
    for (name, show) in [
        (
            "Jujutsu Kaisen - 23 The Origin of Blind Obedience - 2.mkv",
            "Jujutsu Kaisen",
        ),
        (
            "JJK 23 The Origin of Blind Obedience - 2.mkv",
            "Jujutsu Kaisen",
        ),
        // The name's 2 is its season, and 02 the episode.
        (
            "Jujutsu Kaisen - 02 The Road - 1.mkv",
            "JUJUTSU KAISEN Season 2",
        ),
        ("Marginal#4 - 07 The Road.mkv", MARGINAL_4),
        ("Kaiju No. 8 - Mission Recon.mkv", "Kaiju No. 8"),
        ("[Old] Jujutsu Kaisen - OVA 01 [DVD].mkv", "Jujutsu Kaisen"),
    ] {
        assert!(in_doubt(name, show), "{name}");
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
    for name in [
        // No show's name.
        "23 - The Origin of Blind Obedience - 2.mkv",
        // The first number may be a sequel's (`Digimon Adventure 02 - 5
        // Title`).
        "Show Title 23 - The Origin of Blind Obedience - 2.mkv",
        "Show Title 151 - 100 Million Man!.mkv",
        // Marked as episode 5, and written like episode 10.
        "Show Title - Episode 5 - The Road - 10.mkv",
        "Show Title E5 - The Road - 10.mkv",
        // Another number before the one read: 23 may be the episode, and
        // 2 its title's.
        "Show Title - 23 The Road - 2.mkv",
        "Show Title - 23v2 The Road - 2.mkv",
        "Show Title - (23) The Road - 2.mkv",
        "Show Title 23_ The Road (Part One) - 2.mkv",
        "Show Title (2020) 23 The Road - 2.mkv",
        "Show Title S1 - 7 The Road - 2.mkv",
        "Show Title - 23 The Road, Round #2!.mkv",
        "Show Title - 23 The Road [2].mkv",
        "Show Title - 23 The Road, 2 of 3.mkv",
        // The same shape, title first: it stays beside its upgrade.
        "Show Title - 800 Million - 05.mkv",
    ] {
        assert_eq!(reading(name, &["Show Title"], false), None, "{name}");
    }
    // The show writes the number once, and not zero-padded.
    for name in [
        "3-gatsu no Lion - 03 Akari - 2.mkv",
        "3-gatsu no Lion - 3 Akari - 2.mkv",
        "Monster #8 - 8 The Road - 5.mkv",
        "Monster #8 - 23 The Road - 5.mkv",
    ] {
        let names = ["3-gatsu no Lion", "Monster #8"];
        assert_eq!(reading(name, &names, false), None, "{name}");
    }
    // The mark is the show's own, and the file's number is another.
    for name in [
        "Marginal#4 - 07 The Road.mkv",
        "Marginal#4 #7 - The Road.mkv",
        "Marginal#4 - Episode 07 - The Road - 2.mkv",
        "E7 AO - Ep 05 The Road.mkv",
    ] {
        assert_eq!(reading(name, &[MARGINAL_4, "E7 AO"], false), None, "{name}");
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

/// A name that is none of the series' leaves an upgrade beside its old file,
/// unless a person said in Library Import whose the file is.
#[tokio::test]
async fn a_file_matched_by_hand_is_retired_under_a_name_that_is_not_the_series() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let fx = youjo_senki_2_grab("matchedbyhand").await;
    let theirs = "Fairground Tales - 02 [480p].mkv";
    // Whose it is says nothing of which episode it is.
    let in_doubt = "Fairground Tales - 23 The Long Road - 2.mkv";
    write_beside(&fx, theirs);
    write_beside(&fx, in_doubt);
    write_beside(&fx, "Haunted Tales - 02 [480p].mkv");
    write_beside(&fx, "Fairground Tales - 02 [480p] [Commentary].mkv");
    let row = series::get_by_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap();
    let root = fx.media_root.path().to_string_lossy().into_owned();
    let retired = || async {
        let files = crate::services::media::scan_series_folder(&root, "Show Title").await;
        let library = crate::models::log::LogCategory::Library;
        let retired = post_processing::files_to_retire(&fx.db, library, &row, files, "E02").await;
        let names = retired.into_iter().map(|f| f.filename);
        names.collect::<Vec<String>>()
    };
    let there = crate::services::media::scan_series_folder(&root, "Show Title").await;
    let read_as_2 = there.iter().filter(|f| f.episode_number == 2);
    assert!(read_as_2.clone().any(|f| f.filename == in_doubt));
    assert!(retired().await.is_empty());
    for name in [theirs, in_doubt] {
        pick_by_hand(&fx, name, 2).await;
    }
    assert_eq!(retired().await, [theirs]);
}

/// The record Library Import leaves of the file `rel` of the series' folder,
/// matched by hand.
async fn pick_by_hand(fx: &ImportFixture, rel: &str, episode: i32) {
    let path = fx.media_root.path().join("Show Title").join(rel);
    let size = std::fs::metadata(&path).unwrap().len() as i64;
    let name = path.file_name().unwrap().to_str().unwrap();
    episode_tags::record_picked_by_hand(&fx.db, fx.series_id, episode, "", name, name, size)
        .await
        .unwrap();
}

/// The file keeps its name in the library, and the first season's may have
/// the same one in another folder. A link whose drive is gone has no size to
/// tell it by.
#[cfg(unix)]
#[tokio::test]
async fn an_upgrade_leaves_a_namesake_of_the_file_matched_by_hand() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    for (hash, linked) in [("namesakeofapick", false), ("linkednamesake", true)] {
        let fx = youjo_senki_2_grab(hash).await;
        let picked = write_beside(&fx, "Season 01/Youjo Senki - 02.mkv");
        let theirs = write_beside(&fx, "Youjo Senki - 02.mkv");
        if linked {
            std::fs::remove_file(&theirs).unwrap();
            std::os::unix::fs::symlink(theirs.with_file_name("gone.mkv"), &theirs).unwrap();
        }
        pick_by_hand(&fx, "Season 01/Youjo Senki - 02.mkv", 2).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert!(!picked.exists(), "{hash}");
        assert!(theirs.symlink_metadata().is_ok(), "{hash}");
    }
}

/// The AniList franchise of the Fate series in the provider caches, as the
/// metadata sync leaves it, with the library row as its entry `id`.
async fn make_fate(fx: &ImportFixture, id: i64) {
    use crate::models::{local_metadata, metadata_cache};
    use crate::services::anilist::RelatedEntry;
    let graph: FranchiseGraph = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/franchises/fate-zero.json"
    ))
    .unwrap();
    let node = |id: i64| graph.nodes.iter().find(|n| n.id == id);
    for entry in &graph.nodes {
        let mut detail = crate::test_support::finished_detail(
            entry.id,
            &entry.title_romaji,
            &entry.title_english,
            entry.episodes.unwrap_or(1),
        );
        detail.title_native = entry.title_native.clone();
        detail.format = entry.format.clone();
        detail.season_year = entry.season_year;
        detail.end_year = entry.end_year;
        detail.synonyms = entry.synonyms.clone();
        detail.relations = graph
            .edges
            .iter()
            .filter(|edge| edge.from == entry.id)
            .filter_map(|edge| Some((edge, node(edge.to)?)))
            .map(|(edge, to)| RelatedEntry {
                id: to.id,
                id_mal: to.mal_id,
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
        local_metadata::replace_relations_for_provider(&fx.db, entry.id, &detail)
            .await
            .unwrap();
        metadata_cache::upsert_provider(&fx.db, entry.id, None, &detail)
            .await
            .unwrap();
        if entry.id == id {
            metadata_cache::upsert(&fx.db, fx.series_id, id, None, &detail)
                .await
                .unwrap();
        }
    }
    let entry = node(id).unwrap();
    sqlx::query(
        "UPDATE series SET anilist_id = ?1, title = ?2, title_romaji = ?2, title_english = ?3, \
         title_native = ?4, format = ?5, episodes = ?6 WHERE id = ?7",
    )
    .bind(id)
    .bind(&entry.title_romaji)
    .bind(&entry.title_english)
    .bind(&entry.title_native)
    .bind(&entry.format)
    .bind(entry.episodes)
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
}

/// AniList writes the film's title with brackets in the middle, and Ryokan
/// names its file after it. The words before the bracket are the 2006
/// series' whole name.
#[tokio::test]
async fn an_upgrade_of_a_film_with_brackets_in_its_title_retires_the_old_copy() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let title = "[Beatrice-Raws] Fate stay night Heaven's Feel II - lost butterfly \
                 [BDRip 1280x720 HEVC Vorbis]";
    let files = [format!("{title}.mkv")];
    let files = [files[0].as_str()];
    let fx = seed_import_fixture("heavensfeel2", title, &[1], false, &files).await;
    make_fate(&fx, 21718).await;
    write_sources(&fx, &files);
    let old = [
        "Season 01/Fate_stay night [Heaven's Feel] II. lost butterfly - S01E01 [WEB 480p].mkv",
        "Fate stay night [Heaven's Feel] II. lost butterfly - S01E01 [WEB 480p].mkv",
    ]
    .map(|name| write_beside(&fx, name));
    let others = [
        "Fate_stay night [Heaven's Feel] I. presage flower - S01E01 [WEB 480p].mkv",
        "Fate_stay night [Heaven's Feel] III. spring song - S01E01 [WEB 480p].mkv",
        "Fate_stay night [Heaven's Feel] - S01E01 [WEB 480p].mkv",
        "Fate_stay night [Unlimited Blade Works] - S01E01 [WEB 480p].mkv",
        "Fate_stay night - S01E01 [WEB 480p].mkv",
    ];
    for name in others {
        write_beside(&fx, name);
    }

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    for path in &old {
        assert!(!path.exists(), "{} is still there", path.display());
    }
    let dir = fx.media_root.path().join("Show Title");
    let gone = left_behind(&dir, &others);
    assert!(gone.is_empty(), "another entry's went too: {gone:?}");
}

/// A sequel whose title opens with a bracket: its own files go, and the
/// first season's stay, whether that season is cached yet or not.
#[tokio::test]
async fn brackets_in_a_sequels_title_leave_the_first_seasons_file() {
    const OSHI_NO_KO_2: crate::test_support::Sequel = crate::test_support::Sequel {
        anilist_id: 166531,
        romaji: "[Oshi no Ko] 2nd Season",
        english: "[Oshi No Ko] Season 2",
        episodes: 13,
        prequel_id: 150672,
        prequel_romaji: "[Oshi no Ko]",
        prequel_english: "[Oshi No Ko]",
        prequel_episodes: 11,
    };
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(OSHI_NO_KO_2.anilist_id, 1, 2, Some(0))]).await;
    let media_root = tempfile::tempdir().unwrap();
    let dir = media_root.path().join("Oshi");
    std::fs::create_dir_all(&dir).unwrap();
    let own = [
        "[Oshi No Ko] Season 2 - S01E02.mkv",
        "[Oshi no Ko] 2nd Season - S01E02.mkv",
    ];
    for name in own.iter().chain(&["[Oshi No Ko] - S01E02.mkv"]) {
        std::fs::write(dir.join(name), name).unwrap();
    }
    for cached in [true, false] {
        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_sequel(&db, &OSHI_NO_KO_2).await;
        if !cached {
            for sql in [
                "DELETE FROM provider_relations_cache",
                "DELETE FROM provider_metadata_cache WHERE provider_id = 150672",
            ] {
                sqlx::query(sql).execute(&db).await.unwrap();
            }
        }
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let root = media_root.path().to_string_lossy();
        let files = crate::services::media::scan_series_folder(&root, "Oshi").await;
        assert_eq!(files.len(), 3, "{files:?}");

        let category = crate::models::log::LogCategory::Library;
        let retired = post_processing::files_to_retire(&db, category, &row, files, "E02").await;

        let mut names: Vec<&str> = retired.iter().map(|f| f.filename.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, own, "cached: {cached}");
    }
}

/// Only the whole of the series' own title before the tag is read past its
/// brackets.
#[test]
fn brackets_are_the_titles_only_in_the_whole_title() {
    let titles = [
        "Show Title [Long Road] II. Far Shore",
        "Show Title [Long Road] √A",
        "Show Title Other Name",
    ];
    let read = |name: &str| without_the_titles_brackets(&titles, name);
    for name in [
        "Show Title [Long Road] II. Far Shore - S01E01 [WEB 480p].mkv",
        "Season 01/Show Title [Long Road] II. Far Shore - S01E01 [WEB 480p].mkv",
    ] {
        let words = read(name).unwrap_or_else(|| panic!("{name}"));
        let named = crate::services::release_title::parse(&words).series_title;
        assert_eq!(
            named.as_deref(),
            Some("Show Title Long Road II Far Shore"),
            "{name}"
        );
    }
    for name in [
        "Show Title [Long Road] - S01E01.mkv",
        "Show Title [Long Road] III. Far Shore - S01E01.mkv",
        "Show Title II. Far Shore - S01E01.mkv",
        "[Group] Show Title [Long Road] II. Far Shore - S01E01.mkv",
        "Show Title [Long Road] II. Far Shore [WEB] - S01E01.mkv",
        // No first season's tag to say where the name ends.
        "Show Title [Long Road] II. Far Shore - S02E01.mkv",
        "Show Title [Long Road] II. Far Shore - 01.mkv",
        // Nothing to take out.
        "Show Title Long Road II. Far Shore - S01E01.mkv",
        // Brackets the title does not have.
        "Show Title (Other Name) - S01E01.mkv",
    ] {
        assert_eq!(read(name), None, "{name}");
    }
}

/// The library scan files the first season's episode under the release of
/// the series' own pack, when that left no history. That row is no import,
/// so an upgrade still leaves the file.
#[tokio::test]
async fn an_upgrade_leaves_a_first_seasons_file_the_scan_filed_under_a_release() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let fx = youjo_senki_2_grab("sequelscanned").await;
    let dir = fx.media_root.path().join("Show Title");
    let [untagged, theirs, translated] = FIRST_SEASONS_EPISODE_2;
    for name in [untagged, translated] {
        std::fs::remove_file(dir.join(name)).unwrap();
    }
    let pack = "[Group] Youjo Senki II (Batch) [480p]";
    let eps = [1, 2];
    let grab = crate::test_support::seed_grabbed_torrent(&fx.db, fx.series_id, "pack", pack, &eps);
    crate::models::grabbed_torrents::mark_imported(&fx.db, grab.await)
        .await
        .unwrap();
    post_processing::scan_library_for_unclassified(&fx.state).await;
    let row: (String, String, String) = sqlx::query_as(
        "SELECT release_title, release_group, file_name FROM episode_grab_history \
         WHERE series_id = ? AND episode_number = 2",
    )
    .bind(fx.series_id)
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(row, (pack.into(), String::new(), theirs.into()));
    let old = write_beside(&fx, "Season 1/Youjo Senki II - S01E02.mkv");

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(!old.exists(), "the series' own old file is still there");
    assert!(dir.join(theirs).exists(), "the first season's went too");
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

/// A pack put episode 2 there, the file was removed outside Ryokan, and the
/// episode was imported again: two finished rows, and Delete takes only the
/// newer. The scan then files episode 23's name under the pack's release, as
/// episode 2. That is the scan's word, so Delete still leaves the file.
#[tokio::test]
async fn a_file_the_scan_filed_under_a_release_is_still_in_doubt() {
    use super::import_guards::{ScriptedClient, cache_detail, seeding};
    use super::run_once::install_pool;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    super::pack_corpus::close_providers();
    let pack = "[Judas] Show Title (Season 1) [BD 1080p]";
    let files = [
        "[Judas] Show Title - S01E01.mkv",
        "[Judas] Show Title - S01E02.mkv",
    ];
    let fx = seed_import_fixture("packa", pack, &[1, 2], true, &files).await;
    cache_detail(&fx, 24).await;
    sqlx::query(
        "UPDATE series SET format = 'TV', episodes = 24, cumulative_offset_known = 1 WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    fx.seed_grab_tags(pack, &[1, 2]).await;
    write_sources(&fx, &files);
    let dir = fx.media_root.path().join("Show Title");
    std::fs::create_dir_all(&dir).unwrap();
    let theirs = dir.join("Show Title - 23 The Origin of Blind Obedience - 2.mkv");
    std::fs::write(&theirs, b"episode twenty-three, kept by hand").unwrap();
    let second = || {
        let season = std::fs::read_dir(dir.join("Season 01")).ok()?;
        season
            .flatten()
            .map(|e| e.path())
            .find(|p| p.to_string_lossy().contains("E02"))
    };
    let delete = || async {
        crate::handlers::library::episodes::delete_episode_file(
            State(fx.state.clone()),
            axum_htmx::HxRequest(false),
            Path((fx.series_id, 2)),
        )
        .await
        .status()
    };
    post_processing::run_once(&fx.state).await;
    std::fs::remove_file(second().expect("the pack's episode 2 was imported")).unwrap();
    // The second grab comes days later, so its row is the newer one.
    for table in ["episode_grab_history", "grabbed_torrents"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET grabbed_at = datetime(grabbed_at, '-2 days')"
        )))
        .execute(&fx.db)
        .await
        .unwrap();
    }

    let single = "[SubsPlease] Show Title - 02 (1080p)";
    let name = "[SubsPlease] Show Title - 02 (1080p) [B0C3D4E5].mkv";
    let source = fx.source_dir.parent().unwrap().join("second");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join(name), b"another video").unwrap();
    let id = crate::models::grabbed_torrents::record_grab(
        &fx.db,
        "singleb",
        single,
        fx.series_id,
        &[2],
        false,
    )
    .await
    .unwrap()
    .unwrap();
    crate::models::grabbed_torrents::set_download_client(&fx.db, id, Some(1))
        .await
        .unwrap();
    fx.seed_grab_tags(single, &[2]).await;
    let client = ScriptedClient::new(vec![
        seeding("packa", &fx.source_dir),
        seeding("singleb", &source),
    ])
    .with_files("singleb", &[name]);
    install_pool(&fx.state, vec![(1, std::sync::Arc::new(client) as _, true)]).await;
    post_processing::run_once(&fx.state).await;
    assert!(second().is_some(), "episode 2 was imported again");

    assert_eq!(delete().await, StatusCode::OK);
    assert!(second().is_none());
    post_processing::scan_library_for_unclassified(&fx.state).await;
    assert_eq!(delete().await, StatusCode::CONFLICT);
    assert!(
        theirs.exists(),
        "episode 23's file was deleted for episode 2"
    );
}
