//! A download whose video is not the episode it is named as: a file ffprobe
//! can't read, or a clip.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, cache_detail, landed, library_bodies, write_library_episode};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason};
use crate::models::grabbed_torrents;
use crate::services::post_processing;
use crate::services::source_ffprobe::with_test_program;
use std::path::{Path, PathBuf};

const TITLE: &str = "[New] Show Title - 01 (BD 1080p)";
const FILE: &str = "[New] Show Title - 01 (BD 1080p).mkv";

/// A stand-in ffprobe that goes by the file's text: `junk` is no media, a
/// `clip` plays for 30 seconds, anything else for a whole episode.
fn ffprobe(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-ffprobe");
    std::fs::write(
        &script,
        r#"#!/bin/sh
for last; do :; done
case "$(cat "$last")" in
  junk) echo "$last: Invalid data found when processing input" >&2; exit 1 ;;
  clip) seconds=30.026 ;;
  *) seconds=1420.006 ;;
esac
echo '{"streams": [{"codec_type": "video", "codec_name": "h264", "width": 1920,
  "height": 1080, "pix_fmt": "yuv420p"}], "format": {"duration": "'$seconds'"}}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// The fixture's release with each file's text, imported by one pass.
async fn import(fx: &ImportFixture, files: &[(&str, &str)], automatic: bool) {
    cache_detail(fx, 12).await;
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    for (name, text) in files {
        std::fs::write(fx.source_dir.join(name), text).unwrap();
    }
    if automatic {
        grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
            .await
            .unwrap();
    }
    let tools = tempfile::TempDir::new().unwrap();
    let program = ffprobe(tools.path());
    with_test_program(&program, post_processing::run_once(&fx.state)).await;
}

async fn assert_unusable(fx: &ImportFixture) {
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("failed", post_processing::UNUSABLE_FILE_REASON)
    );
    assert!(fx.source_dir.join(FILE).is_file(), "the download is kept");
    assert_eq!(fx.tag_states().await, vec![(1, "failed".to_string())]);
}

#[tokio::test]
async fn a_file_with_no_video_replaces_nothing_whoever_picked_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, automatic) in [("junkauto", true), ("junkpick", false)] {
        let fx = seed_import_fixture(hash, TITLE, &[1], false, &[FILE]).await;
        fx.seed_grab_tags(TITLE, &[1]).await;
        write_library_episode(&fx, 1);

        import(&fx, &[(FILE, "junk")], automatic).await;

        assert_eq!(library_bodies(&fx), vec![OLD_BODY], "{hash}");
        let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
        assert_eq!(
            (state.as_str(), reason.as_str()),
            ("failed", post_processing::UNUSABLE_FILE_REASON),
            "{hash}"
        );
    }
}

/// Landed, it would read as on disk and no search would look for the
/// episode again.
#[tokio::test]
async fn a_file_with_no_video_fills_no_missing_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("junkmissing", TITLE, &[1], false, &[FILE]).await;
    fx.seed_grab_tags(TITLE, &[1]).await;

    import(&fx, &[(FILE, "junk")], true).await;

    assert_eq!(landed(&fx), Vec::<String>::new());
    assert_unusable(&fx).await;
}

#[tokio::test]
async fn a_clip_is_taken_only_from_a_person() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("clipmissing", TITLE, &[1], false, &[FILE]).await;
    fx.seed_grab_tags(TITLE, &[1]).await;
    import(&fx, &[(FILE, "clip")], true).await;
    assert_eq!(landed(&fx), Vec::<String>::new());
    assert_unusable(&fx).await;

    for (hash, automatic, left) in [("clipauto", true, OLD_BODY), ("clippick", false, "clip")] {
        let fx = seed_import_fixture(hash, TITLE, &[1], false, &[FILE]).await;
        write_library_episode(&fx, 1);
        import(&fx, &[(FILE, "clip")], automatic).await;
        assert_eq!(library_bodies(&fx), vec![left], "{hash}");
    }
}

