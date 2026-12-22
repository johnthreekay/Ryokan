//! A library file at the very name an import renders is that episode's
//! file, whatever its name says when it is read back. Settings accepts
//! templates whose names do not say enough for `files_to_retire`, and such
//! a file must be judged and recycled like any other old one.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, grab_state, landed, library_bodies, run_recording_deletes, tag_of_episode_1,
    worse_release_over_a_better_file, write_library_episode,
};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::models::grabbed_torrents;
use crate::services::naming;
use crate::services::post_processing;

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
