//! A later cour AniList lists as its own entry while TVDB numbers it on
//! inside an earlier entry's season (`Numbering::tag_season` stored for a
//! rule's offset, or beside it): the import reads that season's tags
//! counting on.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, ScriptedClient, landed, library_bodies, seeding, write_library_episode,
};
use super::run_once::{
    ImportFixture, install_pool, seed_import_fixture, state_and_reason, write_sources,
};
use crate::services::download_client::DownloadClient;
use crate::services::library_link::{self, LibraryLinkOutcome};
use crate::services::{anibridge, cour_tags, library_add, metadata_sync, post_processing};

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

/// [`write_library_episode`] under a name that says which entry it is of: a
/// file whose name says nothing of the series is not replaced.
fn write_named_episode(fx: &ImportFixture, name: &str, episode: i32) {
    let old = write_library_episode(fx, episode);
    let named = old.with_file_name(format!("{name} - S01E{episode:02}.mkv"));
    std::fs::rename(&old, named).unwrap();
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

/// The import with every metadata provider at a dead address: auto-expand
/// asks for the details of the cours beside a pack's. The addresses stay
/// dead, because a background refresh can outlive the import.
async fn import_offline(fx: &ImportFixture) {
    for provider in [
        "RYOKAN_ANILIST_API_BASE",
        "JIKAN_API_BASE",
        "RYOKAN_KITSU_API_BASE",
    ] {
        unsafe { std::env::set_var(provider, "http://127.0.0.1:9") };
    }
    post_processing::run_once(&fx.state).await;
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

/// An entry as the caches hold it after an add: `(AniList id, romaji,
/// English, episodes, year, TVDB season, episodes before it there)`.
type Entry = (i64, &'static str, &'static str, i32, i32, i32, i32);

/// Re:Zero, its second season's second cour third.
const REZERO: [Entry; 4] = [
    (
        21355,
        "Re:Zero kara Hajimeru Isekai Seikatsu",
        "Re:ZERO -Starting Life in Another World-",
        25,
        2016,
        1,
        0,
    ),
    (
        108632,
        "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
        "Re:ZERO -Starting Life in Another World- Season 2",
        13,
        2020,
        2,
        0,
    ),
    (
        119661,
        "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2",
        "Re:ZERO -Starting Life in Another World- Season 2 Part 2",
        12,
        2021,
        2,
        13,
    ),
    (
        163134,
        "Re:Zero kara Hajimeru Isekai Seikatsu 3rd Season",
        "Re:ZERO -Starting Life in Another World- Season 3",
        16,
        2024,
        3,
        0,
    ),
];

/// Mushoku Tensei, its second season's second cour third. AniList counts
/// that season's episode 0, which TVDB keeps with the specials.
const MUSHOKU: [Entry; 4] = [
    (
        127720,
        "Mushoku Tensei: Isekai Ittara Honki Dasu Part 2",
        "Mushoku Tensei: Jobless Reincarnation Cour 2",
        12,
        2021,
        1,
        11,
    ),
    (
        146065,
        "Mushoku Tensei II: Isekai Ittara Honki Dasu",
        "Mushoku Tensei: Jobless Reincarnation Season 2",
        13,
        2023,
        2,
        -1,
    ),
    (
        166873,
        "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
        "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
        12,
        2024,
        2,
        12,
    ),
    (
        178789,
        "Mushoku Tensei III: Isekai Ittara Honki Dasu",
        "Mushoku Tensei: Jobless Reincarnation Season 3",
        14,
        2026,
        3,
        0,
    ),
];

/// JoJo's first season and its sixth part, whose second entry is longer than
/// its first: `S01E13` is that one's episode 1 or its 13. The seasons
/// between are left out.
const JOJO: [Entry; 4] = [
    (
        14719,
        "JoJo no Kimyou na Bouken (TV)",
        "JoJo's Bizarre Adventure (TV)",
        26,
        2012,
        1,
        0,
    ),
    (
        131942,
        "JoJo no Kimyou na Bouken: Stone Ocean",
        "JoJo's Bizarre Adventure: STONE OCEAN",
        12,
        2021,
        5,
        0,
    ),
    (
        146722,
        "JoJo no Kimyou na Bouken: Stone Ocean Part 2",
        "JoJo's Bizarre Adventure: STONE OCEAN Part 2",
        26,
        2022,
        5,
        12,
    ),
    (
        190327,
        "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
        "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
        1,
        2026,
        6,
        0,
    ),
];

/// The fixture's series as Re:Zero 2nd Season Part 2: 38 episodes come
/// before it in the show and 13 in TVDB's season 2.
async fn make_rezero_part_2(fx: &ImportFixture) {
    make_third_entry(fx, &REZERO, 38).await;
}

/// The fixture's series as the third of `entries`, with `offset` episodes
/// before it in the show, and the whole franchise cached.
async fn make_third_entry(fx: &ImportFixture, entries: &[Entry; 4], offset: i32) {
    cache_third_entry(fx, entries, Some(offset)).await;
    assert_eq!(metadata_sync::apply_tag_seasons(&fx.db).await, 1);
}

/// The same for a third entry TVDB has among the specials: it has no season
/// to start part-way into, and nothing counts the episodes before it.
async fn make_an_entry_with_no_season(fx: &ImportFixture, entries: &[Entry; 4]) {
    cache_third_entry(fx, entries, None).await;
    assert_eq!(metadata_sync::apply_tag_seasons(&fx.db).await, 0);
}

async fn cache_third_entry(fx: &ImportFixture, entries: &[Entry; 4], offset: Option<i32>) {
    for pair in entries.windows(2) {
        for (from, to, relation) in [
            (&pair[0], &pair[1], "SEQUEL"),
            (&pair[1], &pair[0], "PREQUEL"),
        ] {
            sqlx::query(
                "INSERT INTO provider_relations_cache \
                 (provider_id, related_provider_id, title_romaji, title_english, format, \
                  status, episodes, relation_type, season_year, media_type) \
                 VALUES (?, ?, ?, ?, 'TV', 'FINISHED', ?, ?, ?, 'ANIME')",
            )
            .bind(from.0)
            .bind(to.0)
            .bind(to.1)
            .bind(to.2)
            .bind(to.3)
            .bind(relation)
            .bind(to.4)
            .execute(&fx.db)
            .await
            .unwrap();
        }
    }
    let (id, romaji, english, episodes, ..) = entries[2];
    sqlx::query(
        "UPDATE series SET anilist_id = ?, title_romaji = ?, title_english = ?, format = 'TV', \
         status = 'FINISHED', episodes = ?, cumulative_prior_episodes = ?, \
         cumulative_offset_source = ? WHERE id = ?",
    )
    .bind(id)
    .bind(romaji)
    .bind(english)
    .bind(episodes)
    .bind(offset.unwrap_or(0))
    .bind(offset.map_or("", |_| "rule"))
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    let mut detail = cour_tags::fixtures::detail(cour_tags::fixtures::SEPARATION);
    detail.id = id;
    detail.title_romaji = romaji.to_string();
    detail.title_english = english.to_string();
    detail.episodes = Some(episodes);
    for (relation, beside) in detail.relations.iter_mut().zip([&entries[1], &entries[3]]) {
        relation.id = beside.0;
        relation.title_romaji = beside.1.to_string();
        relation.title_english = beside.2.to_string();
        relation.episodes = Some(beside.3);
        relation.season_year = Some(beside.4);
    }
    crate::models::metadata_cache::upsert(&fx.db, fx.series_id, id, None, &detail)
        .await
        .unwrap();
    // Any one id will do for the show on TVDB.
    let placements = entries.map(|(id, .., season, before)| (id, 900, season, Some(before)));
    anibridge::seed_tvdb_placements_for_tests(&placements).await;
}

/// `title` grabbed for episode `claimed` of Stone Ocean Part 2 and imported,
/// with Stone Ocean in the library too and episodes `claimed` and 13 of Part
/// 2 there already. What the Search page links the title to, the grab's
/// state, and the library files that are now the download's.
async fn import_stone_ocean(
    title: &str,
    claimed: i32,
) -> (Option<(i64, Vec<i32>)>, String, Vec<String>) {
    let file = format!("{title}.mkv");
    let files = [file.as_str()];
    let fx = seed_import_fixture("stoneocean", title, &[claimed], false, &files).await;
    make_third_entry(&fx, &JOJO, 12).await;
    let (id, romaji, english, episodes, ..) = JOJO[1];
    let first = crate::test_support::seed_series(&fx.db, id, english).await;
    sqlx::query("UPDATE series SET title_romaji = ?, format = 'TV', episodes = ? WHERE id = ?")
        .bind(romaji)
        .bind(episodes)
        .bind(first)
        .execute(&fx.db)
        .await
        .unwrap();
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(&file), "the download").unwrap();
    for episode in std::collections::BTreeSet::from([claimed, 13]) {
        write_named_episode(&fx, "Stone Ocean Part 2", episode);
    }

    import_offline(&fx).await;

    let linked = match library_link::resolve_or_add_series_for_grab(
        &fx.state,
        title,
        false,
        library_link::ReleaseFiles::Listed(Vec::new()),
    )
    .await
    {
        LibraryLinkOutcome::LinkedExisting {
            series,
            episode_numbers,
        } => Some((series.anilist_id, episode_numbers)),
        _ => None,
    };
    let bodies = landed(&fx).into_iter().zip(library_bodies(&fx));
    let new = bodies
        .filter(|(_, body)| body == "the download")
        .map(|(name, _)| name)
        .collect();
    (linked, state_and_reason(&fx.db, fx.grab_id).await.0, new)
}

/// What the Search page links to Part 2 the import files there, also under
/// a number Part 2 has itself.
#[tokio::test]
async fn a_number_the_later_cour_has_too_is_the_episode_it_was_grabbed_for() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    for (number, own) in [(13, 1), (26, 14), (38, 26)] {
        let title = format!("[Group] JoJo's Bizarre Adventure STONE OCEAN S01E{number} (1080p)");
        let (linked, state, new) = import_stone_ocean(&title, own).await;
        assert_eq!(linked, Some((146722, vec![own])), "{title}");
        assert_eq!(state, "imported", "{title}");
        assert_eq!(new.len(), 1, "{title}: {new:?}");
        assert!(
            new[0].contains(&format!("S01E{own:02}")),
            "{title}: {new:?}"
        );
    }
}

