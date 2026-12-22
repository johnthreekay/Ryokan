//! A later cour AniList lists as its own entry while TVDB numbers it on
//! inside an earlier entry's season (`Numbering::tag_season` stored for a
//! rule's offset): the import reads that season's tags counting on.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, landed, library_bodies, write_library_episode};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::services::post_processing;

/// The fixture's series as a later cour: `episodes` of its own after
/// `offset` earlier ones, from a rule, with TVDB season `tag_season`
/// placing it there when known.
async fn make_later_cour(fx: &ImportFixture, episodes: i32, offset: i32, tag_season: Option<i32>) {
    sqlx::query(
        "UPDATE series SET format = 'TV', episodes = ?, cumulative_prior_episodes = ?, \
         cumulative_offset_source = 'rule', cumulative_offset_season = ? WHERE id = ?",
    )
    .bind(episodes)
    .bind(offset)
    .bind(tag_season)
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
}

/// Writes each source file with its own tag as its body.
fn write_tagged_sources(fx: &ImportFixture, names: &[String]) {
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    for name in names {
        let tag = name
            .split(" - ")
            .nth(1)
            .unwrap_or(name)
            .split(' ')
            .next()
            .unwrap();
        std::fs::write(fx.source_dir.join(name), format!("tvdb {tag}")).unwrap();
    }
}

fn tagged(season: i32, numbers: std::ops::RangeInclusive<i32>) -> Vec<String> {
    numbers
        .map(|n| format!("[Group] Show Title - S{season:02}E{n:02} (BD 1080p).mkv"))
        .collect()
}

fn episode_body(fx: &ImportFixture, episode: i32) -> String {
    let path = fx
        .media_root
        .path()
        .join("Show Title")
        .join("Season 01")
        .join(format!("Show Title - S01E{episode:02}.mkv"));
    std::fs::read_to_string(path).unwrap_or_else(|_| "(none)".to_string())
}

/// The season's pack, grabbed for the second cour (24 episodes after 24,
/// TVDB season 2): `S02E25` is its episode 1, and the first cour's
/// `S02E01` to `S02E24` are left in the download.
#[tokio::test]
async fn a_tagged_season_pack_gives_the_second_cour_its_own_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let names = tagged(2, 1..=48);
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let episodes: Vec<i32> = (1..=24).collect();
    let fx = seed_import_fixture(
        "tvdbtagpack",
        "[Group] Show Title S02 (BD 1080p)",
        &episodes,
        true,
        &files,
    )
    .await;
    make_later_cour(&fx, 24, 24, Some(2)).await;
    write_tagged_sources(&fx, &names);
    write_library_episode(&fx, 1);

    post_processing::run_once(&fx.state).await;

    assert_eq!(episode_body(&fx, 1), "tvdb S02E25");
    assert_eq!(episode_body(&fx, 24), "tvdb S02E48");
    assert_eq!(landed(&fx).len(), 24);
    assert!(
        !library_bodies(&fx)
            .iter()
            .any(|body| body == "tvdb S02E01" || body == "tvdb S02E24"),
        "a first-cour episode was filed in the second cour"
    );
}

/// The second cour's own pack (13 episodes after 12, TVDB season 1,
/// `S01E13` to `S01E25`) with the library holding episode 13: every file
/// lands as its own episode, and episode 13 gets `S01E25`, not `S01E13`.
#[tokio::test]
async fn a_tagged_pack_of_the_second_cour_alone_lands_whole() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let names = tagged(1, 13..=25);
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let episodes: Vec<i32> = (1..=13).collect();
    let fx = seed_import_fixture(
        "tvdbtagcour",
        "[Group] Show Title Part 2 (BD 1080p)",
        &episodes,
        true,
        &files,
    )
    .await;
    make_later_cour(&fx, 13, 12, Some(1)).await;
    write_tagged_sources(&fx, &names);
    write_library_episode(&fx, 13);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(episode_body(&fx, 1), "tvdb S01E13");
    assert_eq!(episode_body(&fx, 13), "tvdb S01E25");
    assert_eq!(landed(&fx).len(), 13);
}

/// The weekly release of the second cour's second episode, tagged the
/// TVDB way, lands as episode 2.
#[tokio::test]
async fn a_tagged_weekly_release_of_the_second_cour_is_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[Group] Show Title - S02E26 (1080p).mkv"];
    let fx = seed_import_fixture(
        "tvdbtagweekly",
        "[Group] Show Title - S02E26 (1080p)",
        &[2],
        false,
        &files,
    )
    .await;
    make_later_cour(&fx, 24, 24, Some(2)).await;
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E02.mkv".to_string()]);
}

/// A lone file of the first cour (`S01E05` for a cour that starts at
/// `S01E13`) grabbed for episode 5 is not filed as episode 5.
#[tokio::test]
async fn a_tagged_file_of_the_earlier_cour_is_never_filed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[Group] Show Title - S01E05 (1080p).mkv"];
    let fx = seed_import_fixture(
        "tvdbtagearlier",
        "[Group] Show Title - S01E05 (1080p)",
        &[5],
        false,
        &files,
    )
    .await;
    make_later_cour(&fx, 13, 12, Some(1)).await;
    write_sources(&fx, &files);
    let episode_5 = write_library_episode(&fx, 5);

    post_processing::run_once(&fx.state).await;

    assert_ne!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(std::fs::read_to_string(episode_5).unwrap(), OLD_BODY);
}

/// Where the mappings never placed the entry (no season stored), a tag
/// counts within its season as before: a sequel's `S02E05` is its
/// episode 5.
#[tokio::test]
async fn a_tag_counts_within_its_season_when_no_season_is_stored() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[Group] Show Title - S02E05 (1080p).mkv"];
    let fx = seed_import_fixture(
        "tvdbtagnone",
        "[Group] Show Title - S02E05 (1080p)",
        &[5],
        false,
        &files,
    )
    .await;
    make_later_cour(&fx, 24, 24, None).await;
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
}
