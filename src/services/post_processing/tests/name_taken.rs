//! A library file at the very name an import renders is that episode's
//! file, unless it is known to be something else. Settings accepts
//! templates whose names do not say enough for `split_by_own_name`, and such
//! a file must be judged and recycled like any other old one.

use std::collections::BTreeMap;
use std::path::Path;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, grab_state, landed, library_bodies, run_recording_deletes, tag_of_episode_1,
    worse_release_over_a_better_file, write_library_episode,
};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::models::{episode_tags, grabbed_torrents};
use crate::services::media::{self, EpisodeFile};
use crate::services::post_processing;
use crate::services::{anibridge, naming, own_season, source};
use crate::test_support::{STONE_OCEAN_2, Sequel, YOUJO_SENKI_2, make_sequel};

const WEB_480_FILE: &str = "[New] Show Title - 01 (480p WEB-DL).mkv";

/// Templates Settings accepts, with episode 1's title and the name they
/// give it.
const UNREAD_NAMES: [(&str, &str, &str); 3] = [
    ("{episode.number:00}{ext}", "", "01.mkv"),
    (
        "{episode.number:00} - {episode.title}{ext}",
        "Golden Spirits",
        "01 - Golden Spirits.mkv",
    ),
    (
        "{series.title} - S{season.number:00}E{episode.number:00} - {episode.title}{ext}",
        "Special",
        "Show Title - S01E01 - Special.mkv",
    ),
];

fn season_dir(fx: &ImportFixture) -> std::path::PathBuf {
    fx.media_root.path().join("Show Title").join("Season 01")
}

/// Sets the template and gives episode 1's library file the name it
/// renders, as an import under that template left it.
async fn use_template(fx: &ImportFixture, (template, title, name): (&str, &str, &str)) {
    naming::validate(naming::TemplateKind::EpisodeFile, template).expect("Settings accepts it");
    sqlx::query("UPDATE config SET episode_file_format = ? WHERE id = 1")
        .bind(template)
        .execute(&fx.db)
        .await
        .unwrap();
    if !title.is_empty() {
        sqlx::query(
            "INSERT INTO series_episode_metadata (series_id, episode_number, title, aired, source) \
             VALUES (?, 1, ?, '', 'anilist')",
        )
        .bind(fx.series_id)
        .bind(title)
        .execute(&fx.db)
        .await
        .unwrap();
    }
    let dir = season_dir(fx);
    std::fs::rename(dir.join("Show Title - S01E01.mkv"), dir.join(name)).unwrap();
}

/// A recycle bin beside the media root, set in the config.
async fn use_bin(fx: &ImportFixture) -> tempfile::TempDir {
    let bin = tempfile::TempDir::new().unwrap();
    sqlx::query("UPDATE config SET recycle_bin_path = ? WHERE id = 1")
        .bind(bin.path().to_string_lossy().into_owned())
        .execute(&fx.db)
        .await
        .unwrap();
    bin
}

/// The videos in the bin, by name and content.
fn binned(bin: &std::path::Path) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = post_processing::walk_video_files(bin)
        .into_iter()
        .map(|f| {
            let path = bin.join(&f.name);
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&path).unwrap(),
            )
        })
        .collect();
    found.sort();
    found
}

/// The report's first case: an automatic 480p grab over a BluRay file.
#[tokio::test]
async fn an_automatic_grab_does_not_overwrite_a_better_file_with_an_unread_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (i, case) in UNREAD_NAMES.into_iter().enumerate() {
        let hash = format!("takenauto{i}");
        let (fx, old) = worse_release_over_a_better_file(&hash, true).await;
        use_template(&fx, case).await;

        let deleted = run_recording_deletes(&fx, &hash, &[WEB_480_FILE]).await;

        assert_eq!(landed(&fx), vec![case.2.to_string()]);
        assert_eq!(library_bodies(&fx), vec![OLD_BODY], "{case:?}");
        assert_eq!(deleted, Vec::<String>::new(), "{case:?}");
        assert_eq!(grab_state(&fx, old).await, "imported", "{case:?}");
        let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
        assert_eq!(
            (state.as_str(), reason.as_str()),
            ("failed", post_processing::NOT_AN_UPGRADE_REASON),
            "{case:?}"
        );
        assert_eq!(tag_of_episode_1(&fx).await.0, "completed", "{case:?}");
    }
}

/// The report's second case: a person's pick lands, and the old file is in
/// the recycle bin with its subtitle. Nothing beside it goes.
#[tokio::test]
async fn a_picked_release_recycles_the_old_file_with_an_unread_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (i, case) in UNREAD_NAMES.into_iter().enumerate() {
        let hash = format!("takenpick{i}");
        let (fx, old) = worse_release_over_a_better_file(&hash, false).await;
        use_template(&fx, case).await;
        let bin = use_bin(&fx).await;
        let dir = season_dir(&fx);
        let subtitle = case.2.replace(".mkv", ".en.srt");
        std::fs::write(dir.join(&subtitle), "the old file's subtitle").unwrap();
        let beside = [
            "02.mkv",
            "OVA 01.mkv",
            "Picture Drama 01.mkv",
            "[Old] Show Title S2 - 01.mkv",
            "Show Title - S01E01 [Commentary].mkv",
        ];
        for name in beside {
            std::fs::write(dir.join(name), name).unwrap();
        }

        let deleted = run_recording_deletes(&fx, &hash, &[WEB_480_FILE]).await;

        assert_eq!(
            std::fs::read_to_string(dir.join(case.2)).unwrap(),
            "video content",
            "{case:?}"
        );
        assert_eq!(
            binned(bin.path()),
            vec![(case.2.to_string(), OLD_BODY.to_string())],
            "{case:?}"
        );
        assert!(!dir.join(&subtitle).exists(), "{case:?}");
        for name in beside {
            assert_eq!(
                std::fs::read_to_string(dir.join(name)).unwrap(),
                name,
                "{case:?}"
            );
        }
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{case:?}");
        assert_eq!(grab_state(&fx, old).await, "replaced", "{case:?}");
        assert_eq!(deleted, vec!["oldbd".to_string()], "{case:?}");
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE ?")
            .bind(format!("Left 'Season 01/{}'%", case.2))
            .fetch_one(&fx.db)
            .await
            .unwrap();
        assert_eq!(left, 0, "the log says a replaced file was left: {case:?}");
    }
}

/// A bin that cannot be written refuses the import, as for any other
/// upgrade.
#[tokio::test]
async fn an_unwritable_bin_keeps_the_old_file_with_an_unread_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _old) = worse_release_over_a_better_file("takenbin", false).await;
    use_template(&fx, UNREAD_NAMES[0]).await;
    let not_a_folder = fx.media_root.path().join("bin");
    std::fs::write(&not_a_folder, "a file").unwrap();
    sqlx::query("UPDATE config SET recycle_bin_path = ? WHERE id = 1")
        .bind(not_a_folder.to_string_lossy().into_owned())
        .execute(&fx.db)
        .await
        .unwrap();

    run_recording_deletes(&fx, "takenbin", &[WEB_480_FILE]).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY]);
    assert_ne!(grab_state(&fx, fx.grab_id).await, "imported");
    assert!(
        !season_dir(&fx).join(".01.mkv.ryokan-new").exists(),
        "the staged file is left behind"
    );
}

/// An automatic upgrade still lands under such a template.
#[tokio::test]
async fn an_automatic_upgrade_replaces_the_file_with_an_unread_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (BD 1080p).mkv"];
    let title = "[New] Show Title - 01 (BD 1080p)";
    let fx = seed_import_fixture("takenbetter", title, &[1], false, &files).await;
    write_sources(&fx, &files);
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    write_library_episode(&fx, 1);
    let web = "[Old] Show Title - 01 (480p WEB-DL)";
    let class = crate::services::source::classify_release_sync(web, None);
    crate::models::episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        1,
        &class,
        web,
        "Old",
        13,
        false,
    )
    .await
    .unwrap();
    crate::models::episode_tags::mark_completed(&fx.db, fx.series_id, &[1])
        .await
        .unwrap();
    use_template(&fx, UNREAD_NAMES[0]).await;
    let bin = use_bin(&fx).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx), vec!["01.mkv".to_string()]);
    assert_eq!(library_bodies(&fx), vec!["video content"]);
    assert_eq!(
        binned(bin.path()),
        vec![("01.mkv".to_string(), OLD_BODY.to_string())]
    );
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
}

/// The same release grabbed again is no upgrade of itself.
#[tokio::test]
async fn a_file_with_an_unread_name_is_not_upgraded_over_itself() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _old) = worse_release_over_a_better_file("takenself", false).await;
    use_template(&fx, UNREAD_NAMES[0]).await;
    let bin = use_bin(&fx).await;
    // A copy, so only the content says it is the same file.
    std::fs::write(season_dir(&fx).join("01.mkv"), "video content").unwrap();

    run_recording_deletes(&fx, "takenself", &[WEB_480_FILE]).await;

    assert_eq!(landed(&fx), vec!["01.mkv".to_string()]);
    assert_eq!(binned(bin.path()), Vec::new());
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
}

/// A library file can be a link to another drive. At the new file's name
/// it is the episode's whether or not that drive is there: an automatic
/// grab is judged against it, and a pick puts the link in the recycle bin.
/// The file it names is never touched.
#[cfg(unix)]
#[tokio::test]
async fn a_link_at_the_new_name_is_not_overwritten() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let default = (
        naming::DEFAULT_EPISODE_FILE_FORMAT,
        "",
        "Show Title - S01E01.mkv",
    );
    let mut run = 0;
    for case in [default, UNREAD_NAMES[0]] {
        for mounted in [true, false] {
            for automatic in [true, false] {
                run += 1;
                let what = format!("{} mounted={mounted} automatic={automatic}", case.2);
                let hash = format!("takenlink{run}");
                let (fx, old) = worse_release_over_a_better_file(&hash, automatic).await;
                use_template(&fx, case).await;
                let bin = use_bin(&fx).await;
                let drive = tempfile::TempDir::new().unwrap();
                let target = drive.path().join("episode 1.mkv");
                if mounted {
                    std::fs::write(&target, OLD_BODY).unwrap();
                }
                let link = season_dir(&fx).join(case.2);
                std::fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink(&target, &link).unwrap();

                let deleted = run_recording_deletes(&fx, &hash, &[WEB_480_FILE]).await;

                assert_eq!(landed(&fx), vec![case.2.to_string()], "{what}");
                if mounted {
                    assert_eq!(
                        std::fs::read_to_string(&target).unwrap(),
                        OLD_BODY,
                        "{what}"
                    );
                }
                assert_eq!(deleted, Vec::<String>::new(), "{what}");
                let staged = season_dir(&fx).join(format!(".{}.ryokan-new", case.2));
                assert!(!staged.exists(), "{what}: the staged file is left behind");
                assert!(fx.source_dir.join(WEB_480_FILE).exists(), "{what}");
                let recycled: Vec<std::path::PathBuf> = walkdir::WalkDir::new(bin.path())
                    .into_iter()
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path_is_symlink())
                    .filter_map(|e| std::fs::read_link(e.path()).ok())
                    .collect();
                let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
                if automatic {
                    assert_eq!(
                        std::fs::read_link(&link).ok(),
                        Some(target.clone()),
                        "{what}"
                    );
                    assert_eq!(recycled, Vec::<std::path::PathBuf>::new(), "{what}");
                    assert_eq!(grab_state(&fx, old).await, "imported", "{what}");
                    assert_eq!(
                        (state.as_str(), reason.as_str()),
                        ("failed", post_processing::NOT_AN_UPGRADE_REASON),
                        "{what}"
                    );
                    let (tag_state, _, release) = tag_of_episode_1(&fx).await;
                    assert_eq!(tag_state, "completed", "{what}");
                    assert!(release.starts_with("[Old]"), "{what}: {release}");
                } else {
                    assert!(!link.is_symlink(), "{what}");
                    assert_eq!(library_bodies(&fx), vec!["video content"], "{what}");
                    assert_eq!(recycled, vec![target.clone()], "{what}");
                    assert_eq!(state, "imported", "{what}: {reason}");
                }
            }
        }
    }
}

