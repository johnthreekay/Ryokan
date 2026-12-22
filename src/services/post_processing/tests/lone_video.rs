//! A download whose one wanted video names no episode. It takes the
//! grab's episode only when that is one file's worth (a single episode,
//! a short run) and the video is no extra: a pack narrowed to its
//! creditless opening, or to a bundled film, is not the pack's first
//! episode.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, landed, library_bodies, write_library_episode};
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
