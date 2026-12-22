//! A later cour AniList lists as its own entry while TVDB numbers it on
//! inside an earlier entry's season (`Numbering::tag_season` stored for a
//! rule's offset, or beside it): the import reads that season's tags
//! counting on.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, landed, library_bodies, write_library_episode};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::services::{anibridge, cour_tags, metadata_sync, post_processing};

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

/// The fixture's series as the Thousand-Year Blood War cour `id`
/// (`cour_tags::fixtures`), TVDB season 17 to the web rips' season 1.
async fn make_tybw_cour(fx: &ImportFixture, id: i64) {
    cour_tags::fixtures::make_series(&fx.db, fx.series_id, id).await;
    cour_tags::fixtures::seed_franchise(&fx.db).await;
}

/// The import with AniList at a dead address: auto-expand asks for the
/// details of the cours beside a pack's.
async fn import_offline(fx: &ImportFixture) {
    unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9") };
    post_processing::run_once(&fx.state).await;
    unsafe { std::env::remove_var("RYOKAN_ANILIST_API_BASE") };
}

fn bodies_at_import(fx: &ImportFixture) -> Vec<String> {
    let mut bodies = library_bodies(fx);
    bodies.sort();
    bodies
}

/// A Crunchyroll rip of The Calamity's episode 2, tagged `S01E42` where
/// TVDB has `S17E42`, grabbed for episode 2.
#[tokio::test]
async fn a_weekly_release_with_another_season_number_than_tvdbs_is_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let files = [
        "BLEACH.Thousand.Year.Blood.War.S01E42.SON.OF.DARKNESS.REPACK.1080p.CR.WEB-DL.AAC2.0.H.264-VARYG.mkv",
    ];
    let fx = seed_import_fixture(
        "tybwweekly",
        "BLEACH Thousand Year Blood War S01E42 SON OF DARKNESS REPACK 1080p CR WEB-DL AAC2.0 H.264-VARYG",
        &[2],
        false,
        &files,
    )
    .await;
    make_tybw_cour(&fx, cour_tags::fixtures::CALAMITY).await;
    write_sources(&fx, &files);

    import_offline(&fx).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let landed = landed(&fx);
    assert_eq!(landed.len(), 1);
    assert!(landed[0].contains("S01E02"), "{landed:?}");
}

/// The four cours as one season 1 (`S01E01` to `S01E40`), grabbed for the
/// third: it gets its own fourteen, and the earlier cours' files stay in
/// the download instead of replacing what the library has.
#[tokio::test]
async fn a_whole_season_with_another_number_gives_a_later_cour_its_own_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names: Vec<String> = (1..=40)
        .map(|n| format!("[Group] BLEACH Thousand-Year Blood War - S01E{n:02} (BD 1080p).mkv"))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let fx = seed_import_fixture(
        "tybwseason",
        "[Group] BLEACH Thousand-Year Blood War S01 (BD 1080p)",
        &(1..=14).collect::<Vec<_>>(),
        true,
        &files,
    )
    .await;
    make_tybw_cour(&fx, cour_tags::fixtures::CONFLICT).await;
    write_tagged_sources(&fx, &names);

    import_offline(&fx).await;

    assert_eq!(
        bodies_at_import(&fx),
        (27..=40)
            .map(|n| format!("tvdb S01E{n:02}"))
            .collect::<Vec<_>>()
    );
    let landed = landed(&fx);
    assert!(landed[0].contains("S01E01"), "{landed:?}");
    assert!(landed[13].contains("S01E14"), "{landed:?}");
}

/// The 2004 series' first season, picked for a cour TVDB files under the
/// same show: none of it is the cour's, and none of it lands.
#[tokio::test]
async fn an_earlier_seasons_pack_never_replaces_a_later_cours_files() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names: Vec<String> = (1..=20)
        .map(|n| format!("[Group] Bleach - S01E{n:02} (DVD 480p).mkv"))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let fx = seed_import_fixture(
        "tybwwrongshow",
        "[Group] Bleach S01 (DVD 480p)",
        &(1..=13).collect::<Vec<_>>(),
        true,
        &files,
    )
    .await;
    make_tybw_cour(&fx, cour_tags::fixtures::SEPARATION).await;
    write_tagged_sources(&fx, &names);
    let episode_1 = write_library_episode(&fx, 1);

    import_offline(&fx).await;

    assert_ne!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(std::fs::read_to_string(episode_1).unwrap(), OLD_BODY);
    assert_eq!(landed(&fx).len(), 1);
}

const REZERO_S2_PART_2: i64 = 119661;