/// The show's first season has an episode 13 as well, and a release that
/// says the part can count within it. Neither is filed as the episode it
/// was picked for, or in the place of any other.
#[tokio::test]
async fn a_number_under_another_name_is_not_taken_for_the_grabs_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    for title in [
        "[Group] JoJo's Bizarre Adventure S01E13 (1080p)",
        "[Group] JoJo's Bizarre Adventure STONE OCEAN Part 2 S01E13 (1080p)",
    ] {
        let (_, state, new) = import_stone_ocean(title, 1).await;
        assert_eq!((state.as_str(), new), ("pending", Vec::new()), "{title}");
    }
    // Picked for the number it has.
    let title = "[Group] JoJo's Bizarre Adventure STONE OCEAN S01E13 (1080p)";
    let (_, state, new) = import_stone_ocean(title, 13).await;
    assert_eq!(state, "imported");
    assert!(new[0].contains("S01E13"), "{new:?}");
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
    write_named_episode(&fx, "Re Zero 2nd Season Part 2", 1);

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

const EMBER_TITLE: &str = "[EMBER] Re:Zero kara Hajimeru Isekai Seikatsu S02E15 [Episode-40] [1080p] [HEVC WEBRip] (Re:Zero - Starting Life in Another World)";

/// The files of a weekly grabbed under `title` for `claimed`, imported for
/// Re:Zero 2nd Season Part 2 with its episodes 2 and 5 in the library:
/// what those two and the rest of the folder hold afterwards.
async fn import_rezero_weekly(title: &str, claimed: &[i32], file: &str) -> Vec<String> {
    let files = [file];
    let fx = seed_import_fixture("rezeromarked", title, claimed, false, &files).await;
    make_rezero_part_2(&fx).await;
    write_library_episode(&fx, 5);
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(file), "the download").unwrap();

    import_offline(&fx).await;

    landed(&fx)
        .into_iter()
        .zip(library_bodies(&fx))
        .filter(|(_, body)| body != OLD_BODY)
        .map(|(name, _)| name)
        .collect()
}

