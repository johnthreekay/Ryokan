//! A download whose one wanted video names no episode. It takes the
//! grab's episode only when that is one file's worth (a single episode,
//! a short run) and the video is no extra: a pack narrowed to its
//! creditless opening, or to a bundled film, is not the pack's first
//! episode. Nor is a file numbered between two episodes the grab's.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, grab_state, landed, library_bodies, write_library_episode};
use super::run_once::{ImportFixture, seed_import_fixture};
use crate::services::post_processing;

fn write_nested_sources(fx: &ImportFixture, files: &[&str]) {
    for name in files {
        let path = fx.source_dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"video content").unwrap();
    }
}

/// The picker with only the creditless opening ticked: the client lists
/// the other files as not wanted, which the import never sees.
#[tokio::test]
async fn a_pack_narrowed_to_its_opening_never_replaces_episode_1() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 01-12 (BD 1080p)";
    let files =
        ["[Group] Show Title - 01-12 (BD 1080p)/Extras/[Group] Show Title - NCOP (BD 1080p).mkv"];
    let episodes: Vec<i32> = (1..=12).collect();
    let fx = seed_import_fixture("lonencop", title, &episodes, true, &files).await;
    let old = write_library_episode(&fx, 1);
    write_nested_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert!(old.exists(), "episode 1's file is still in the library");
    assert_eq!(library_bodies(&fx), vec![OLD_BODY.to_string()]);
}

/// A bundled film or recap ticked alone out of a pack: no extras word
/// says so, but one unnumbered file is not "the first of twelve".
#[tokio::test]
async fn a_pack_narrowed_to_one_unnumbered_video_never_replaces_episode_1() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 01-12 (BD 1080p)";
    let files = ["[Group] Show Title - 01-12 (BD 1080p)/[Group] Show Title (BD 1080p).mkv"];
    let episodes: Vec<i32> = (1..=12).collect();
    let fx = seed_import_fixture("lonefilm", title, &episodes, true, &files).await;
    let old = write_library_episode(&fx, 1);
    write_nested_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert!(old.exists(), "episode 1's file is still in the library");
    assert_eq!(library_bodies(&fx), vec![OLD_BODY.to_string()]);
}

/// A single episode's grab whose download holds only an extra (the
/// episode unticked in the client): the opening is not episode 5.
#[tokio::test]
async fn an_episode_grab_holding_only_its_opening_never_replaces_the_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 05 (1080p)";
    let files = ["[Group] Show Title - 05 (1080p)/[Group] Show Title - NCOP1v2 (1080p).mkv"];
    let fx = seed_import_fixture("loneextra", title, &[5], false, &files).await;
    let old = write_library_episode(&fx, 5);
    write_nested_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert!(old.exists(), "episode 5's file is still in the library");
    assert_eq!(library_bodies(&fx), vec![OLD_BODY.to_string()]);
}

async fn set_entry(fx: &ImportFixture, format: &str, episodes: Option<i32>) {
    sqlx::query("UPDATE series SET format = ?, episodes = ? WHERE id = ?")
        .bind(format)
        .bind(episodes)
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
}

/// A recap grabbed for the finale by a title that lost the dot of `13.5`
/// (https://nyaa.si/view/2170618): its file has the dot.
#[tokio::test]
async fn a_recap_numbered_after_the_finale_never_replaces_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "Show Title S01E13 5 Recap 1080p CR WEB-DL AAC2.0 H.264-GROUP";
    let files = ["Show.Title.S01E13.5.Recap.1080p.CR.WEB-DL.AAC2.0.H.264-GROUP.mkv"];
    // An airing series' count is not known yet.
    for (hash, episodes) in [("lonerecap", Some(13)), ("lonerecapairing", None)] {
        let fx = seed_import_fixture(hash, title, &[13], false, &files).await;
        set_entry(&fx, "TV", episodes).await;
        let old = write_library_episode(&fx, 13);
        write_nested_sources(&fx, &files);

        for _ in 0..2 {
            post_processing::run_once(&fx.state).await;
        }

        assert!(old.exists(), "the finale is still in the library");
        assert_eq!(library_bodies(&fx), vec![OLD_BODY.to_string()]);
        assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    }
}

/// The same for a mark glued to the number, and for a version behind the
/// fraction, which made the name read as the finale's.
#[tokio::test]
async fn a_glued_or_versioned_recap_never_replaces_the_finale() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, title) in [
        ("gluedrecap", "[Group]_Show_Title_Ep13.5_[1080p].mkv"),
        ("gluedrecapv2", "[Group] Show Title - E13.5v2 [1080p].mkv"),
        ("taggedrecapv2", "[Group] Show Title S01E13.5v2 [1080p].mkv"),
    ] {
        let fx = seed_import_fixture(hash, title, &[13], false, &[title]).await;
        set_entry(&fx, "TV", Some(13)).await;
        let old = write_library_episode(&fx, 13);
        write_nested_sources(&fx, &[title]);

        post_processing::run_once(&fx.state).await;

        assert!(old.exists(), "{hash}: the finale is still in the library");
        assert_eq!(library_bodies(&fx), vec![OLD_BODY.to_string()], "{hash}");
    }
}

/// A one-episode special's own release is often numbered by its place in
/// the parent series (`Sword Art Online II: Debriefing - 14.5 - Special`,
/// https://nyaa.si/view/613468).
#[tokio::test]
async fn a_one_episode_entry_takes_its_file_numbered_as_a_half_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 14.5 - Special [720p][AAC].mkv";
    let fx = seed_import_fixture("lonespecial", title, &[1], false, &[title]).await;
    set_entry(&fx, "SPECIAL", Some(1)).await;
    write_nested_sources(&fx, &[title]);

    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx), vec!["Show Title - S01E01.mkv".to_string()]);
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
}

/// The rule's own case stays: one episode's release whose file names no
/// number lands as that episode.
#[tokio::test]
async fn an_episode_grab_whose_file_names_no_number_lands_as_the_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 05 (1080p)";
    let files = ["[Group] Show Title (1080p).mkv"];
    let fx = seed_import_fixture("lonefile", title, &[5], false, &files).await;
    write_nested_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
}