// ── The name belongs to something else ───────────────────────────────

const TAGGED: &str = "S{season.number:00}E{episode.number:00}{ext}";
const BARE: &str = "{episode.number:00}{ext}";

/// Twelve episodes after eleven, all in TVDB's season 1: there `S01E12` is
/// the second part's episode 1 and `S01E23` its episode 12.
const EIGHTY_SIX_2: Sequel = Sequel {
    anilist_id: 131586,
    romaji: "86: Eighty Six Part 2",
    english: "86 EIGHTY-SIX Part 2",
    episodes: 12,
    prequel_id: 116589,
    prequel_romaji: "86: Eighty Six",
    prequel_english: "86 EIGHTY-SIX",
    prequel_episodes: 11,
};

/// Thirteen after twelve, so `S01E13` is episode 1 and the name of
/// episode 13.
const SPY_FAMILY_2: Sequel = Sequel {
    anilist_id: 142838,
    romaji: "SPY×FAMILY Part 2",
    english: "SPY x FAMILY Cour 2",
    episodes: 13,
    prequel_id: 140960,
    prequel_romaji: "SPY×FAMILY",
    prequel_english: "SPY x FAMILY",
    prequel_episodes: 12,
};

/// More episodes than the first part has, so `S01E14` to `S01E22` are old
/// files' names and new ones' too.
const SENGOKU_YOUKO_2: Sequel = Sequel {
    anilist_id: 173694,
    romaji: "Sengoku Youko: Senma Konton-hen",
    english: "Sengoku Youko: The Thousandfold Chaos Arc",
    episodes: 22,
    prequel_id: 161476,
    prequel_romaji: "Sengoku Youko",
    prequel_english: "Sengoku Youko",
    prequel_episodes: 13,
};

/// TVDB's season 2 is this entry and the next one.
const REZERO_2: Sequel = Sequel {
    anilist_id: 108632,
    romaji: "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
    english: "Re:ZERO -Starting Life in Another World- Season 2",
    episodes: 13,
    prequel_id: 21355,
    prequel_romaji: "Re:Zero kara Hajimeru Isekai Seikatsu",
    prequel_english: "Re:ZERO -Starting Life in Another World-",
    prequel_episodes: 25,
};

/// Both parts are in TVDB's season 1, one after the other.
async fn split_season_1(part: &Sequel) {
    let prior = part.prequel_episodes;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (part.prequel_id, 1, 1, 1, prior),
        (part.anilist_id, 1, 1, prior + 1, prior + part.episodes),
    ])
    .await;
}

/// A finished download of `files` for `sequel` under `template`, a recycle
/// bin, and `library` in the series folder, each file holding its own path.
async fn sequel_download(
    hash: &str,
    sequel: &Sequel,
    template: &str,
    (title, episodes): (&str, &[i32]),
    files: &[&str],
    library: &[&str],
) -> (ImportFixture, tempfile::TempDir) {
    naming::validate(naming::TemplateKind::EpisodeFile, template).expect("Settings accepts it");
    let fx = seed_import_fixture(hash, title, episodes, episodes.len() > 1, files).await;
    make_sequel(&fx.db, fx.series_id, sequel).await;
    write_sources(&fx, files);
    sqlx::query("UPDATE config SET episode_file_format = ? WHERE id = 1")
        .bind(template)
        .execute(&fx.db)
        .await
        .unwrap();
    let bin = use_bin(&fx).await;
    for name in library {
        let path = fx.media_root.path().join("Show Title").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, name).unwrap();
    }
    (fx, bin)
}

/// The history of an import of `release` that left `name` as `episode`.
async fn remember_import(fx: &ImportFixture, episode: i32, release: &str, name: &str) {
    let class = source::classify_release_sync(release, None);
    episode_tags::record_grab(&fx.db, fx.series_id, episode, &class, release, "", 1, false)
        .await
        .unwrap();
    episode_tags::mark_grab_history_completed(&fx.db, fx.series_id, episode, name, 1)
        .await
        .unwrap();
}

/// What the library file `name` holds: its own path until it is replaced.
fn body(fx: &ImportFixture, name: &str) -> Option<String> {
    std::fs::read_to_string(fx.media_root.path().join("Show Title").join(name)).ok()
}

async fn warnings(fx: &ImportFixture, like: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE level = 'warn' AND message LIKE ?")
        .bind(like)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

/// The grab waits for the name, was told of once, and nothing moved.
async fn assert_waits(fx: &ImportFixture, bin: &tempfile::TempDir, library: &[&str], what: &str) {
    let (state, reason, seen) = state_and_reason(&fx.db, fx.grab_id).await;
    for name in library {
        assert_eq!(body(fx, name).as_deref(), Some(*name), "{what}: {state}");
    }
    assert_eq!(binned(bin.path()), Vec::new(), "{what}");
    assert_eq!((state.as_str(), reason.as_str()), ("pending", ""), "{what}");
    assert_eq!(seen, None, "{what}: this is no stall of the download's");
    assert_eq!(warnings(fx, "Import waiting for%").await, 1, "{what}");
}

const EIGHTY_SIX_12: &str = "[Group] 86 EIGHTY-SIX Part 2 - 12 (BD 1080p)";

/// The library has TVDB's numbers and the template no series name, so
/// episode 12 gets the name episode 1 has. The mappings know the show, or do
/// not have it yet.
#[tokio::test]
async fn another_episodes_file_at_the_new_name_is_not_recycled() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let file = format!("{EIGHTY_SIX_12}.mkv");
    let tagged = ["S01E12", "S01E13", "S01E22", "S01E23"];
    let bare = ["12", "13", "22", "23"];
    for (hash, template, names) in [("tvdbtagged", TAGGED, tagged), ("tvdbbare", BARE, bare)] {
        let library = names.map(|name| format!("Season 01/{name}.mkv"));
        let library = library.each_ref().map(String::as_str);
        let dest = library[0];
        // Its own old file is there or not.
        for (mapped, held) in [
            (true, &library[..]),
            (true, &library[..3]),
            (false, &library[..]),
            (false, &library[..2]),
        ] {
            if mapped {
                split_season_1(&EIGHTY_SIX_2).await;
            } else {
                anibridge::seed_tvdb_placements_for_tests(&[]).await;
            }
            let hash = format!("{hash}{mapped}{}", held.len());
            let grab = (EIGHTY_SIX_12, &[12][..]);
            let (fx, bin) =
                sequel_download(&hash, &EIGHTY_SIX_2, template, grab, &[&file], held).await;

            post_processing::run_once(&fx.state).await;
            post_processing::run_once(&fx.state).await;
            assert_waits(&fx, &bin, held, &hash).await;

            // The user gives the file its own episode's name.
            let dir = fx.media_root.path().join("Show Title");
            let renamed = dir.join(dest.replace("12.mkv", "01.mkv"));
            std::fs::rename(dir.join(dest), &renamed).unwrap();
            post_processing::run_once(&fx.state).await;
            assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
            assert_eq!(body(&fx, dest).as_deref(), Some("video content"), "{hash}");
            assert_eq!(std::fs::read_to_string(&renamed).unwrap(), dest, "{hash}");
        }
    }
}

/// The folder has the first season's episodes too. Beside a file that says
/// it is the sequel's episode, one that only has the name is not.
#[tokio::test]
async fn the_first_seasons_file_at_the_new_name_is_not_recycled() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(YOUJO_SENKI_2.anilist_id, 1, 2, Some(0))]).await;
    let title = "[SubsPlease] Youjo Senki S2 - 02 (1080p)";
    let file = format!("{title}.mkv");
    let named = "[SubsPlease] Youjo Senki S2 - 02 (480p).mkv";
    for (hash, template, library) in [
        (
            "firsttag",
            TAGGED,
            ["Season 01/S01E02.mkv", "Season 02/S02E02.mkv"],
        ),
        ("firstname", TAGGED, ["Season 01/S01E02.mkv", named]),
        ("firstbare", BARE, ["Season 01/02.mkv", named]),
    ] {
        let grab = (title, &[2][..]);
        let (fx, bin) =
            sequel_download(hash, &YOUJO_SENKI_2, template, grab, &[&file], &library).await;

        post_processing::run_once(&fx.state).await;

        assert_waits(&fx, &bin, &library, hash).await;
    }

    // In another container it is not in the way, and stays all the same.
    let library = ["Season 01/S01E02.mp4", "Season 02/S02E02.mkv"];
    let grab = (title, &[2][..]);
    let (fx, bin) =
        sequel_download("firstmp4", &YOUJO_SENKI_2, TAGGED, grab, &[&file], &library).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(body(&fx, library[0]).as_deref(), Some(library[0]));
    assert_eq!(landed(&fx), vec!["S01E02.mkv"]);
    assert_eq!(
        binned(bin.path()),
        vec![("S02E02.mkv".to_string(), library[1].to_string())]
    );
}