/// EMBER titles the release `S02E15` and names its file `S2 - 15`. The
/// season, the number and the grab all say Part 2's episode 2.
#[tokio::test]
async fn a_weekly_whose_file_marks_the_season_its_title_tags_is_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let file = "[EMBER] Re Zero kara Hajimeru Isekai Seikatsu S2 - 15.mkv";
    // The second as a grab with no episode list: the title says it.
    for claimed in [&[2][..], &[]] {
        let landed = import_rezero_weekly(EMBER_TITLE, claimed, file).await;
        assert_eq!(landed.len(), 1, "{claimed:?}: {landed:?}");
        assert!(landed[0].contains("S01E02"), "{claimed:?}: {landed:?}");
    }
    // The title spelled as the file, recorded under its own number.
    let title = "[Group] Re Zero kara Hajimeru Isekai Seikatsu S2 - 15 (1080p)";
    let landed = import_rezero_weekly(title, &[15], file).await;
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains("S01E02"), "{landed:?}");
}

/// EMBER's weekly was grabbed and downloaded before the metadata of Part 2,
/// just added, was in. It stays in the download until then, and is filed as
/// episode 2, not as the 15 in its name.
#[tokio::test]
async fn a_download_waits_for_the_metadata_of_a_series_just_added() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let files = ["[EMBER] Re Zero kara Hajimeru Isekai Seikatsu S2 - 15.mkv"];
    let fx = seed_import_fixture("rezeroearly", EMBER_TITLE, &[], false, &files).await;
    write_sources(&fx, &files);
    let fetching = library_add::begin_fetch(&fx.db, fx.series_id);

    import_offline(&fx).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert!(landed(&fx).is_empty());
    let clock = crate::models::grabbed_torrents::completed_seen_at(&fx.db, fx.grab_id).await;
    assert_eq!(clock, None, "the wait is no stall");

    make_rezero_part_2(&fx).await;
    fetching.done().await;
    import_offline(&fx).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let landed = landed(&fx);
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains("S01E02"), "{landed:?}");
}