/// The episode's Auto search button: a person asked, and Ryokan chose what
/// to take.
#[tokio::test]
async fn a_clip_the_auto_search_button_found_is_not_taken() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let found = async |hash: &'static str| {
        let mut fx = seed_import_fixture(hash, TITLE, &[1], false, &[FILE]).await;
        sqlx::query("DELETE FROM grabbed_torrents")
            .execute(&fx.db)
            .await
            .unwrap();
        let grab = grabbed_torrents::GrabAhead {
            hash,
            torrent_name: TITLE,
            series_id: fx.series_id,
            is_batch: false,
            download_client_id: Some(1),
            source_url: "",
            automatic: false,
            indexer_id: None,
            usenet_post: None,
        };
        let ahead = grabbed_torrents::AheadGrab::write(&fx.db, grab).await;
        let ahead = ahead.found_by_search().await;
        let sent = ahead.sent(hash, TITLE, fx.series_id, &[1], false).await;
        fx.grab_id = sent.unwrap().unwrap();
        fx.seed_grab_tags(TITLE, &[1]).await;
        fx
    };
    let fx = found("clipfound").await;
    import(&fx, &[(FILE, "clip")], false).await;
    assert_eq!(landed(&fx), Vec::<String>::new());
    assert_unusable(&fx).await;

    // An episode it found replaces the file there, as before.
    let fx = found("wholefound").await;
    write_library_episode(&fx, 1);
    import(&fx, &[(FILE, "whole")], false).await;
    assert_eq!(library_bodies(&fx), vec!["whole"]);
}

#[tokio::test]
async fn an_episode_of_full_length_still_lands() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, automatic) in [("wholeauto", true), ("wholepick", false)] {
        let fx = seed_import_fixture(hash, TITLE, &[1], false, &[FILE]).await;
        import(&fx, &[(FILE, "whole")], automatic).await;
        assert_eq!(library_bodies(&fx), vec!["whole"], "{hash}");
    }
}

/// Without an answer from ffprobe (not installed) nothing is refused.
#[tokio::test]
async fn a_file_nothing_could_probe_is_taken_as_before() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("noprobe", TITLE, &[1], false, &[FILE]).await;
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(FILE), "junk").unwrap();
    let missing = fx.source_dir.join("no-ffprobe");
    with_test_program(&missing, post_processing::run_once(&fx.state)).await;
    assert_eq!(library_bodies(&fx), vec!["junk"]);
}

#[tokio::test]
async fn a_packs_other_files_land_beside_an_unusable_one() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[New] Show Title - 01-02 (BD 1080p)";
    let files = [FILE, "[New] Show Title - 02 (BD 1080p).mkv"];
    let fx = seed_import_fixture("junkpack", title, &[1, 2], true, &files).await;
    fx.seed_grab_tags(title, &[1, 2]).await;

    import(&fx, &[(files[0], "junk"), (files[1], "whole")], true).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec!["whole"]);
    assert_eq!(
        fx.tag_states().await,
        vec![(1, "failed".to_string()), (2, "completed".to_string())]
    );
}

/// The library refuses the pack's second file, so the download waits and
/// is read again once the folder is mended. The first one is no episode
/// either time, and is said to be none once.
#[tokio::test]
async fn an_unusable_file_is_told_of_once_while_its_pack_waits() {
    use std::os::unix::fs::PermissionsExt;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[New] Show Title - 01-02 (BD 1080p)";
    let files = [FILE, "[New] Show Title - 02 (BD 1080p).mkv"];
    let fx = seed_import_fixture("junkwaits", title, &[1, 2], true, &files).await;
    let season = fx.media_root.path().join("Show Title/Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let chmod = |mode| {
        std::fs::set_permissions(&season, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    chmod(0o555);
    // Root writes anywhere, so there is nothing to refuse.
    if std::fs::write(season.join("probe"), b"").is_ok() {
        return;
    }
    let bodies = [(files[0], "junk"), (files[1], "whole")];

    import(&fx, &bodies, true).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    chmod(0o755);
    import(&fx, &bodies, true).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec!["whole"]);
    let told: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE message LIKE '%skipped: it is not S01E01%'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(told, 1);
}