/// A file with the name is the episode's when nothing says otherwise, and
/// when Ryokan imported it for the episode whatever else is there.
#[tokio::test]
async fn a_sequels_own_file_at_the_new_name_is_still_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(YOUJO_SENKI_2.anilist_id, 1, 2, Some(0))]).await;
    let title = "[SubsPlease] Youjo Senki S2 - 02 (1080p)";
    let old = "[SubsPlease] Youjo Senki S2 - 02 (480p)";
    let file = format!("{title}.mkv");
    let beside = format!("{old}.mkv");
    for (hash, template, name, imported) in [
        ("onlytag", TAGGED, "S01E02.mkv", false),
        ("onlybare", BARE, "02.mkv", false),
        ("onlymp4", BARE, "02.mp4", false),
        ("ourstag", TAGGED, "S01E02.mkv", true),
        ("oursbare", BARE, "02.mkv", true),
    ] {
        let at_name = format!("Season 01/{name}");
        let mut library = vec![at_name.as_str(), "Season 01/S01E03.mkv"];
        if imported {
            library.push(&beside);
        }
        let grab = (title, &[2][..]);
        let (fx, bin) =
            sequel_download(hash, &YOUJO_SENKI_2, template, grab, &[&file], &library).await;
        if imported {
            remember_import(&fx, 2, old, name).await;
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        let mut gone = vec![(name.to_string(), at_name.clone())];
        if imported {
            gone.push((beside.clone(), beside.clone()));
        }
        gone.sort();
        assert_eq!(binned(bin.path()), gone, "{hash}");
        assert_eq!(
            body(&fx, "Season 01/S01E03.mkv").as_deref(),
            Some("Season 01/S01E03.mkv"),
            "{hash}"
        );
    }
}

/// A pack's first files can free the name a later one gets, in whatever
/// order the client lists them.
#[tokio::test]
async fn a_pack_frees_the_name_of_its_own_later_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&EIGHTY_SIX_2).await;
    let first = "[Group] 86 EIGHTY-SIX Part 2 - 01 (BD 1080p).mkv";
    let last = "[Group] 86 EIGHTY-SIX Part 2 - 12 (BD 1080p).mkv";
    let title = "[Group] 86 EIGHTY-SIX Part 2 - 01-12 (BD 1080p)";
    let episodes: Vec<i32> = (1..=12).collect();
    for (hash, files) in [("packup", [first, last]), ("packdown", [last, first])] {
        let (fx, bin) = sequel_download(
            hash,
            &EIGHTY_SIX_2,
            TAGGED,
            (title, &episodes),
            &files,
            &["Season 01/S01E12.mkv", "Season 01/S01E23.mkv"],
        )
        .await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        for name in ["Season 01/S01E01.mkv", "Season 01/S01E12.mkv"] {
            assert_eq!(body(&fx, name).as_deref(), Some("video content"), "{hash}");
        }
        assert!(
            binned(bin.path())
                .contains(&("S01E12.mkv".to_string(), "Season 01/S01E12.mkv".to_string())),
            "{hash}"
        );
        assert_eq!(warnings(&fx, "%has the name%").await, 0, "{hash}");
    }
}

/// A whole second part over its old files, which have TVDB's numbers. Which
/// episode each of them is does not change with the files that land first,
/// and every name is free in the end, in whatever order the client lists
/// the pack.
#[tokio::test]
async fn a_whole_pack_replaces_every_old_file_in_any_order() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    for (hash, part, order) in [
        (
            "packfrom2",
            &EIGHTY_SIX_2,
            [2, 1].into_iter().chain(3..=12).collect::<Vec<i32>>(),
        ),
        ("packlonger", &SENGOKU_YOUKO_2, (1..=22).collect()),
        // Episode 26 waits for 14's old file, and 14 for 2's.
        ("packchain", &STONE_OCEAN_2, (1..=26).rev().collect()),
    ] {
        split_season_1(part).await;
        let show = part.english.replace(':', "");
        let title = format!("[Group] {show} - 01-{} (BD 1080p)", part.episodes);
        let files: Vec<String> = order
            .iter()
            .map(|n| format!("[Group] {show} - {n:02} (BD 1080p).mkv"))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let old: Vec<String> = (1..=part.episodes)
            .map(|n| format!("S01E{}.mkv", part.prequel_episodes + n))
            .collect();
        let library: Vec<String> = old.iter().map(|n| format!("Season 01/{n}")).collect();
        let library: Vec<&str> = library.iter().map(String::as_str).collect();
        let episodes: Vec<i32> = (1..=part.episodes).collect();
        let grab = (title.as_str(), &episodes[..]);
        let (fx, bin) = sequel_download(hash, part, TAGGED, grab, &files, &library).await;

        post_processing::run_once(&fx.state).await;

        let new: Vec<String> = episodes.iter().map(|n| format!("S01E{n:02}.mkv")).collect();
        assert_eq!(landed(&fx), new, "{hash}");
        for name in &new {
            let body = body(&fx, &format!("Season 01/{name}"));
            assert_eq!(body.as_deref(), Some("video content"), "{hash}: {name}");
        }
        let gone: Vec<(String, String)> = old
            .iter()
            .map(|name| (name.clone(), format!("Season 01/{name}")))
            .collect();
        assert_eq!(binned(bin.path()), gone, "{hash}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_ne!(import_mode(&fx).await, "partial", "{hash}");
        assert_eq!(warnings(&fx, "%has the name%").await, 0, "{hash}");
    }
}

/// What the import of the grab was recorded as.
async fn import_mode(fx: &ImportFixture) -> String {
    sqlx::query_scalar("SELECT import_mode FROM grabbed_torrents WHERE id = ?")
        .bind(fx.grab_id)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

const TITLED: &str = "S{season.number:00}E{episode.number:00} - {episode.title}{ext}";

/// Once episode 2 is in as `S01E02`, the files beside it no longer read as
/// counted on from the first part, and the `S01E14` it replaced can be the
/// only one that said so. `S01E13` is still episode 1, and not only at the
/// very name episode 13 gets.
#[tokio::test]
async fn an_episode_of_the_same_pack_does_not_hide_whose_the_name_is() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let files = [
        "[Group] SPY x FAMILY Part 2 - 02 (BD 1080p).mkv",
        "[Group] SPY x FAMILY Part 2 - 13 (BD 1080p).mkv",
    ];
    let plain = [
        "Season 01/S01E13.mkv",
        "Season 01/S01E14.mkv",
        "Season 01/S01E25.mkv",
    ];
    let titled = [
        "Season 01/S01E13 - Project Apple.mkv",
        "Season 01/S01E14 - Disarm the Time Bomb.mkv",
        "Season 01/S01E25 - First Contact.mkv",
    ];
    let title = "[Group] SPY x FAMILY Part 2 (BD 1080p)";
    for (hash, template, library, mapped) in [
        ("spythree", TAGGED, &plain[..], true),
        ("spytwo", TAGGED, &plain[..2], true),
        ("spytitled", TITLED, &titled[..], true),
        ("spytitledtwo", TITLED, &titled[..2], true),
        ("spyunknown", TAGGED, &plain[..2], false),
    ] {
        if mapped {
            split_season_1(&SPY_FAMILY_2).await;
        } else {
            anibridge::seed_tvdb_placements_for_tests(&[]).await;
        }
        let grab = (title, &[2, 13][..]);
        let (fx, bin) = sequel_download(hash, &SPY_FAMILY_2, template, grab, &files, library).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(body(&fx, library[0]).as_deref(), Some(library[0]), "{hash}");
        assert_eq!(
            body(&fx, "Season 01/S01E02.mkv").as_deref(),
            Some("video content"),
            "{hash}"
        );
        let mut gone = vec![library[1]];
        let name_is_held = template == TAGGED;
        if !name_is_held {
            assert_eq!(
                body(&fx, "Season 01/S01E13.mkv").as_deref(),
                Some("video content"),
                "{hash}"
            );
            // Episode 13's own old file, where there is one.
            gone.extend(library.get(2));
        }
        // Unknown to the mappings, `S01E14` is not known to be episode 2.
        if !mapped {
            gone.clear();
        }
        let gone: Vec<(String, String)> = gone
            .into_iter()
            .map(|path| {
                let name = path.trim_start_matches("Season 01/");
                (name.to_string(), path.to_string())
            })
            .collect();
        assert_eq!(binned(bin.path()), gone, "{hash}");
        // The rest of it landed, so a held one failed and the download stays.
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(import_mode(&fx).await == "partial", name_is_held, "{hash}");
        assert_eq!(
            warnings(&fx, "%has the name%").await,
            i64::from(name_is_held),
            "{hash}"
        );
    }
}

/// The same with an episode an earlier import brought in: the old files
/// beside it keep the episodes they are.
#[tokio::test]
async fn an_episode_ryokan_imported_does_not_renumber_the_old_files() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&EIGHTY_SIX_2).await;
    let release = "[Group] 86 EIGHTY-SIX Part 2 - 02 (BD 1080p)";
    let plain = [
        "Season 01/S01E02.mkv",
        "Season 01/S01E12.mkv",
        "Season 01/S01E14.mkv",
        "Season 01/S01E22.mkv",
    ];
    let titled = [
        "Season 01/S01E02 - Rito.mkv",
        "Season 01/S01E12 - Truth Is.mkv",
        "Season 01/S01E14 - Nice to Meet You.mkv",
        "Season 01/S01E22 - Shin.mkv",
    ];
    for (hash, template, episode, library, gone) in [
        // Episode 1's old file goes for episode 1 and for no other.
        ("ourstitled", TITLED, 12, titled, None),
        ("oursfirst", TAGGED, 1, plain, Some(plain[1])),
    ] {
        let title = format!("[Group] 86 EIGHTY-SIX Part 2 - {episode:02} (BD 1080p)");
        let file = format!("{title}.mkv");
        let grab = (title.as_str(), &[episode][..]);
        let (fx, bin) =
            sequel_download(hash, &EIGHTY_SIX_2, template, grab, &[&file], &library).await;
        remember_import(&fx, 2, release, library[0].trim_start_matches("Season 01/")).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        let landed_as = format!("Season 01/S01E{episode:02}.mkv");
        assert_eq!(
            body(&fx, &landed_as).as_deref(),
            Some("video content"),
            "{hash}"
        );
        for name in library.iter().filter(|name| Some(**name) != gone) {
            assert_eq!(body(&fx, name).as_deref(), Some(*name), "{hash}");
        }
        let binned: Vec<String> = binned(bin.path()).into_iter().map(|(_, b)| b).collect();
        assert_eq!(binned.first().map(String::as_str), gone, "{hash}");
        assert_eq!(binned.len(), usize::from(gone.is_some()), "{hash}");
    }
}

/// The page's file for each episode of `part`, as its name in the season
/// folder.
async fn on_the_page(fx: &ImportFixture, part: &Sequel) -> BTreeMap<i32, String> {
    let files = media::scan_series_folder(fx.media_root.path().to_str().unwrap(), "Show Title");
    let total = i64::from(part.episodes);
    let read = own_season::read_files(&fx.db, fx.series_id, total, files.await).await;
    let read = own_season::surest_first(&fx.db, fx.series_id, read).await;
    let mut shown = BTreeMap::new();
    for file in read.shown() {
        let name = file.filename.trim_start_matches("Season 01/");
        shown.entry(file.episode_number).or_insert(name.to_string());
    }
    shown
}