/// The same file for a grab of another episode, or with another season's
/// marker, is none of the grab's.
#[tokio::test]
async fn a_marked_file_that_disagrees_with_the_grab_is_not_filed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let show = "[Group] Re Zero kara Hajimeru Isekai Seikatsu";
    let title = format!("{show} S02E15 (1080p)");
    for (claimed, file) in [
        (3, format!("{show} S2 - 15.mkv")),
        (5, format!("{show} S2 - 15.mkv")),
        (2, format!("{show} S1 - 15.mkv")),
        (2, format!("{show} S3 - 15.mkv")),
        (2, format!("{show} - 15.mkv")),
    ] {
        let landed = import_rezero_weekly(&title, &[claimed], &file).await;
        assert!(landed.is_empty(), "{claimed} {file}: {landed:?}");
    }
}

/// A group that counts the cour itself from 1 under the season's marker
/// means the number as it stands.
#[tokio::test]
async fn a_marked_number_of_the_cours_own_stays_its_own() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let title = "[Group] Re Zero kara Hajimeru Isekai Seikatsu S2 - 04 (1080p)";
    let landed = import_rezero_weekly(title, &[4], &format!("{title}.mkv")).await;
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains("S01E04"), "{landed:?}");
}

/// Season 2 with a marker for a tag (`S2 - 01` to `S2 - 25`), whole and as
/// the second cour alone: Part 2 gets `S2 - 14` to `S2 - 25` and nothing of
/// Part 1, and Season 3 is not added for them.
#[tokio::test]
async fn a_marked_season_pack_gives_the_second_cour_its_own_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    for numbers in [1..=25, 14..=25] {
        let names: Vec<String> = numbers
            .clone()
            .map(|n| format!("[Group] Re Zero kara Hajimeru Isekai Seikatsu S2 - {n:02}.mkv"))
            .collect();
        let files: Vec<&str> = names.iter().map(String::as_str).collect();
        let fx = seed_import_fixture(
            "rezeromarkedpack",
            "[Group] Re Zero kara Hajimeru Isekai Seikatsu Season 2 (1080p) [Batch]",
            &(1..=12).collect::<Vec<_>>(),
            true,
            &files,
        )
        .await;
        make_rezero_part_2(&fx).await;
        std::fs::create_dir_all(&fx.source_dir).unwrap();
        for name in &names {
            std::fs::write(fx.source_dir.join(name), name).unwrap();
        }
        write_named_episode(&fx, "Re Zero 2nd Season Part 2", 1);

        import_offline(&fx).await;

        let landed = landed(&fx);
        assert_eq!(landed.len(), 12, "{numbers:?}: {landed:?}");
        for (at, (name, body)) in landed.iter().zip(library_bodies(&fx)).enumerate() {
            assert!(name.contains(&format!("S01E{:02}", at + 1)), "{landed:?}");
            assert!(
                body.contains(&format!("S2 - {:02}", at + 14)),
                "{name}: {body}"
            );
        }
        let series: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
            .fetch_one(&fx.db)
            .await
            .unwrap();
        assert_eq!(series, 1, "{numbers:?}");
    }
}

/// The checksums SubsPlease's season 2 pack names its 24 files with.
const MUSHOKU_SUMS: [&str; 24] = [
    "7C54BA2D", "576FBC7E", "680BC23F", "75A7B24B", "772B3305", "029F278C", "277790BF", "BE7B7603",
    "454DB706", "C546319C", "7CCCD375", "8ABA0304", "BC75BD85", "C3875616", "51612F15", "B6A692C1",
    "45505CE3", "A35078BA", "F12D6A91", "D3A5B4AA", "B2823029", "F41EE5F0", "3CA40D33", "285BB84A",
];

