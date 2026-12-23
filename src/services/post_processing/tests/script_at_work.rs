//! A custom script still at work on an episode's file, and the next
//! release of that episode: the import waits for the script, or the
//! script's output replaces the upgrade.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::POST_PROC_TEST_SERIALIZER;
use super::batch_import_live::{
    BatchClient, collect_files, complete_file, complete_torrent, grab_state, seed_config,
    seed_imported_e05, temp_dirs,
};
use crate::models::grabbed_torrents;
use crate::services::notifications::{self, NotificationEvent, script};
use crate::services::post_processing;
use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

const OLD_RELEASE: &str = "[SubsPlease] PSYREN - 09 (1080p)";
const UPGRADE: &str = "PSYREN S01E09 Dolkey 1080p CR WEB-DL AAC2.0 H.264-VARYG";

/// The usual in-place re-encode: `ffmpeg -i "$f" tmp && mv tmp "$f"`.
/// It has the file open from its start, and waits for `go` to finish.
const RE_ENCODE: &str = r#"exec 3<"$ryokan_dest_path"
echo "$ryokan_dest_path" >> runs
while [ ! -e go ]; do sleep 0.05; done
cat <&3 > encoded.tmp
mv encoded.tmp "$ryokan_dest_path""#;

/// sickbeard_mp4_automator's way: the output grows beside the file under
/// another extension, then "the original" is deleted.
const CONVERT_AND_DELETE: &str = r#"exec 3<"$ryokan_dest_path"
echo "$ryokan_dest_path" >> runs
echo half > "${ryokan_dest_path%.mkv}.mp4"
while [ ! -e go ]; do sleep 0.05; done
cat <&3 > "${ryokan_dest_path%.mkv}.mp4"
rm -f "$ryokan_dest_path""#;

async fn save_script(db: &sqlx::SqlitePool, dir: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("post.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO notification_providers (name, kind, enabled, config_json)
         VALUES ('post', 'script', 1, ?) RETURNING id",
    )
    .bind(serde_json::json!({"path": path, "timeout_secs": 60}).to_string())
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO notification_settings (provider_id, event_kind, enabled)
         VALUES (?, 'Imported', 1)",
    )
    .bind(id)
    .execute(db)
    .await
    .unwrap();
}

/// Grab `release` for the series' episodes, finish its download holding
/// `files`, and run one post-processing pass. Returns the grab.
async fn land(
    db: &sqlx::SqlitePool,
    downloads: &Path,
    series_id: i64,
    release: &str,
    episodes: &[i32],
    files: &[(&str, &str)],
) -> (i64, crate::AppState) {
    let hash = format!("hash-{release}").to_lowercase();
    for (name, bytes) in files {
        std::fs::write(downloads.join(name), bytes).unwrap();
    }
    let grab =
        grabbed_torrents::record_grab(db, &hash, release, series_id, episodes, episodes.len() > 1)
            .await
            .unwrap()
            .unwrap();
    let client = Arc::new(BatchClient::new(
        complete_torrent(&hash, downloads),
        files.iter().map(|(name, _)| complete_file(name)).collect(),
    ));
    let state = build_test_app_state(db.clone(), Some(client));
    notifications::rebuild_notification_providers_cache(&state.notification_providers, db).await;
    post_processing::run_once(&state).await;
    (grab, state)
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never happened: {what}");
}

/// Every video of the library with its content.
fn library(media: &Path) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = walkdir::WalkDir::new(media)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|x| x == "mkv" || x == "mp4")
        })
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read_to_string(e.path()).unwrap(),
            )
        })
        .collect();
    found.sort();
    found
}

async fn waiting_lines(db: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE 'Import waiting for%'")
        .fetch_one(db)
        .await
        .unwrap()
}

/// The first release lands and its script starts; the upgrade finishes
/// downloading while the script is at work; the script ends.
async fn upgrade_during_a_script(tag: &str, body: &str) {
    let (root, downloads, media) = temp_dirs(tag);
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    let series_id = seed_series(&db, 204011, "PSYREN").await;
    let scripts = root.join("scripts");
    save_script(&db, &scripts, body).await;
    let folder = media.join("PSYREN");
    let episode = "PSYREN - S01E09.mkv".to_string();

    let old_file = format!("{OLD_RELEASE}.mkv");
    let (old, _) = land(
        &db,
        &downloads,
        series_id,
        OLD_RELEASE,
        &[9],
        &[(&old_file, "old release")],
    )
    .await;
    assert_eq!(grab_state(&db, old).await, "imported");
    let runs = scripts.join("runs");
    wait_until("the script's start", || runs.exists()).await;

    let new_file = format!("{UPGRADE}.mkv");
    let (new, state) = land(
        &db,
        &downloads,
        series_id,
        UPGRADE,
        &[9],
        &[(&new_file, "upgrade")],
    )
    .await;
    assert_eq!(grab_state(&db, new).await, "pending", "it waits");
    assert_eq!(grab_state(&db, old).await, "imported");
    assert_eq!(
        library(&media)
            .into_iter()
            .find(|(name, _)| *name == episode),
        Some((episode.clone(), "old release".into())),
        "the file the script works on is left where it is"
    );
    post_processing::run_once(&state).await;
    assert_eq!(waiting_lines(&db).await, 1, "said once, not every pass");

    std::fs::write(scripts.join("go"), b"").unwrap();
    wait_until("the script's end", || {
        script::at_work_on(&folder, 9..=9).is_none()
    })
    .await;
    // No script for the upgrade: what is on disk is what the import left.
    sqlx::query("DELETE FROM notification_providers")
        .execute(&db)
        .await
        .unwrap();
    post_processing::run_once(&state).await;
    assert_eq!(grab_state(&db, new).await, "imported");
    assert_eq!(grab_state(&db, old).await, "replaced");
    wait_until("the upgrade's dropped run", || {
        script::at_work_on(&folder, 9..=9).is_none()
    })
    .await;
    assert_eq!(
        library(&media),
        vec![(episode, "upgrade".to_string())],
        "the library holds what the record says"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_upgrade_waits_for_the_script_re_encoding_the_old_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    upgrade_during_a_script("script-re-encode", RE_ENCODE).await;
}

#[tokio::test]
async fn an_upgrade_waits_for_the_script_that_deletes_its_original() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    upgrade_during_a_script("script-convert", CONVERT_AND_DELETE).await;
}