/// One old file with TVDB's number, and the last episode, which Ryokan
/// imports beside it. That stays the last episode on the page and for the
/// library scan, and so for the import of episode 1.
#[tokio::test]
async fn ryokans_own_file_does_not_count_on_with_the_old_ones() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let by_default = naming::DEFAULT_EPISODE_FILE_FORMAT;
    for (hash, part, template, name, last, old) in [
        (
            "own86",
            &EIGHTY_SIX_2,
            TAGGED,
            "86 EIGHTY-SIX Part 2",
            12,
            "S01E13.mkv",
        ),
        (
            "ownspy",
            &SPY_FAMILY_2,
            TAGGED,
            "SPY x FAMILY Part 2",
            13,
            "S01E14.mkv",
        ),
        (
            "own86default",
            &EIGHTY_SIX_2,
            by_default,
            "86 EIGHTY-SIX Part 2",
            12,
            "86 EIGHTY-SIX - S01E13.mkv",
        ),
        (
            "ownspydefault",
            &SPY_FAMILY_2,
            by_default,
            "SPY x FAMILY Part 2",
            13,
            "SPY x FAMILY - S01E14.mkv",
        ),
    ] {
        split_season_1(part).await;
        let title = |n: i32| format!("[Group] {name} - {n:02} (BD 1080p)");
        let old_path = format!("Season 01/{old}");
        let file = format!("{}.mkv", title(last));
        let grab = (title(last), [last]);
        let grab = (grab.0.as_str(), &grab.1[..]);
        let (fx, bin) = sequel_download(hash, part, template, grab, &[&file], &[&old_path]).await;
        post_processing::run_once(&fx.state).await;
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        let imported = landed(&fx).into_iter().find(|name| name != old).unwrap();

        let page = BTreeMap::from([(2, old.to_string()), (last, imported.clone())]);
        assert_eq!(on_the_page(&fx, part).await, page, "{hash}");
        post_processing::scan_library_for_unclassified(&fx.state).await;
        assert_eq!(on_the_page(&fx, part).await, page, "{hash}: after a scan");
        let tags = episode_tags::get_for_series(&fx.db, fx.series_id).await;
        let mut filed: Vec<i32> = tags.unwrap().into_keys().collect();
        filed.sort_unstable();
        assert_eq!(filed, [2, last], "{hash}");

        // Another file of that name is not the import.
        let namesake = Path::new(&imported).with_extension("mp4");
        let namesake = namesake.to_str().unwrap();
        if template == TAGGED {
            std::fs::write(season_dir(&fx).join(namesake), "old episode 1").unwrap();
            let mut with_it = page.clone();
            with_it.insert(1, namesake.to_string());
            assert_eq!(on_the_page(&fx, part).await, with_it, "{hash}");
            std::fs::remove_file(season_dir(&fx).join(namesake)).unwrap();
        }

        let first = format!("{}.mkv", title(1));
        let grab = next_download(&fx, &format!("{hash}1"), &title(1), &[1], &[&first]).await;
        post_processing::run_once(&fx.state).await;
        assert_eq!(grab_state(&fx, grab).await, "imported", "{hash}");
        assert_eq!(binned(bin.path()), Vec::new(), "{hash}");
        let here = landed(&fx);
        assert_eq!(here.len(), 3, "{hash}: {here:?}");
        assert!(here.contains(&imported), "{hash}: {here:?}");
    }
}

/// Episode 1's old file has the name of the episode 12 that an earlier
/// import left, in another container or another season folder. It is not
/// what the next episode 12 replaces.
#[tokio::test]
async fn a_namesake_of_ryokans_own_file_is_not_replaced_with_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&EIGHTY_SIX_2).await;
    const OURS: &str = "Season 01/S01E12.mkv";
    let containers = [
        "Season 01/S01E12.mp4",
        "Season 01/S01E13.mp4",
        "Season 01/S01E22.mp4",
        OURS,
    ];
    let folders = [
        "Season 1/S01E12.mkv",
        "Season 1/S01E13.mkv",
        "Season 1/S01E22.mkv",
        OURS,
    ];
    let title = "[Group] 86 EIGHTY-SIX Part 2 - 12 (BD 1080p)";
    let file = format!("{title}.mkv");
    for (hash, library) in [("twincontainer", containers), ("twinfolder", folders)] {
        let grab = (title, &[12][..]);
        let (fx, bin) =
            sequel_download(hash, &EIGHTY_SIX_2, TAGGED, grab, &[&file], &library).await;
        let release = "[Group] 86 EIGHTY-SIX Part 2 - 12 (WEB 1080p)";
        remember_import(&fx, 12, release, "S01E12.mkv").await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(body(&fx, OURS).as_deref(), Some("video content"), "{hash}");
        for name in library.iter().filter(|name| **name != OURS) {
            assert_eq!(body(&fx, name).as_deref(), Some(*name), "{hash}");
        }
        let gone = vec![("S01E12.mkv".to_string(), OURS.to_string())];
        assert_eq!(binned(bin.path()), gone, "{hash}");
    }
}

/// Both parts in one run: `S01E02` is the first part's.
#[tokio::test]
async fn a_folder_with_both_parts_keeps_the_first_ones_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let library: Vec<String> = (1..=23)
        .map(|n| format!("Season 01/S01E{n:02}.mkv"))
        .collect();
    let library: Vec<&str> = library.iter().map(String::as_str).collect();
    let title = "[Group] 86 EIGHTY-SIX Part 2 - 02 (BD 1080p)";
    let file = format!("{title}.mkv");
    for (hash, mapped) in [("bothknown", true), ("bothunknown", false)] {
        if mapped {
            split_season_1(&EIGHTY_SIX_2).await;
        } else {
            anibridge::seed_tvdb_placements_for_tests(&[]).await;
        }
        let grab = (title, &[2][..]);
        let (fx, bin) =
            sequel_download(hash, &EIGHTY_SIX_2, TAGGED, grab, &[&file], &library).await;

        post_processing::run_once(&fx.state).await;

        assert_waits(&fx, &bin, &library, hash).await;
    }
}

/// TVDB's season 2 in the folder of its first half: `S02E05` is that one's
/// episode 5, though the numbers go past its last.
#[tokio::test]
async fn a_later_seasons_tag_beside_the_next_parts_is_still_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let library: Vec<String> = (1..=25)
        .map(|n| format!("Season 02/S02E{n:02}.mkv"))
        .collect();
    let library: Vec<&str> = library.iter().map(String::as_str).collect();
    let title = "[Group] Re Zero kara Hajimeru Isekai Seikatsu S2 - 05 (BD 1080p)";
    let file = format!("{title}.mkv");
    for (hash, template) in [
        ("halftagged", TAGGED),
        ("halfdefault", naming::DEFAULT_EPISODE_FILE_FORMAT),
    ] {
        anibridge::seed_tvdb_ranges_for_tests(&[
            (REZERO_2.prequel_id, 1, 1, 1, 25),
            (REZERO_2.anilist_id, 1, 2, 1, 13),
            (119661, 1, 2, 14, 25),
        ])
        .await;
        let grab = (title, &[5][..]);
        let (fx, bin) = sequel_download(hash, &REZERO_2, template, grab, &[&file], &library).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(
            binned(bin.path()),
            vec![("S02E05.mkv".to_string(), library[4].to_string())],
            "{hash}"
        );
    }
}

/// The incoming file's own bytes say which episode it is, where the files
/// beside it leave its number open.
#[tokio::test]
async fn a_copy_of_the_incoming_file_is_the_episode_whatever_is_beside_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[]).await;
    let library = [
        "Season 01/S01E12 - Hidden.mkv",
        "Season 01/S01E22 - Shin.mkv",
    ];
    let file = format!("{EIGHTY_SIX_12}.mkv");
    let grab = (EIGHTY_SIX_12, &[12][..]);
    let (fx, bin) =
        sequel_download("samebytes", &EIGHTY_SIX_2, TITLED, grab, &[&file], &library).await;
    let copy = fx.media_root.path().join("Show Title").join(library[0]);
    std::fs::write(copy, "video content").unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx).len(), 2, "{:?}", landed(&fx));
    assert_eq!(binned(bin.path()), Vec::new());
}

/// A release that would not replace the episode's file anyway (Upgrades
/// were switched off since) ends there. It does not wait for a name.
#[tokio::test]
async fn an_automatic_grab_that_is_no_upgrade_does_not_wait_for_the_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&EIGHTY_SIX_2).await;
    let file = format!("{EIGHTY_SIX_12}.mkv");
    let library = ["Season 01/S01E12.mkv", "Season 01/S01E23.mkv"];
    let grab = (EIGHTY_SIX_12, &[12][..]);
    let (fx, bin) =
        sequel_download("noupgrade", &EIGHTY_SIX_2, TAGGED, grab, &[&file], &library).await;
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    sqlx::query("UPDATE series SET allow_upgrades = 0")
        .execute(&fx.db)
        .await
        .unwrap();

    post_processing::run_once(&fx.state).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("removed", "given_up"));
    for name in library {
        assert_eq!(body(&fx, name).as_deref(), Some(name));
    }
    assert_eq!(binned(bin.path()), Vec::new());
}

/// The series' next finished download, made the only one in the client.
async fn next_download(
    fx: &ImportFixture,
    hash: &str,
    title: &str,
    episodes: &[i32],
    files: &[&str],
) -> i64 {
    use crate::services::download_client::{
        DownloadClient, DownloadFile, DownloadItem, DownloadItemState,
    };
    let dir = fx.source_dir.with_file_name(hash);
    std::fs::create_dir_all(&dir).unwrap();
    for name in files {
        std::fs::write(dir.join(name), "video content").unwrap();
    }
    let is_batch = episodes.len() > 1;
    let grab = grabbed_torrents::record_grab(&fx.db, hash, title, fx.series_id, episodes, is_batch)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&fx.db, grab, Some(1))
        .await
        .unwrap();
    let source = dir.to_string_lossy().to_string();
    let client = std::sync::Arc::new(super::run_once::ImportingClient {
        torrent: DownloadItem {
            hash: hash.into(),
            name: title.into(),
            size: 13,
            progress: 1.0,
            dlspeed: 0,
            state: "seeding".into(),
            category: "anime".into(),
            eta: 0,
            save_path: source.clone(),
            content_path: source,
            state_kind: DownloadItemState::Seeding,
            seeding_done: false,
        },
        files: files
            .iter()
            .map(|name| DownloadFile {
                name: (*name).to_string(),
                size: 13,
                progress: 1.0,
                wanted: true,
            })
            .collect(),
    });
    let clients = vec![(1, client as std::sync::Arc<dyn DownloadClient>, true)];
    super::run_once::install_pool(&fx.state, clients).await;
    grab
}

/// `S01Exx` for each of `numbers`, in Ryokan's season folder.
fn tagged(numbers: impl IntoIterator<Item = i32>, ext: &str) -> Vec<String> {
    let name = |n| format!("Season 01/S01E{n:02}.{ext}");
    numbers.into_iter().map(name).collect()
}

fn strs(names: &[String]) -> Vec<&str> {
    names.iter().map(String::as_str).collect()
}