/// SubsPlease's pack of both cours of Mushoku Tensei II, for Part 2 with its
/// 12 episodes in the library: 12 come before it in the season as in the
/// show, so `S2 - 01` to `S2 - 12` read as its own numbers as well. They are
/// Part 1's and replace nothing, and Season 3 is not added for the rest.
#[tokio::test]
async fn a_marked_season_pack_never_replaces_the_second_cours_files_with_the_first() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names: Vec<String> = (1..)
        .zip(MUSHOKU_SUMS)
        .map(|(n, sum)| format!("[SubsPlease] Mushoku Tensei S2 - {n:02}v2 (480p) [{sum}].mkv"))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let fx = seed_import_fixture(
        "mushokupack",
        "[SubsPlease] Mushoku Tensei S2 (01-24) (480p) [Batch]",
        &(1..=12).collect::<Vec<_>>(),
        true,
        &files,
    )
    .await;
    make_third_entry(&fx, &MUSHOKU, 12).await;
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    for name in &names {
        std::fs::write(fx.source_dir.join(name), name).unwrap();
    }
    for episode in 1..=12 {
        write_named_episode(
            &fx,
            "Mushoku Tensei II_ Isekai Ittara Honki Dasu Part 2",
            episode,
        );
    }

    import_offline(&fx).await;

    // Part 2's own files may take their places. Which ones do is up to
    // whether the names can be told from Part 1's.
    let landed = landed(&fx);
    assert_eq!(landed.len(), 12, "{landed:?}");
    for (at, (name, body)) in landed.iter().zip(library_bodies(&fx)).enumerate() {
        assert!(
            body == OLD_BODY || body == names[at + 12],
            "{name} holds {body}"
        );
    }
    let series: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&fx.db)
        .await
        .unwrap();
    assert_eq!(series, 1);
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

/// The fixture's series as the show `id` that AniList keeps as one entry
/// over several TVDB seasons. `before` is the number of episodes of the
/// shows before it, `None` until a refresh has worked it out.
async fn make_one_entry_show(
    fx: &ImportFixture,
    id: i64,
    title: &str,
    episodes: Option<i32>,
    before: Option<i32>,
) {
    cour_tags::fixtures::make_one_entry_show(&fx.db, fx.series_id, id, title, episodes).await;
    if let Some(before) = before {
        sqlx::query(
            "UPDATE series SET cumulative_offset_known = 1, cumulative_prior_episodes = ?, \
             cumulative_offset_source = 'walk' WHERE id = ?",
        )
        .bind(before)
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    }
}

/// TVDB's `S23E01` is One Piece's episode 1156, and nothing the library
/// holds as episode 1. The same before the refresh after an add.
#[tokio::test]
async fn a_later_seasons_tag_of_one_entry_lands_as_the_entrys_own_episode() {
    use cour_tags::fixtures::{DRAGON_BALL, NARUTO, ONE_PIECE, SHIPPUDEN};
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    for (id, name, episodes, before, release, tagged, own) in [
        (
            ONE_PIECE,
            "ONE PIECE",
            None,
            Some(0),
            "[AnoZu] One Piece S23E01 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264",
            1,
            1156,
        ),
        (
            ONE_PIECE,
            "ONE PIECE",
            None,
            None,
            "[AnoZu] One Piece S23E01 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264",
            1,
            1156,
        ),
        (
            DRAGON_BALL,
            "Dragon Ball",
            Some(153),
            Some(0),
            "Dragon Ball (1986) - S03E01 - The Roaming Lake [DVD-480p][Opus 1.0][AV1]-BlackRabbit",
            1,
            29,
        ),
        (
            NARUTO,
            "Naruto",
            Some(220),
            Some(0),
            "Naruto (2002) - S04E01 - For a Friend [DVD-480p][Opus 2.0][AV1]-BlackRabbit",
            1,
            132,
        ),
        (
            SHIPPUDEN,
            "Naruto: Shippuden",
            Some(500),
            Some(220),
            "[Group] Naruto Shippuden - S02E05 (480p)",
            5,
            37,
        ),
    ] {
        let file = format!("{release}.mkv");
        let files = [file.as_str()];
        let fx = seed_import_fixture("oneentry", release, &[own], false, &files).await;
        make_one_entry_show(&fx, id, name, episodes, before).await;
        write_sources(&fx, &files);
        let same_number = write_library_episode(&fx, tagged);

        import_offline(&fx).await;

        assert_eq!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            "imported",
            "{release}"
        );
        assert_eq!(std::fs::read_to_string(same_number).unwrap(), OLD_BODY);
        let landed = landed(&fx);
        assert_eq!(landed.len(), 2, "{landed:?}");
        assert!(
            landed
                .iter()
                .any(|name| name.contains(&format!("S01E{own:02}"))),
            "{landed:?}"
        );
    }
}