/// A claim on `file`, as the run of its import holds one.
fn claim_on(file: &Path, episode_number: i32) -> script::Claim {
    script::claim(&NotificationEvent::Imported {
        series_id: 1,
        series_title: "Show".into(),
        episode_number,
        special: false,
        source_path: String::new(),
        dest_path: file.display().to_string(),
        quality_tag: String::new(),
        change: Default::default(),
    })
    .expect("an import names its file")
}

#[tokio::test]
async fn a_pack_waits_whole_and_the_wait_is_no_stall() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (root, downloads, media) = temp_dirs("script-pack");
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    let series_id = seed_series(&db, 9021, "Show").await;
    let (e05, _) = seed_imported_e05(&db, &media, series_id).await;
    let at_work = claim_on(&e05, 5);

    let (pack, state) = land(
        &db,
        &downloads,
        series_id,
        "Show 05-06 (1080p)",
        &[5, 6],
        &[
            ("Show - 05 (1080p).mkv", "new five"),
            ("Show - 06 (1080p).mkv", "new six"),
        ],
    )
    .await;
    // Filing episode 6 alone would leave the pack imported in part, and
    // episode 5 is then never come back for.
    assert_eq!(collect_files(&media, "mkv"), vec!["Show - S01E05.mkv"]);
    assert_eq!(std::fs::read_to_string(&e05).unwrap(), "old bytes");

    // A queue of encodes can be longer than the stall timer.
    sqlx::query(
        "UPDATE grabbed_torrents SET completed_seen_at = datetime('now', '-48 hours') WHERE id = ?",
    )
    .bind(pack)
    .execute(&db)
    .await
    .unwrap();
    post_processing::run_once(&state).await;
    assert_eq!(grab_state(&db, pack).await, "pending", "not given up on");
    assert_eq!(
        grabbed_torrents::completed_seen_at(&db, pack).await,
        None,
        "the clock starts over"
    );

    drop(at_work);
    post_processing::run_once(&state).await;
    assert_eq!(grab_state(&db, pack).await, "imported");
    assert_eq!(
        library(&media),
        vec![
            ("Show - S01E05.mkv".to_string(), "new five".to_string()),
            ("Show - S01E06.mkv".to_string(), "new six".to_string()),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The preflight has no slot for a video with no number in its name; the
/// loop places it by the grab's list.
#[tokio::test]
async fn a_batch_of_one_unnumbered_video_waits_too() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (root, downloads, media) = temp_dirs("script-unnumbered");
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    let series_id = seed_series(&db, 9024, "Show").await;
    let (e05, _) = seed_imported_e05(&db, &media, series_id).await;
    let at_work = claim_on(&e05, 5);

    let (grab, state) = land(
        &db,
        &downloads,
        series_id,
        "Show 05-06 (1080p)",
        &[5, 6],
        &[("Show (1080p).mkv", "five and six")],
    )
    .await;
    assert_eq!(grab_state(&db, grab).await, "pending");
    assert_eq!(std::fs::read_to_string(&e05).unwrap(), "old bytes");

    drop(at_work);
    post_processing::run_once(&state).await;
    assert_eq!(grab_state(&db, grab).await, "imported");
    assert_eq!(
        library(&media),
        vec![(
            "Show - S01E05-E06.mkv".to_string(),
            "five and six".to_string()
        )]
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Imports in general do not wait for scripts, only one for the episode a
/// script works on.
#[tokio::test]
async fn another_episode_does_not_wait() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (root, downloads, media) = temp_dirs("script-other-episode");
    let db = in_memory_pool().await;
    seed_config(&db, &media).await;
    let series_id = seed_series(&db, 9022, "Show").await;
    let (e05, _) = seed_imported_e05(&db, &media, series_id).await;
    let _at_work = claim_on(&e05, 5);
    let another_show = media.join("Show 2/Season 01/Show 2 - S01E06.mkv");
    let _also_at_work = claim_on(&another_show, 6);

    // Beside episode 6 the folder holds an episode 5 the grab is not for.
    let (grab, _) = land(
        &db,
        &downloads,
        series_id,
        "Show - 06 (1080p)",
        &[6],
        &[
            ("Show - 05 (1080p).mkv", "a stranger"),
            ("Show - 06 (1080p).mkv", "six"),
        ],
    )
    .await;
    assert_eq!(grab_state(&db, grab).await, "imported");
    assert_eq!(
        library(&media),
        vec![
            ("Show - S01E05.mkv".to_string(), "old bytes".to_string()),
            ("Show - S01E06.mkv".to_string(), "six".to_string()),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}