/// A batch of the series that an old version imported, which lists none of
/// its episodes. The library scan files what it finds under its title.
async fn scan_under_an_old_batch(fx: &ImportFixture, batch: &str) {
    let old = grabbed_torrents::record_grab(&fx.db, "oldbatch", batch, fx.series_id, &[], true)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET state = 'imported' WHERE id = ?")
        .bind(old)
        .execute(&fx.db)
        .await
        .unwrap();
    post_processing::scan_library_for_unclassified(&fx.state).await;
    let filed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM episode_grab_history WHERE release_title = ?")
            .bind(batch)
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert!(filed > 0, "the scan filed nothing under {batch}");
}

async fn set_grab_state(fx: &ImportFixture, hash: &str, state: &str) {
    sqlx::query("UPDATE grabbed_torrents SET state = ? WHERE hash = ?")
        .bind(state)
        .bind(hash)
        .execute(&fx.db)
        .await
        .unwrap();
}

/// The first two episodes of a second part have TVDB's numbers. The first
/// download replaces the one that says so, and `S01E13` alone can be episode
/// 13 as well as 1. It is still episode 1 when 13 comes weeks later, also
/// where the release of the first one names no group, or was a pack, and
/// after the library scan has read the folder.
#[tokio::test]
async fn a_number_left_alone_by_an_earlier_download_is_not_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&SPY_FAMILY_2).await;
    let library = tagged([13, 14], "mkv");
    let library = strs(&library);
    let pack = (
        "SPY x FAMILY Part 2 - 02-03 (BD 1080p)",
        &[2, 3][..],
        &[
            "SPY x FAMILY Part 2 - 02 (BD 1080p).mkv",
            "SPY x FAMILY Part 2 - 03 (BD 1080p).mkv",
        ][..],
    );
    let of_a_group = (
        "[Group] SPY x FAMILY Part 2 - 02 (BD 1080p)",
        &[2][..],
        &["[Group] SPY x FAMILY Part 2 - 02 (BD 1080p).mkv"][..],
    );
    let of_none = (
        "SPY x FAMILY Part 2 - 02 (BD 1080p)",
        &[2][..],
        &["SPY x FAMILY Part 2 - 02 (BD 1080p).mkv"][..],
    );
    // Episode 13 was in this pack too, and failed for the name.
    let with_13 = (
        "[Group] SPY x FAMILY Part 2 (BD 1080p)",
        &[2, 13][..],
        &[
            "[Group] SPY x FAMILY Part 2 - 02 (BD 1080p).mkv",
            "[Group] SPY x FAMILY Part 2 - 13 (BD 1080p).mkv",
        ][..],
    );
    for (hash, (title, episodes, files), scanned) in [
        ("latergroup", of_a_group, false),
        ("laterscanned", of_a_group, true),
        ("laternone", of_none, false),
        ("laterpack", pack, true),
        ("lateragain", with_13, false),
    ] {
        let grab = (title, episodes);
        let (fx, bin) = sequel_download(hash, &SPY_FAMILY_2, TAGGED, grab, files, &library).await;
        post_processing::run_once(&fx.state).await;
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        let gone = vec![("S01E14.mkv".to_string(), library[1].to_string())];
        assert_eq!(binned(bin.path()), gone, "{hash}");
        if scanned {
            post_processing::scan_library_for_unclassified(&fx.state).await;
        }

        let title = "[Other] SPY x FAMILY Part 2 - 13 (BD 1080p)";
        let file = format!("{title}.mkv");
        let next = next_download(&fx, &format!("{hash}b"), title, &[13], &[&file]).await;
        post_processing::run_once(&fx.state).await;

        assert_eq!(body(&fx, library[0]).as_deref(), Some(library[0]), "{hash}");
        assert_eq!(binned(bin.path()), gone, "{hash}");
        assert_eq!(grab_state(&fx, next).await, "pending", "{hash}");
        assert_eq!(warnings(&fx, "Import waiting for%").await, 1, "{hash}");
    }
}

/// Both old episodes were replaced, and the commentary of the first one
/// stayed. That episode 1 is in says nothing of it: `S01E13` in its name is
/// still not episode 13.
#[tokio::test]
async fn a_commentary_left_alone_by_an_earlier_download_is_not_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&SPY_FAMILY_2).await;
    let library = [
        "Season 01/S01E13.mkv",
        "Season 01/S01E13 [Commentary].mkv",
        "Season 01/S01E14.mkv",
    ];
    let grab = (
        "[Group] SPY x FAMILY Part 2 - 01-02 (BD 1080p)",
        &[1, 2][..],
    );
    let files = [
        "[Group] SPY x FAMILY Part 2 - 01 (BD 1080p).mkv",
        "[Group] SPY x FAMILY Part 2 - 02 (BD 1080p).mkv",
    ];
    let (fx, bin) =
        sequel_download("copyfirst", &SPY_FAMILY_2, TAGGED, grab, &files, &library).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let gone = [library[0], library[2]].map(|path| {
        let name = path.trim_start_matches("Season 01/");
        (name.to_string(), path.to_string())
    });
    assert_eq!(binned(bin.path()), gone);

    let title = "[Group] SPY x FAMILY Part 2 - 13 (BD 1080p)";
    let file = format!("{title}.mkv");
    let next = next_download(&fx, "copynext", title, &[13], &[&file]).await;
    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, next).await, "imported");
    let new = body(&fx, "Season 01/S01E13.mkv");
    assert_eq!(new.as_deref(), Some("video content"));
    assert_eq!(body(&fx, library[1]).as_deref(), Some(library[1]));
    assert_eq!(binned(bin.path()), gone);
}

/// A part longer than the one before it. The numbers of its first nine
/// episodes, counted on, are all numbers it has itself.
#[tokio::test]
async fn numbers_a_longer_part_has_twice_are_not_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let library = tagged(14..=22, "mkv");
    let library = strs(&library);
    let title = "[Group] Sengoku Youko The Thousandfold Chaos Arc - 14 (BD 1080p)";
    let file = format!("{title}.mkv");
    for (hash, mapped) in [("twiceknown", true), ("twiceunknown", false)] {
        if mapped {
            split_season_1(&SENGOKU_YOUKO_2).await;
        } else {
            anibridge::seed_tvdb_placements_for_tests(&[]).await;
        }
        let grab = (title, &[14][..]);
        let (fx, bin) =
            sequel_download(hash, &SENGOKU_YOUKO_2, TAGGED, grab, &[&file], &library).await;

        post_processing::run_once(&fx.state).await;

        assert_waits(&fx, &bin, &library, hash).await;
    }
}

/// The same for one file alone, bare or with its episode's title behind the
/// number. The second is not in the new file's way, so that one lands.
#[tokio::test]
async fn a_lone_number_the_part_has_twice_is_not_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&SPY_FAMILY_2).await;
    let title = "[Group] SPY x FAMILY Part 2 - 13 (BD 1080p)";
    let file = format!("{title}.mkv");
    let grab = (title, &[13][..]);
    let library = ["Season 01/13.mkv"];
    let (fx, bin) =
        sequel_download("lonebare", &SPY_FAMILY_2, BARE, grab, &[&file], &library).await;
    post_processing::run_once(&fx.state).await;
    assert_waits(&fx, &bin, &library, "bare").await;

    let library = ["Season 01/S01E13 - Project Apple.mkv"];
    let (fx, bin) = sequel_download(
        "lonetitled",
        &SPY_FAMILY_2,
        TITLED,
        grab,
        &[&file],
        &library,
    )
    .await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(body(&fx, library[0]).as_deref(), Some(library[0]));
    assert_eq!(landed(&fx).len(), 2, "{:?}", landed(&fx));
    assert_eq!(binned(bin.path()), Vec::new());
}

/// Ryokan's own episode 12 is gone: deleted on the series page, or by hand,
/// which leaves its history as it was. What has its name now, in another
/// container or season folder, is the old episode 1.
#[tokio::test]
async fn a_namesake_of_an_import_that_is_gone_is_not_that_import() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&EIGHTY_SIX_2).await;
    let file = format!("{EIGHTY_SIX_12}.mkv");
    let containers = tagged(12..=22, "mp4");
    let folders: Vec<String> = (12..=22).map(|n| format!("Season 1/S01E{n}.mkv")).collect();
    for (hash, library, by_hand) in [
        ("gonecontainer", &containers, false),
        ("gonefolder", &folders, false),
        ("gonebyhand", &containers, true),
    ] {
        let library = strs(library);
        let grab = (EIGHTY_SIX_12, &[12][..]);
        let (fx, bin) =
            sequel_download(hash, &EIGHTY_SIX_2, TAGGED, grab, &[&file], &library).await;
        let release = "[Group] 86 EIGHTY-SIX Part 2 - 12 (WEB 1080p)";
        remember_import(&fx, 12, release, "S01E12.mkv").await;
        if !by_hand {
            episode_tags::mark_file_history_removed(&fx.db, fx.series_id, 12)
                .await
                .unwrap();
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(
            body(&fx, "Season 01/S01E12.mkv").as_deref(),
            Some("video content"),
            "{hash}"
        );
        for name in library {
            assert_eq!(body(&fx, name).as_deref(), Some(name), "{hash}");
        }
        assert_eq!(binned(bin.path()), Vec::new(), "{hash}");
    }
}

/// The same with one old file left. A script makes another container of every
/// import, so one file alone does not say that it is the import converted.
#[tokio::test]
async fn a_lone_namesake_of_an_import_that_is_gone_is_not_that_import() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&EIGHTY_SIX_2).await;
    let file = format!("{EIGHTY_SIX_12}.mkv");
    let library = ["Season 01/S01E12.mp4"];
    let grab = (EIGHTY_SIX_12, &[12][..]);
    let (fx, bin) =
        sequel_download("gonealone", &EIGHTY_SIX_2, TAGGED, grab, &[&file], &library).await;
    let release = "[Group] 86 EIGHTY-SIX Part 2 - 12 (WEB 1080p)";
    remember_import(&fx, 12, release, "S01E12.mkv").await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(binned(bin.path()), Vec::new());
    assert_eq!(body(&fx, library[0]).as_deref(), Some(library[0]));
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(
        body(&fx, "Season 01/S01E12.mkv").as_deref(),
        Some("video content")
    );
}