/// The whole of TVDB's season 2: its twenty-one episodes are the entry's 33
/// to 53, and the first season the library holds stays.
#[tokio::test]
async fn a_later_seasons_pack_of_one_entry_lands_past_the_first_season() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    for before in [0, 220] {
        let names = tagged(2, 1..=21);
        let files: Vec<&str> = names.iter().map(String::as_str).collect();
        let title = "[Group] Show Title S02 (BD 1080p)";
        let fx = seed_import_fixture("oneentrypack", title, &[], true, &files).await;
        let id = cour_tags::fixtures::SHIPPUDEN;
        make_one_entry_show(&fx, id, "Show Title", Some(500), Some(before)).await;
        write_tagged_sources(&fx, &names);
        let episode_1 = write_library_episode(&fx, 1);

        import_offline(&fx).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(std::fs::read_to_string(episode_1).unwrap(), OLD_BODY);
        assert_eq!(landed(&fx).len(), 22);
        assert_eq!(episode_body(&fx, 33), "tvdb S02E01");
        assert_eq!(episode_body(&fx, 53), "tvdb S02E21");
    }
}

/// Tags that say no one episode of the entry are left in the download, as
/// a first season's import leaves any later season's.
#[tokio::test]
async fn a_later_seasons_tag_nothing_places_is_not_filed() {
    use cour_tags::fixtures::{HUNTER_2011, ONE_PIECE};
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    for (id, name, release, claimed) in [
        // Picked by hand for the first season's episode.
        (
            ONE_PIECE,
            "ONE PIECE",
            "[Group] One Piece - S23E05 (1080p)",
            5,
        ),
        // Episode 63 or 121.
        (
            HUNTER_2011,
            "Hunter x Hunter (2011)",
            "[Group] Hunter x Hunter (2011) - S02E63 (1080p)",
            63,
        ),
    ] {
        let file = format!("{release}.mkv");
        let files = [file.as_str()];
        let fx = seed_import_fixture("oneentryunclear", release, &[claimed], false, &files).await;
        make_one_entry_show(&fx, id, name, None, Some(0)).await;
        write_sources(&fx, &files);

        import_offline(&fx).await;

        assert_ne!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            "imported",
            "{release}"
        );
        assert_eq!(landed(&fx), Vec::<String>::new(), "{release}");
    }
}

const REZERO_PACK: &str = "[Group] Re Zero S1+S2+OVAs+Movies [BD][1080p]";

/// Both seasons in folders of their own, as `Season 2/ReZERO - S02E14`.
fn rezero_seasons() -> Vec<String> {
    [1, 2]
        .into_iter()
        .flat_map(|season| {
            (1..=25).map(move |n| format!("Season {season}/ReZERO - S{season:02}E{n:02}.mkv"))
        })
        .collect()
}

/// Each source holds its own name.
fn write_sources_in_folders(fx: &ImportFixture, files: &[&str]) {
    for file in files {
        let path = fx.source_dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, file).unwrap();
    }
}

/// One pass that reaches no metadata provider, now or in a task it leaves.
async fn import_with_no_provider(fx: &ImportFixture) {
    for provider in [
        "RYOKAN_ANILIST_API_BASE",
        "JIKAN_API_BASE",
        "RYOKAN_KITSU_API_BASE",
    ] {
        unsafe { std::env::set_var(provider, "http://127.0.0.1:9") };
    }
    post_processing::run_once(&fx.state).await;
}

/// Two whole seasons grabbed for the second one's second part: it gets its
/// twelve episodes, and the first season's `S01E01` to `S01E25` are neither
/// filed over them nor taken for the season after.
#[tokio::test]
async fn a_pack_of_two_seasons_gives_a_later_part_its_own_episodes_only() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names = rezero_seasons();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let episodes: Vec<i32> = (1..=12).collect();
    let fx = seed_import_fixture("twoseasons", REZERO_PACK, &episodes, true, &files).await;
    make_rezero_part_2(&fx).await;
    write_sources_in_folders(&fx, &files);
    write_named_episode(&fx, REZERO[2].1, 5);

    import_with_no_provider(&fx).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        library_bodies(&fx),
        (14..=25)
            .map(|n| format!("Season 2/ReZERO - S02E{n:02}.mkv"))
            .collect::<Vec<_>>()
    );
    let series: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&fx.db)
        .await
        .unwrap();
    assert_eq!(series, 1, "the pack holds nothing of another season");
}