/// The fixture's series as Re:Zero 2nd Season Part 2, the cours beside it
/// one relation away: 38 episodes come before it in the show and 13 in
/// TVDB's season 2.
async fn make_rezero_part_2(fx: &ImportFixture) {
    const ROMAJI: &str = "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2";
    const ENGLISH: &str = "Re:ZERO -Starting Life in Another World- Season 2 Part 2";
    sqlx::query(
        "UPDATE series SET anilist_id = ?, title_romaji = ?, title_english = ?, format = 'TV', \
         status = 'FINISHED', episodes = 12, cumulative_prior_episodes = 38, \
         cumulative_offset_source = 'rule' WHERE id = ?",
    )
    .bind(REZERO_S2_PART_2)
    .bind(ROMAJI)
    .bind(ENGLISH)
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    let mut detail = cour_tags::fixtures::detail(cour_tags::fixtures::SEPARATION);
    detail.id = REZERO_S2_PART_2;
    detail.title_romaji = ROMAJI.to_string();
    detail.title_english = ENGLISH.to_string();
    detail.episodes = Some(12);
    let beside = [
        (
            108632,
            "Re:ZERO -Starting Life in Another World- Season 2",
            13,
        ),
        (
            163134,
            "Re:ZERO -Starting Life in Another World- Season 3",
            16,
        ),
    ];
    for (relation, (id, english, episodes)) in detail.relations.iter_mut().zip(beside) {
        relation.id = id;
        relation.title_romaji = english.to_string();
        relation.title_english = english.to_string();
        relation.episodes = Some(episodes);
    }
    crate::models::metadata_cache::upsert(&fx.db, fx.series_id, REZERO_S2_PART_2, None, &detail)
        .await
        .unwrap();
    anibridge::seed_tvdb_placements_for_tests(&[(REZERO_S2_PART_2, 305089, 2, Some(13))]).await;
    assert_eq!(metadata_sync::apply_tag_seasons(&fx.db).await, 1);
}

/// TVDB's whole season 2 grabbed for its second cour: `S02E14` to `S02E25`
/// are its twelve episodes. The first cour's stay in the download, and
/// none is taken for the season after.
#[tokio::test]
async fn a_season_pack_counts_from_the_seasons_start_not_the_shows() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names: Vec<String> = (1..=25)
        .map(|n| {
            format!(
                "Re.Zero.Starting.Life.in.Another.World.S02E{n:02}.1080p.BluRay.Remux.AVC.FLAC.2.0-Flugel.mkv"
            )
        })
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let fx = seed_import_fixture(
        "rezeropack",
        "[Flugel] Re:ZERO Starting Life in Another World S02 (BD Remux 1080p AVC FLAC) [Multi Audio] | Re Zero kara Hajimeru Isekai Seikatsu",
        &(1..=12).collect::<Vec<_>>(),
        true,
        &files,
    )
    .await;
    make_rezero_part_2(&fx).await;
    write_tagged_sources(&fx, &names);
    let old = write_library_episode(&fx, 1);
    let named = old.with_file_name("Re Zero 2nd Season Part 2 - S01E01.mkv");
    std::fs::rename(&old, named).unwrap();

    import_offline(&fx).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let landed = landed(&fx);
    assert_eq!(landed.len(), 12, "{landed:?}");
    for (at, (name, body)) in landed.iter().zip(library_bodies(&fx)).enumerate() {
        assert!(name.contains(&format!("S01E{:02}", at + 1)), "{landed:?}");
        assert!(
            body.contains(&format!("S02E{:02}", at + 14)),
            "{name}: {body}"
        );
    }
    let series: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&fx.db)
        .await
        .unwrap();
    assert_eq!(series, 1, "the pack holds nothing of another season");
}

/// The same episode under both of its numbers: the tag counts from the
/// start of TVDB's season, the bare number from the start of the show.
#[tokio::test]
async fn a_weekly_release_is_the_same_episode_by_tag_and_by_number() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    for title in [
        "[EMBER] Re:Zero kara Hajimeru Isekai Seikatsu S02E15 [Episode-40] [1080p] [HEVC WEBRip] (Re:Zero - Starting Life in Another World)",
        "[SubsPlease] Re Zero kara Hajimeru Isekai Seikatsu - 40 (1080p) [46BA828B]",
    ] {
        let file = format!("{title}.mkv");
        let files = [file.as_str()];
        let fx = seed_import_fixture("rezeroweekly", title, &[2], false, &files).await;
        make_rezero_part_2(&fx).await;
        write_sources(&fx, &files);

        import_offline(&fx).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        let landed = landed(&fx);
        assert_eq!(landed.len(), 1, "{title}");
        assert!(landed[0].contains("S01E02"), "{title}: {landed:?}");
    }
}

/// A cour with no TV season on record before it (a web series, offset 0)
/// that TVDB numbers on inside season 1: `S01E14` is its episode 1.
#[tokio::test]
async fn a_cour_with_no_offset_still_reads_its_tvdb_tags() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names = tagged(1, 1..=25);
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let fx = seed_import_fixture(
        "onapack",
        "[Group] Show Title S01 (BD 1080p)",
        &(1..=12).collect::<Vec<_>>(),
        true,
        &files,
    )
    .await;
    make_later_cour(&fx, 12, 0, None).await;
    sqlx::query(
        "UPDATE series SET format = 'ONA', anilist_id = 210032, \
         cumulative_offset_source = 'walk' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    anibridge::seed_tvdb_placements_for_tests(&[(210032, 467753, 1, Some(13))]).await;
    assert_eq!(metadata_sync::apply_tag_seasons(&fx.db).await, 1);
    write_tagged_sources(&fx, &names);
    write_library_episode(&fx, 1);

    import_offline(&fx).await;

    assert_eq!(landed(&fx).len(), 12);
    assert_eq!(episode_body(&fx, 1), "tvdb S01E14");
    assert_eq!(episode_body(&fx, 12), "tvdb S01E25");
}