/// Reclassify and the library scan write a history row for whatever is in an
/// episode's place. For a show the mappings do not have, that says nothing
/// of which episode it is, also once the batch it names is gone, and in a
/// history that does not say who wrote the row.
#[tokio::test]
async fn a_file_the_history_only_has_as_found_is_no_import() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[]).await;
    let library = tagged(12..=14, "mkv");
    let library = strs(&library);
    let file = format!("{EIGHTY_SIX_12}.mkv");
    for (hash, batch_state, marked) in [
        ("foundreclassify", None, true),
        ("foundscan", Some("imported"), true),
        ("foundremoved", Some("removed"), true),
        ("foundreplaced", Some("replaced"), true),
        ("oldreclassify", None, false),
        ("oldscan", Some("imported"), false),
        ("oldremoved", Some("removed"), false),
        ("oldreplaced", Some("replaced"), false),
    ] {
        let grab = (EIGHTY_SIX_12, &[12][..]);
        let (fx, bin) =
            sequel_download(hash, &EIGHTY_SIX_2, TAGGED, grab, &[&file], &library).await;
        if let Some(state) = batch_state {
            let batch = "[Old] 86 EIGHTY-SIX Part 2 (WEB 1080p) [Batch]";
            scan_under_an_old_batch(&fx, batch).await;
            set_grab_state(&fx, "oldbatch", state).await;
        } else {
            let (series_id, episode) = (fx.series_id, 12);
            crate::handlers::library::crud::reclassify_on_disk_episode(
                &fx.state, series_id, episode,
            )
            .await
            .unwrap();
        }
        if !marked {
            forget_who_wrote_it(&fx).await;
        }

        post_processing::run_once(&fx.state).await;

        assert_waits(&fx, &bin, &library, hash).await;
    }
}

/// A history an older version wrote, which has no word on who wrote what.
async fn forget_who_wrote_it(fx: &ImportFixture) {
    sqlx::query("UPDATE episode_grab_history SET written_by = ''")
        .execute(&fx.db)
        .await
        .unwrap();
}

/// A pack that names no group brings episodes 2 and 13. The old `S01E13` is
/// in 13's way, and the library scan or Reclassify files it under the pack,
/// as the import filed episode 2. When 13 is grabbed again it is still the
/// only copy of episode 1.
#[tokio::test]
async fn an_old_file_the_scan_filed_under_a_pack_is_not_from_that_pack() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&SPY_FAMILY_2).await;
    let library = tagged([13, 14], "mkv");
    let library = strs(&library);
    let pack = "SPY x FAMILY Part 2 (BD 1080p)";
    let files = [
        "SPY x FAMILY Part 2 - 02 (BD 1080p).mkv",
        "SPY x FAMILY Part 2 - 13 (BD 1080p).mkv",
    ];
    let next = "[Other] SPY x FAMILY Part 2 - 13 (BD 1080p)";
    let next_file = format!("{next}.mkv");
    for (hash, reclassified) in [("packscan", false), ("packreclassify", true)] {
        let grab = (pack, &[2, 13][..]);
        let (fx, bin) = sequel_download(hash, &SPY_FAMILY_2, TAGGED, grab, &files, &library).await;
        post_processing::run_once(&fx.state).await;
        assert_eq!(import_mode(&fx).await, "partial", "{hash}");
        let gone = vec![("S01E14.mkv".to_string(), library[1].to_string())];
        assert_eq!(binned(bin.path()), gone, "{hash}");
        if reclassified {
            let (series_id, episode) = (fx.series_id, 13);
            crate::handlers::library::crud::reclassify_on_disk_episode(
                &fx.state, series_id, episode,
            )
            .await
            .unwrap();
        } else {
            post_processing::scan_library_for_unclassified(&fx.state).await;
        }
        let filed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM episode_grab_history \
             WHERE episode_number = 13 AND file_name = 'S01E13.mkv' AND release_title = ?",
        )
        .bind(pack)
        .fetch_one(&fx.db)
        .await
        .unwrap();
        assert_eq!(filed, 1, "{hash}: the old file is not filed under the pack");

        let grab = next_download(&fx, &format!("{hash}b"), next, &[13], &[&next_file]).await;
        post_processing::run_once(&fx.state).await;

        assert_eq!(body(&fx, library[0]).as_deref(), Some(library[0]), "{hash}");
        assert_eq!(binned(bin.path()), gone, "{hash}");
        assert_eq!(grab_state(&fx, grab).await, "pending", "{hash}");

        // The user gives the file its own episode's name.
        let dir = fx.media_root.path().join("Show Title/Season 01");
        std::fs::rename(dir.join("S01E13.mkv"), dir.join("S01E01.mkv")).unwrap();
        post_processing::run_once(&fx.state).await;
        assert_eq!(grab_state(&fx, grab).await, "imported", "{hash}");
        assert_eq!(
            body(&fx, "Season 01/S01E01.mkv").as_deref(),
            Some(library[0]),
            "{hash}"
        );
        assert_eq!(binned(bin.path()), gone, "{hash}");
    }
}

/// What a pack with no group left is Ryokan's own, though all its files are
/// numbers the part has twice and no first episode is there to say which.
#[tokio::test]
async fn an_episode_of_a_pack_with_no_group_is_still_upgraded() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&SENGOKU_YOUKO_2).await;
    let show = "Sengoku Youko The Thousandfold Chaos Arc";
    let pack = format!("{show} - 14-15 (WEB 1080p)");
    let files = [14, 15].map(|n| format!("{show} - {n} (WEB 1080p).mkv"));
    let next = format!("[Other] {show} - 14 (BD 1080p)");
    let next_file = format!("{next}.mkv");
    for (hash, scanned) in [("nogroupown", false), ("nogroupscanned", true)] {
        let grab = (pack.as_str(), &[14, 15][..]);
        let (fx, bin) =
            sequel_download(hash, &SENGOKU_YOUKO_2, TAGGED, grab, &strs(&files), &[]).await;
        post_processing::run_once(&fx.state).await;
        assert_eq!(landed(&fx), ["S01E14.mkv", "S01E15.mkv"], "{hash}");
        // Another release has other bytes.
        let own = fx.media_root.path().join("Show Title/Season 01/S01E14.mkv");
        std::fs::write(own, OLD_BODY).unwrap();
        if scanned {
            post_processing::scan_library_for_unclassified(&fx.state).await;
        }

        let grab = next_download(&fx, &format!("{hash}b"), &next, &[14], &[&next_file]).await;
        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, grab).await, "imported", "{hash}");
        assert_eq!(landed(&fx), ["S01E14.mkv", "S01E15.mkv"], "{hash}");
        let gone = vec![("S01E14.mkv".to_string(), OLD_BODY.to_string())];
        assert_eq!(binned(bin.path()), gone, "{hash}");
    }
}

/// Ryokan's own episode 12 is deleted on the series page. The library scan or
/// Reclassify then finds the old episode 1 under that name, and files it under
/// the release that is gone.
#[tokio::test]
async fn an_old_file_found_after_a_delete_is_not_the_deleted_import() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[]).await;
    let web = "[Group] 86 EIGHTY-SIX Part 2 - 12 (WEB 1080p)";
    let web_file = format!("{web}.mkv");
    let next = "[Other] 86 EIGHTY-SIX Part 2 - 12 (BD 1080p)";
    let next_file = format!("{next}.mkv");
    for (hash, numbers, reclassified) in [
        ("deletedscan", 12..=22, false),
        ("deletedlone", 12..=12, false),
        ("deletedreclassify", 12..=22, true),
    ] {
        let library = tagged(numbers, "mp4");
        let library = strs(&library);
        let grab = (web, &[12][..]);
        let (fx, bin) =
            sequel_download(hash, &EIGHTY_SIX_2, TAGGED, grab, &[&web_file], &library).await;
        post_processing::run_once(&fx.state).await;
        let own = fx.media_root.path().join("Show Title/Season 01/S01E12.mkv");
        std::fs::remove_file(own).expect("Ryokan's episode 12 landed beside the old files");
        episode_tags::clear_episode_tag(&fx.db, fx.series_id, 12)
            .await
            .unwrap();
        episode_tags::mark_grab_history_removed(&fx.db, fx.series_id, 12)
            .await
            .unwrap();
        set_grab_state(&fx, hash, "removed").await;
        if reclassified {
            let (series_id, episode) = (fx.series_id, 12);
            crate::handlers::library::crud::reclassify_on_disk_episode(
                &fx.state, series_id, episode,
            )
            .await
            .unwrap();
        } else {
            post_processing::scan_library_for_unclassified(&fx.state).await;
        }

        next_download(&fx, &format!("{hash}b"), next, &[12], &[&next_file]).await;
        post_processing::run_once(&fx.state).await;

        for name in library {
            assert_eq!(body(&fx, name).as_deref(), Some(name), "{hash}");
        }
        assert_eq!(binned(bin.path()), Vec::new(), "{hash}");
    }
}

/// The same, and then the release that was deleted is picked again. The scan
/// filed the old episode 1 under that very title, in the history of an older
/// version (`old`) too.
#[tokio::test]
async fn an_old_file_is_not_of_the_deleted_release_that_is_picked_again() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let web = "[Group] 86 EIGHTY-SIX Part 2 - 12 (WEB 1080p)";
    let web_file = format!("{web}.mkv");
    // The file picker writes no history row for an episode with a file, the
    // other grabs do.
    for (hash, mapped, numbers, has_row) in [
        ("sameall", false, 12..=14, false),
        ("samelone", false, 12..=12, false),
        ("sameallrow", false, 12..=14, true),
        ("samelonerow", false, 12..=12, true),
        ("samemapped", true, 12..=14, false),
        ("samemappedlone", true, 12..=12, false),
    ] {
        if mapped {
            split_season_1(&EIGHTY_SIX_2).await;
        } else {
            anibridge::seed_tvdb_placements_for_tests(&[]).await;
        }
        let library = tagged(numbers, "mp4");
        let library = strs(&library);
        for hash in [hash.to_string(), format!("old{hash}")] {
            let grab = (web, &[12][..]);
            let (fx, bin) =
                sequel_download(&hash, &EIGHTY_SIX_2, TAGGED, grab, &[&web_file], &library).await;
            post_processing::run_once(&fx.state).await;
            let own = fx.media_root.path().join("Show Title/Season 01/S01E12.mkv");
            std::fs::remove_file(own).expect("Ryokan's episode 12 landed beside the old files");
            episode_tags::clear_episode_tag(&fx.db, fx.series_id, 12)
                .await
                .unwrap();
            episode_tags::mark_grab_history_removed(&fx.db, fx.series_id, 12)
                .await
                .unwrap();
            set_grab_state(&fx, &hash, "removed").await;
            post_processing::scan_library_for_unclassified(&fx.state).await;
            if hash.starts_with("old") {
                forget_who_wrote_it(&fx).await;
            }

            let next = next_download(&fx, &hash, web, &[12], &[&web_file]).await;
            if has_row {
                let class = source::classify_release_sync(web, None);
                episode_tags::record_grab(&fx.db, fx.series_id, 12, &class, web, "Group", 1, false)
                    .await
                    .unwrap();
            }
            post_processing::run_once(&fx.state).await;

            for name in &library {
                assert_eq!(body(&fx, name).as_deref(), Some(*name), "{hash}");
            }
            assert_eq!(binned(bin.path()), Vec::new(), "{hash}");
            assert_eq!(grab_state(&fx, next).await, "imported", "{hash}");
            assert_eq!(
                body(&fx, "Season 01/S01E12.mkv").as_deref(),
                Some("video content"),
                "{hash}"
            );
        }
    }
}