/// One file ticked of that pack is read with the ones beside it: season 1's
/// fifth episode is not the later part's, and its own file still is.
#[tokio::test]
async fn one_file_ticked_of_two_seasons_is_of_the_season_it_names() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names = rezero_seasons();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let (s01e05, s02e18) = (4, 25 + 17);
    for (hash, is_batch, ticked, recorded, lands) in [
        ("tickedfirst", true, s01e05, &[][..], false),
        ("tickedfirstsingle", false, s01e05, &[], false),
        // A grab recorded before the pack was read by its seasons.
        ("tickedfirstold", false, s01e05, &[5], false),
        ("tickedown", true, s02e18, &[5], true),
        ("tickedownsingle", false, s02e18, &[5], true),
    ] {
        let fx = seed_import_fixture(hash, REZERO_PACK, recorded, is_batch, &files).await;
        make_rezero_part_2(&fx).await;
        write_sources_in_folders(&fx, &files);
        write_named_episode(&fx, REZERO[2].1, 5);
        let client: std::sync::Arc<dyn DownloadClient> = std::sync::Arc::new(
            ScriptedClient::new(vec![seeding(hash, &fx.source_dir)])
                .with_files(hash, &files)
                .with_only_wanted(hash, &[ticked]),
        );
        install_pool(&fx.state, vec![(1, client, true)]).await;

        import_with_no_provider(&fx).await;

        let state = state_and_reason(&fx.db, fx.grab_id).await.0;
        assert_eq!(state == "imported", lands, "{hash}: {state}");
        let expected = if lands { files[ticked] } else { OLD_BODY };
        assert_eq!(library_bodies(&fx), [expected], "{hash}");
    }
}

/// A long show's pack in season folders lands whole, and so does one file
/// ticked in a later folder. Three files of each season stand for it.
#[tokio::test]
async fn every_season_folder_of_a_long_show_is_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    for show in cour_tags::fixtures::LONG_SHOWS {
        let all = show.files();
        let folder = |name: &str| name.split_once('/').unwrap().0.to_string();
        let mut files: Vec<&str> = Vec::new();
        for season in all.chunk_by(|a, b| folder(a) == folder(b)) {
            let (first, last) = (&season[..2], &season[season.len() - 1]);
            files.extend(first.iter().chain([last]).map(String::as_str));
        }
        assert_eq!(files.len(), 12);
        let ticked_one = [4];
        let every_one: Vec<usize> = (0..files.len()).collect();
        for (hash, ticked) in [("longpack", &every_one[..]), ("longone", &ticked_one)] {
            let episodes: Vec<i32> = (1..=show.episodes).collect();
            let title = "[Group] Show Title S1+S2+S3+S4 [BD][1080p]";
            let fx = seed_import_fixture(hash, title, &episodes, true, &files).await;
            show.make(&fx.db, fx.series_id).await;
            write_sources_in_folders(&fx, &files);
            let client: std::sync::Arc<dyn DownloadClient> = std::sync::Arc::new(
                ScriptedClient::new(vec![seeding(hash, &fx.source_dir)])
                    .with_files(hash, &files)
                    .with_only_wanted(hash, ticked),
            );
            install_pool(&fx.state, vec![(1, client, true)]).await;

            import_with_no_provider(&fx).await;

            let state = state_and_reason(&fx.db, fx.grab_id).await;
            assert_eq!(state.0, "imported", "{state:?}");
            let expected: Vec<&str> = ticked.iter().map(|at| files[*at]).collect();
            let mut landed = library_bodies(&fx);
            landed.sort();
            assert_eq!(landed, expected);
        }
    }
}

/// The same two seasons told apart by their folders alone, each numbered
/// from 1. The second season's files before the later part's first are the
/// earlier part's and are not filed as its own, whichever file is ticked.
#[tokio::test]
async fn folders_alone_never_file_the_earlier_part_as_the_later_one() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names: Vec<String> = [1, 2]
        .into_iter()
        .flat_map(|season| (1..=25).map(move |n| format!("Season {season}/ReZERO - {n:02}.mkv")))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let every_one: Vec<usize> = (0..files.len()).collect();
    let (first_05, second_05, second_14) = ([4], [25 + 4], [25 + 13]);
    for (hash, ticked, recorded) in [
        (
            "foldersonly",
            &every_one[..],
            (1..=12).collect::<Vec<i32>>(),
        ),
        ("foldersfirst", &first_05, vec![]),
        ("folderspart1", &second_05, vec![]),
        ("folderspart1old", &second_05, vec![5]),
        ("folderspart2", &second_14, vec![]),
    ] {
        let fx = seed_import_fixture(hash, REZERO_PACK, &recorded, true, &files).await;
        make_rezero_part_2(&fx).await;
        write_sources_in_folders(&fx, &files);
        let client: std::sync::Arc<dyn DownloadClient> = std::sync::Arc::new(
            ScriptedClient::new(vec![seeding(hash, &fx.source_dir)])
                .with_files(hash, &files)
                .with_only_wanted(hash, ticked),
        );
        install_pool(&fx.state, vec![(1, client, true)]).await;

        import_with_no_provider(&fx).await;

        let state = state_and_reason(&fx.db, fx.grab_id).await;
        assert_ne!(state.0, "imported", "{hash}");
        assert_eq!(
            library_bodies(&fx),
            Vec::<String>::new(),
            "{hash}: {state:?}"
        );
        let series: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
            .fetch_one(&fx.db)
            .await
            .unwrap();
        assert_eq!(series, 1, "{hash}: nothing is left for the season after");
    }
}

/// One file or one season ticked of a complete pack of a show in one entry:
/// the first season's rule leaves the later ones out, and the mappings say
/// where in the entry the ticked one falls.
#[tokio::test]
async fn a_later_season_ticked_of_a_one_entry_shows_pack_is_its_own() {
    use cour_tags::fixtures::DRAGON_BALL;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mut names = tagged(1, 1..=13);
    names.extend(tagged(2, 1..=15));
    names.extend(tagged(3, 1..=40));
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let title = "[Group] Show Title S01+S02+S03 (BD 1080p)";
    let season_3: Vec<usize> = (28..68).collect();
    for (hash, ticked) in [("oneseason", &season_3[..]), ("oneseasonsfile", &[28])] {
        let recorded: Vec<i32> = ticked.iter().map(|at| *at as i32 + 1).collect();
        let fx = seed_import_fixture(hash, title, &recorded, true, &files).await;
        make_one_entry_show(&fx, DRAGON_BALL, "Show Title", Some(153), Some(0)).await;
        write_tagged_sources(&fx, &names);
        let client: std::sync::Arc<dyn DownloadClient> = std::sync::Arc::new(
            ScriptedClient::new(vec![seeding(hash, &fx.source_dir)])
                .with_files(hash, &files)
                .with_only_wanted(hash, ticked),
        );
        install_pool(&fx.state, vec![(1, client, true)]).await;

        import_with_no_provider(&fx).await;

        let state = state_and_reason(&fx.db, fx.grab_id).await;
        assert_eq!(state.0, "imported", "{hash}: {state:?}");
        assert_eq!(landed(&fx).len(), ticked.len(), "{hash}");
        assert_eq!(episode_body(&fx, 29), "tvdb S03E01", "{hash}");
    }
}

/// Break Time 2nd Season is shorts TVDB keeps with the specials, so
/// `Season 2` in its name is not the show's season 2. A pack of the show's
/// seasons holds none of its episodes.
#[tokio::test]
async fn a_specials_entry_named_like_a_season_takes_none_of_that_seasons_files() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names = rezero_seasons();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let recorded: Vec<i32> = (1..=13).collect();
    let fx = seed_import_fixture("breaktime", REZERO_PACK, &recorded, true, &files).await;
    let mut entries = REZERO;
    entries[2] = (
        120700,
        "Re:Zero kara Hajimeru Kyuukei Jikan (Break Time) 2nd Season",
        "Re:ZERO ~Starting Break Time From Zero~ Season 2",
        13,
        2020,
        0,
        29,
    );
    make_an_entry_with_no_season(&fx, &entries).await;
    write_sources_in_folders(&fx, &files);

    import_with_no_provider(&fx).await;

    let state = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(library_bodies(&fx), Vec::<String>::new(), "{state:?}");
    assert_ne!(state.0, "imported");
}

/// Durarara!!x2, whose third arc is TVDB's `S02E25` to `S02E36`.
const DURARARA: [Entry; 4] = [
    (20652, "Durarara!!×2 Shou", "Durarara!! X2", 12, 2015, 2, 0),
    (
        20879,
        "Durarara!!×2 Ten",
        "Durarara!! X2 The Second Arc",
        12,
        2015,
        2,
        12,
    ),
    (
        20880,
        "Durarara!!×2 Ketsu",
        "Durarara!! X2 The Third Arc",
        12,
        2016,
        2,
        24,
    ),
    // Made up: nothing follows the third arc, and the helper wants an entry.
    (999_001, "Durarara!!×3", "Durarara!! X3", 12, 2018, 3, 0),
];

/// Season folders numbered straight through the show: `Season 2/ - 25` is
/// the first arc's opening episode, not the third arc's.
#[tokio::test]
async fn folders_numbered_through_the_show_never_file_an_earlier_part() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let names: Vec<String> = (1..=24)
        .map(|n| format!("Season 1/Durarara - {n:02}.mkv"))
        .chain((25..=60).map(|n| format!("Season 2/Durarara - {n:02}.mkv")))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let recorded: Vec<i32> = (1..=12).collect();
    let title = "[Group] Durarara!! S1+S2 (BD 1080p)";
    let fx = seed_import_fixture("numberedthrough", title, &recorded, true, &files).await;
    make_third_entry(&fx, &DURARARA, 24).await;
    write_sources_in_folders(&fx, &files);

    import_with_no_provider(&fx).await;

    let state = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(library_bodies(&fx), Vec::<String>::new(), "{state:?}");
    assert_ne!(state.0, "imported");
}