/// TVDB's season 2 is two entries, and the second one's folder has a file of
/// the first. The library scan filed it under the second one's old batch.
#[tokio::test]
async fn a_scanned_file_of_an_unclear_season_is_not_replaced() {
    const REZERO_2_PART_2: Sequel = Sequel {
        anilist_id: 119661,
        romaji: "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2",
        english: "Re:ZERO -Starting Life in Another World- Season 2 Part 2",
        episodes: 12,
        prequel_id: 108632,
        prequel_romaji: "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
        prequel_english: "Re:ZERO -Starting Life in Another World- Season 2",
        prequel_episodes: 38,
    };
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (21355, 1, 1, 1, 25),
        (REZERO_2_PART_2.prequel_id, 1, 2, 1, 13),
        (REZERO_2_PART_2.anilist_id, 1, 2, 14, 25),
    ])
    .await;
    let library = ["Season 02/S02E05.mkv"];
    let show = "Re Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2";
    let title = format!("[Group] {show} - 05 (BD 1080p)");
    let file = format!("{title}.mkv");
    for (hash, template) in [
        ("unclearscan", naming::DEFAULT_EPISODE_FILE_FORMAT),
        ("unclearscantag", TAGGED),
    ] {
        let grab = (title.as_str(), &[5][..]);
        let (fx, bin) =
            sequel_download(hash, &REZERO_2_PART_2, template, grab, &[&file], &library).await;
        scan_under_an_old_batch(&fx, &format!("[Old] {show} (WEB 1080p) [Batch]")).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(body(&fx, library[0]).as_deref(), Some(library[0]), "{hash}");
        assert_eq!(binned(bin.path()), Vec::new(), "{hash}");
    }
}

/// The first season's file in the second one's folder, which the library
/// scan filed under the second one's old batch. A name that says another
/// season, or none, is not the episode for that.
#[tokio::test]
async fn a_scanned_file_of_the_first_season_is_not_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(YOUJO_SENKI_2.anilist_id, 1, 2, Some(0))]).await;
    let title = "[Group] Youjo Senki II - 02 (BD 1080p)";
    let file = format!("{title}.mkv");
    for (hash, old) in [
        ("firstnamed", "Season 01/Youjo Senki - S01E02.mkv"),
        ("firstrelease", "[Old] Youjo Senki - 02 [480p].mkv"),
        ("firstbare", "Season 01/S01E02.mkv"),
    ] {
        let grab = (title, &[2][..]);
        let template = naming::DEFAULT_EPISODE_FILE_FORMAT;
        let (fx, bin) =
            sequel_download(hash, &YOUJO_SENKI_2, template, grab, &[&file], &[old]).await;
        scan_under_an_old_batch(&fx, "[Old] Youjo Senki II (WEB 1080p) [Batch]").await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(body(&fx, old).as_deref(), Some(old), "{hash}");
        assert_eq!(binned(bin.path()), Vec::new(), "{hash}");
    }
}

/// What has to go on working: a second part's library numbered from 1. Its
/// late episodes have numbers the first part's end has too, and are replaced
/// by the old files beside them, by Ryokan's own episode 1 where only the
/// last old file is left, and by the pack that brings episode 1 along. Under
/// `old`, the history does not say who wrote its rows.
#[tokio::test]
async fn a_part_numbered_from_1_is_still_upgraded() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&EIGHTY_SIX_2).await;
    let name = |n: i32| format!("86 EIGHTY-SIX Part 2 - {n:02} (BD 1080p)");
    let whole: Vec<i32> = (1..=12).collect();
    for (hash, group, old, imported, grabbed) in [
        (
            "fromoneold",
            "[Group] ",
            &whole[1..],
            &whole[..0],
            &whole[11..],
        ),
        (
            "fromonefirst",
            "[Group] ",
            &whole[11..],
            &whole[..1],
            &whole[11..],
        ),
        (
            "fromoneours",
            "[Group] ",
            &whole[11..],
            &whole[..11],
            &whole[11..],
        ),
        ("fromonenone", "", &whole[11..], &whole[..11], &whole[11..]),
        ("fromoneallours", "", &whole[..0], &whole[1..], &whole[11..]),
        (
            "oldgroup",
            "[Group] ",
            &whole[..0],
            &whole[11..],
            &whole[11..],
        ),
        ("oldnone", "", &whole[11..], &whole[..11], &whole[11..]),
        ("oldallours", "", &whole[..0], &whole[1..], &whole[11..]),
        (
            "fromonepack",
            "[Group] ",
            &whole[11..],
            &whole[..0],
            &whole[..],
        ),
    ] {
        let library = tagged([imported, old].concat(), "mkv");
        let title = match grabbed {
            [one] => format!("[Group] {}", name(*one)),
            _ => "[Group] 86 EIGHTY-SIX Part 2 - 01-12 (BD 1080p)".to_string(),
        };
        let files: Vec<String> = grabbed
            .iter()
            .map(|n| format!("[Group] {}.mkv", name(*n)))
            .collect();
        let grab = (title.as_str(), grabbed);
        let (fx, bin) = sequel_download(
            hash,
            &EIGHTY_SIX_2,
            TAGGED,
            grab,
            &strs(&files),
            &strs(&library),
        )
        .await;
        for &n in imported {
            let release = format!("{group}{}", name(n));
            let earlier = format!("{hash}{n}");
            let done = grabbed_torrents::record_grab(
                &fx.db,
                &earlier,
                &release,
                fx.series_id,
                &[n],
                false,
            )
            .await
            .unwrap()
            .unwrap();
            sqlx::query("UPDATE grabbed_torrents SET state = 'imported' WHERE id = ?")
                .bind(done)
                .execute(&fx.db)
                .await
                .unwrap();
            let landed = episode_tags::LandedFile {
                release_title: &release,
                release_group: group.trim_matches(['[', ']', ' ']),
                quality_tag: "BluRay-1080p",
                file_name: &format!("S01E{n:02}.mkv"),
                size_bytes: 1,
                is_batch: false,
            };
            episode_tags::complete_grab_history(&fx.db, fx.series_id, n, &landed)
                .await
                .unwrap();
        }
        if hash.starts_with("old") {
            forget_who_wrote_it(&fx).await;
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_ne!(import_mode(&fx).await, "partial", "{hash}");
        let of_12 = "Season 01/S01E12.mkv";
        assert_eq!(body(&fx, of_12).as_deref(), Some("video content"), "{hash}");
        let gone = vec![("S01E12.mkv".to_string(), of_12.to_string())];
        assert_eq!(binned(bin.path()), gone, "{hash}");
        let there = library.len().max(grabbed.len());
        assert_eq!(landed(&fx).len(), there, "{hash}: {:?}", landed(&fx));
    }
}

/// Deletes `episode` on the series page and restores its file from the bin.
async fn delete_and_restore(fx: &ImportFixture, bin: &std::path::Path, episode: i32) {
    use crate::handlers::library;
    use axum::extract::{Path, State};
    let state = || State(fx.state.clone());
    let deleted = library::episodes::delete_episode_file(
        state(),
        axum_htmx::HxRequest(false),
        Path((fx.series_id, episode)),
    )
    .await;
    assert_eq!(deleted.status(), axum::http::StatusCode::OK);
    let name = format!("S01E{episode:02}.mkv");
    let entry = crate::services::recycle::list_entries(bin.to_str().unwrap())
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.dir.join(&name).exists())
        .expect("the deleted file is in the bin");
    let restored = library::recycle::restore(state(), Path(entry.entry_id)).await;
    assert_eq!(restored.status(), axum::http::StatusCode::OK);
}

/// The same with a pack an older version imported, whose rows do not say who
/// wrote them, and the old file deleted on the series page and put back.
#[tokio::test]
async fn an_old_file_back_from_the_bin_is_still_not_from_the_pack() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&SPY_FAMILY_2).await;
    let library = tagged([13, 14], "mkv");
    let library = strs(&library);
    let pack = "SPY x FAMILY Part 2 (BD 1080p)";
    let files = [
        "SPY x FAMILY Part 2 - 02 (BD 1080p).mkv",
        "SPY x FAMILY Part 2 - 13 (BD 1080p).mkv",
    ];
    let next = "[Other] SPY x FAMILY Part 2 - 13 (BD 1080p)";
    let next_file = format!("{next}.mkv");
    for (hash, restored) in [("oldpackfound", false), ("oldpackrestored", true)] {
        let grab = (pack, &[2, 13][..]);
        let (fx, bin) = sequel_download(hash, &SPY_FAMILY_2, TAGGED, grab, &files, &library).await;
        post_processing::run_once(&fx.state).await;
        assert_eq!(import_mode(&fx).await, "partial", "{hash}");
        forget_who_wrote_it(&fx).await;
        post_processing::scan_library_for_unclassified(&fx.state).await;
        if restored {
            delete_and_restore(&fx, bin.path(), 13).await;
        }

        let grab = next_download(&fx, &format!("{hash}b"), next, &[13], &[&next_file]).await;
        post_processing::run_once(&fx.state).await;

        assert_eq!(body(&fx, library[0]).as_deref(), Some(library[0]), "{hash}");
        assert_eq!(grab_state(&fx, grab).await, "pending", "{hash}");
    }
}

/// A file Ryokan placed is still its own once it is back from the bin.
#[tokio::test]
async fn a_restored_episode_of_a_pack_with_no_group_is_still_upgraded() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&SENGOKU_YOUKO_2).await;
    let show = "Sengoku Youko The Thousandfold Chaos Arc";
    let pack = format!("{show} - 14-15 (WEB 1080p)");
    let files = [14, 15].map(|n| format!("{show} - {n} (WEB 1080p).mkv"));
    let next = format!("[Other] {show} - 14 (BD 1080p)");
    let next_file = format!("{next}.mkv");
    for mode in ["hardlink", "copy", "move"] {
        let grab = (pack.as_str(), &[14, 15][..]);
        let hash = format!("restored{mode}");
        let (fx, bin) =
            sequel_download(&hash, &SENGOKU_YOUKO_2, TAGGED, grab, &strs(&files), &[]).await;
        sqlx::query("UPDATE config SET post_processing_mode = ? WHERE id = 1")
            .bind(mode)
            .execute(&fx.db)
            .await
            .unwrap();
        post_processing::run_once(&fx.state).await;
        // Another release has other bytes. Not through the link to the
        // download.
        let own = fx.media_root.path().join("Show Title/Season 01/S01E14.mkv");
        std::fs::remove_file(&own).unwrap();
        std::fs::write(&own, OLD_BODY).unwrap();
        delete_and_restore(&fx, bin.path(), 14).await;

        let grab = next_download(&fx, &format!("{hash}b"), &next, &[14], &[&next_file]).await;
        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, grab).await, "imported", "{mode}");
        assert_eq!(landed(&fx), ["S01E14.mkv", "S01E15.mkv"], "{mode}");
        let gone = vec![("S01E14.mkv".to_string(), OLD_BODY.to_string())];
        assert_eq!(binned(bin.path()), gone, "{mode}");
    }
}

/// The show's name before the number says no more than the number alone. As
/// the one old file left, TVDB's episode 1 of a second part is not replaced
/// by the episode of that number, until its own episode 1 is there.
#[tokio::test]
async fn a_lone_number_behind_the_shows_name_is_not_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let eighty_six = "86 EIGHTY-SIX Part 2";
    let spy_family = "SPY x FAMILY Part 2";
    let sengoku = "Sengoku Youko The Thousandfold Chaos Arc";
    for (i, (part, name, episode, old)) in [
        (
            &EIGHTY_SIX_2,
            eighty_six,
            12,
            "Season 01/86 EIGHTY-SIX - S01E12.mkv",
        ),
        (
            &SPY_FAMILY_2,
            spy_family,
            13,
            "Season 01/SPY x FAMILY - S01E13.mkv",
        ),
        (
            &SPY_FAMILY_2,
            spy_family,
            13,
            "Season 01/SPY x FAMILY - S01E13 - Project Apple.mkv",
        ),
        (
            &SPY_FAMILY_2,
            spy_family,
            13,
            "Season 01/[Old] SPY x FAMILY - 13.mkv",
        ),
        (
            &SPY_FAMILY_2,
            spy_family,
            13,
            "Season 01/SPYxFAMILY - S01E13.mkv",
        ),
        (
            &EIGHTY_SIX_2,
            eighty_six,
            12,
            "Season 01/86 EIGHTY-SIX - S01E12 - Shin Part 2.mkv",
        ),
        (
            &SENGOKU_YOUKO_2,
            sengoku,
            14,
            "Season 01/Sengoku Youko - S01E14.mkv",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        for known in [true, false] {
            let hash = format!("showlone{i}{known}");
            let title = format!("[Group] {name} - {episode:02} (BD 1080p)");
            let file = format!("{title}.mkv");
            let grab = (title.as_str(), &[episode][..]);
            let template = naming::DEFAULT_EPISODE_FILE_FORMAT;
            let (fx, bin) = sequel_download(&hash, part, template, grab, &[&file], &[old]).await;
            if known {
                split_season_1(part).await;
            } else {
                anibridge::seed_tvdb_placements_for_tests(&[]).await;
                sqlx::query("DELETE FROM provider_metadata_cache WHERE provider_id = ?")
                    .bind(part.prequel_id)
                    .execute(&fx.db)
                    .await
                    .unwrap();
            }

            post_processing::run_once(&fx.state).await;

            assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
            assert_eq!(body(&fx, old).as_deref(), Some(old), "{hash}");
            assert_eq!(binned(bin.path()), Vec::new(), "{hash}");
            assert_eq!(landed(&fx).len(), 2, "{hash}: {:?}", landed(&fx));

            // The page shows and Delete takes the import, whichever of the
            // two the folder lists first.
            let mut here = landed(&fx);
            for _ in 0..2 {
                let scan = here
                    .iter()
                    .map(|name| EpisodeFile::at(&format!("Season 01/{name}")).unwrap())
                    .collect();
                let total = i64::from(part.episodes);
                let read = own_season::read_files(&fx.db, fx.series_id, total, scan).await;
                let read = own_season::surest_first(&fx.db, fx.series_id, read).await;
                let first = read.held().find(|f| f.holds(episode));
                assert_ne!(first.expect(&hash).filename, old, "{hash}: {here:?}");
                here.reverse();
            }

            // Episode 1 comes, and then a better copy of the other one.
            for (n, group) in [(1, "[Group]"), (episode, "[Other]")] {
                let title = format!("{group} {name} - {n:02} (BD 1080p)");
                let file = format!("{title}.mkv");
                let next = next_download(&fx, &format!("{hash}{n}"), &title, &[n], &[&file]).await;
                std::fs::write(
                    fx.source_dir
                        .with_file_name(format!("{hash}{n}"))
                        .join(&file),
                    format!("episode {n} of {group}"),
                )
                .unwrap();
                assert_eq!(body(&fx, old).as_deref(), Some(old), "{hash}: before {n}");
                post_processing::run_once(&fx.state).await;
                assert_eq!(grab_state(&fx, next).await, "imported", "{hash}: {n}");
            }
            assert_eq!(body(&fx, old), None, "{hash}");
            assert_eq!(landed(&fx).len(), 2, "{hash}: {:?}", landed(&fx));
        }
    }
}

/// What has to go on working with the show's name in the files: a lone one
/// whose name says the part, one beside the part's first episodes, and one
/// Ryokan imported. The history knows of the last only.
#[tokio::test]
async fn a_number_behind_the_parts_name_is_still_replaced() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let new_86 = (EIGHTY_SIX_12, 12);
    let new_spy = ("[Group] SPY x FAMILY Part 2 - 13 (BD 1080p)", 13);
    let new_sengoku = (
        "[Group] Sengoku Youko The Thousandfold Chaos Arc - 14 (BD 1080p)",
        14,
    );
    for (i, (part, (title, episode), old, beside)) in [
        (
            &EIGHTY_SIX_2,
            new_86,
            "86 EIGHTY-SIX Part 2 - S01E12.mp4",
            None,
        ),
        (
            &EIGHTY_SIX_2,
            new_86,
            "86 - Eighty Six Part 2 - S01E12.mkv",
            None,
        ),
        (
            &EIGHTY_SIX_2,
            new_86,
            "86 EIGHTY-SIX - S01E12.mkv",
            Some("86 EIGHTY-SIX - S01E03.mkv"),
        ),
        (
            &SPY_FAMILY_2,
            new_spy,
            "SPY x FAMILY Cour 2 - S01E13.mp4",
            None,
        ),
        (
            &SPY_FAMILY_2,
            new_spy,
            "SPY×FAMILY Part 2 - S01E13.mkv",
            None,
        ),
        (
            &SENGOKU_YOUKO_2,
            new_sengoku,
            "Sengoku Youko - Senma Konton-hen - S01E14.mkv",
            None,
        ),
        (
            &SENGOKU_YOUKO_2,
            new_sengoku,
            "Sengoku Youko - The Thousandfold Chaos Arc - S01E14.mp4",
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        split_season_1(part).await;
        let hash = format!("partlone{i}");
        let file = format!("{title}.mkv");
        let library: Vec<String> = [Some(old), beside]
            .into_iter()
            .flatten()
            .map(|name| format!("Season 01/{name}"))
            .collect();
        let grab = (title, &[episode][..]);
        let template = naming::DEFAULT_EPISODE_FILE_FORMAT;
        let (fx, bin) =
            sequel_download(&hash, part, template, grab, &[&file], &strs(&library)).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        let gone = vec![(old.to_string(), library[0].clone())];
        assert_eq!(binned(bin.path()), gone, "{hash}");
        assert_eq!(landed(&fx).len(), library.len(), "{hash}");
    }

    split_season_1(&EIGHTY_SIX_2).await;
    let old = "86 EIGHTY-SIX - S01E12.mkv";
    let library = format!("Season 01/{old}");
    let grab = (EIGHTY_SIX_12, &[12][..]);
    let file = format!("{EIGHTY_SIX_12}.mkv");
    let template = naming::DEFAULT_EPISODE_FILE_FORMAT;
    let (fx, bin) = sequel_download(
        "partours",
        &EIGHTY_SIX_2,
        template,
        grab,
        &[&file],
        &[&library],
    )
    .await;
    remember_import(&fx, 12, "[Old] 86 EIGHTY-SIX Part 2 - 12 (480p)", old).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(binned(bin.path()), vec![(old.to_string(), library.clone())]);
}

/// TVDB's numbers behind the show's name: a pack of the whole part leaves
/// none of the old files, and in a folder with both parts episode 12 takes
/// no file, whose number is the second part's first.
#[tokio::test]
async fn a_folder_numbered_as_the_show_is_read_as_a_whole() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&EIGHTY_SIX_2).await;
    let old = |n: i32| format!("86 EIGHTY-SIX - S01E{n:02}.mkv");
    let in_season = |n: i32| format!("Season 01/{}", old(n));
    let template = naming::DEFAULT_EPISODE_FILE_FORMAT;

    let library: Vec<String> = (12..=23).map(in_season).collect();
    let files: Vec<String> = (1..=12)
        .map(|n| format!("[Group] 86 EIGHTY-SIX Part 2 - {n:02} (BD 1080p).mkv"))
        .collect();
    let episodes: Vec<i32> = (1..=12).collect();
    let pack = (
        "[Group] 86 EIGHTY-SIX Part 2 - 01-12 (BD 1080p)",
        &episodes[..],
    );
    let (fx, bin) = sequel_download(
        "showpack",
        &EIGHTY_SIX_2,
        template,
        pack,
        &strs(&files),
        &strs(&library),
    )
    .await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let gone: Vec<(String, String)> = (12..=23).map(|n| (old(n), in_season(n))).collect();
    assert_eq!(binned(bin.path()), gone);
    assert_eq!(landed(&fx).len(), 12, "{:?}", landed(&fx));

    let library: Vec<String> = (1..=23).map(in_season).collect();
    let grab = (EIGHTY_SIX_12, &[12][..]);
    let file = format!("{EIGHTY_SIX_12}.mkv");
    let (fx, bin) = sequel_download(
        "showboth",
        &EIGHTY_SIX_2,
        template,
        grab,
        &[&file],
        &strs(&library),
    )
    .await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(binned(bin.path()), Vec::new());
    assert_eq!(landed(&fx).len(), 24, "{:?}", landed(&fx));
}

/// A pack can list its episodes in any order. The one old file goes with
/// the new file of its number, since the new episode 1 is there by then.
#[tokio::test]
async fn a_pack_that_lists_its_last_episode_first_leaves_no_old_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    split_season_1(&SPY_FAMILY_2).await;
    let old = "SPY x FAMILY - S01E13.mkv";
    let library = format!("Season 01/{old}");
    let files: Vec<String> = (1..=13)
        .rev()
        .map(|n| format!("[Group] SPY x FAMILY Part 2 - {n:02} (BD 1080p).mkv"))
        .collect();
    let episodes: Vec<i32> = (1..=13).collect();
    let pack = (
        "[Group] SPY x FAMILY Part 2 (01-13) (BD 1080p)",
        &episodes[..],
    );
    let template = naming::DEFAULT_EPISODE_FILE_FORMAT;
    let (fx, bin) = sequel_download(
        "packbackwards",
        &SPY_FAMILY_2,
        template,
        pack,
        &strs(&files),
        &[&library],
    )
    .await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(binned(bin.path()), vec![(old.to_string(), library.clone())]);
    assert_eq!(landed(&fx).len(), 13, "{:?}", landed(&fx));
}
