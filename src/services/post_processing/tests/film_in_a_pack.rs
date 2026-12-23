//! A pack with a series and its film (`Jujutsu Kaisen S1+0 Movie`),
//! grabbed for the film. Each test drives `run_once` over a real temp
//! filesystem with only the download client mocked.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::models::{episode_tags, grabbed_torrents, metadata_cache, series};
use crate::services::anilist::RelatedEntry;
use crate::services::download_client::DownloadClient;
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, ScriptedClient, cache_detail, grab_state, run_recording_deletes, seed_imported_grab,
    seeding,
};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, state_and_reason};

const PACK: &str = "[Sokudo] Jujutsu Kaisen S1+0 Movie [1080p BD AV1][dual audio]";
const FILM_FILE: &str = "[Sokudo] Jujutsu Kaisen 0 [1080p BD AV1][multi audio].mkv";
const FILM: &str = "JUJUTSU KAISEN 0";
const SEASON: &str = "JUJUTSU KAISEN";

fn season_files() -> Vec<String> {
    (1..=24)
        .map(|n| format!("[Sokudo] Jujutsu Kaisen - S01E{n:02} [1080p BD AV1][multi audio].mkv"))
        .collect()
}

/// The film (AniList 131573) grabbed as `PACK`, with `files` downloaded.
/// The film and four episodes of the season (113415) are in the library.
/// Each source file's body is its own name.
async fn film_grab(hash: &str, episodes: &[i32], is_batch: bool, files: &[&str]) -> ImportFixture {
    let fx = seed_import_fixture(hash, PACK, episodes, is_batch, files).await;
    sqlx::query(
        "UPDATE series SET anilist_id = 131573, title = ?1, title_romaji = ?1, title_english = ?1, \
         folder_name = ?1, format = 'MOVIE', episodes = 1 WHERE id = ?2",
    )
    .bind(FILM)
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    let season = crate::test_support::seed_series(&fx.db, 113415, SEASON).await;
    sqlx::query("UPDATE series SET format = 'TV', episodes = 24 WHERE id = ?")
        .bind(season)
        .execute(&fx.db)
        .await
        .unwrap();

    cache_detail(&fx, 1).await;
    let mut detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap()
        .detail;
    detail.id = 131573;
    detail.title_romaji = "Jujutsu Kaisen 0".to_string();
    detail.title_english = FILM.to_string();
    detail.title_native = "劇場版 呪術廻戦 0".to_string();
    detail.format = "MOVIE".to_string();
    detail.season_year = Some(2021);
    detail.relations = vec![RelatedEntry {
        id: 113415,
        id_mal: Some(40748),
        title_romaji: "Jujutsu Kaisen".to_string(),
        title_english: SEASON.to_string(),
        title_native: "呪術廻戦".to_string(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(24),
        relation_type: "SEQUEL".to_string(),
        season_year: Some(2020),
        media_type: "ANIME".to_string(),
    }];
    metadata_cache::upsert(&fx.db, fx.series_id, 131573, None, &detail)
        .await
        .unwrap();

    std::fs::create_dir_all(&fx.source_dir).unwrap();
    for name in files {
        std::fs::write(fx.source_dir.join(name), name).unwrap();
    }
    for n in 1..=4 {
        write_library_file(&fx, SEASON, &format!("{SEASON} - S01E{n:02}.mkv"));
    }
    fx
}

fn write_library_file(fx: &ImportFixture, folder: &str, name: &str) {
    let dir = fx.media_root.path().join(folder).join("Season 01");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), OLD_BODY).unwrap();
}

/// What every video below the series' library folder holds.
fn videos_in(fx: &ImportFixture, folder: &str) -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "mkv") {
                out.push(std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let mut out = Vec::new();
    walk(&fx.media_root.path().join(folder), &mut out);
    out
}

/// One import pass, offline. The answer is what was deleted from the
/// download client.
async fn import(fx: &ImportFixture, hash: &str, files: &[&str]) -> Vec<String> {
    run_recording_deletes(fx, hash, files).await
}

fn names(files: &[String]) -> Vec<&str> {
    files.iter().map(String::as_str).collect()
}

/// The season's first episode is not the film's, whichever way the grab
/// was recorded: the film's own file replaces the film on disk, and the
/// season stays in the download, which is kept for it.
#[tokio::test]
async fn the_films_own_file_is_the_one_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut files = season_files();
    files.push(FILM_FILE.to_string());
    let files = names(&files);
    for (hash, episodes, is_batch) in [
        ("filmsingle", &[1][..], false),
        ("filmbatch", &[][..], true),
        ("filmbatchlist", &[1][..], true),
    ] {
        let fx = film_grab(hash, episodes, is_batch, &files).await;
        write_library_file(&fx, FILM, "JUJUTSU KAISEN 0 - S01E01.mkv");

        let deleted = import(&fx, hash, &files).await;

        assert_eq!(videos_in(&fx, FILM), vec![FILM_FILE], "{hash}");
        assert_eq!(videos_in(&fx, SEASON), vec![OLD_BODY; 4], "{hash}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(
            grabbed_torrents::import_mode(&fx.db, fx.grab_id)
                .await
                .as_deref(),
            Some("partial"),
            "{hash}: the download still holds the season"
        );
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
        let routes = grabbed_torrents::get_series_routes(&fx.db, fx.grab_id)
            .await
            .unwrap();
        assert!(routes.is_empty(), "{hash}: {routes:?}");
        let film = series::get_by_id(&fx.db, fx.series_id).await.unwrap();
        assert_eq!(film.unwrap().folder_name, FILM, "{hash}");
    }
}

/// The pack holds no file named as the film: the film on disk, and the
/// torrent it came from, are left alone.
#[tokio::test]
async fn a_season_without_the_film_replaces_nothing() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = season_files();
    let files = names(&files);
    for (hash, episodes, is_batch) in [
        ("nofilmsingle", &[1][..], false),
        ("nofilmbatch", &[][..], true),
    ] {
        let fx = film_grab(hash, episodes, is_batch, &files).await;
        write_library_file(&fx, FILM, "JUJUTSU KAISEN 0 - S01E01.mkv");
        let old = seed_imported_grab(&fx, "oldfilm", "Jujutsu Kaisen 0", &[1], "hardlink").await;

        let deleted = import(&fx, hash, &files).await;

        assert_eq!(videos_in(&fx, FILM), vec![OLD_BODY], "{hash}");
        assert_eq!(videos_in(&fx, SEASON), vec![OLD_BODY; 4], "{hash}");
        assert_ne!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            "imported",
            "{hash}"
        );
        assert_eq!(grab_state(&fx, old).await, "imported", "{hash}");
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
    }
}

/// Move mode with the film missing, the automatic grab's shape: the film
/// is moved, the season's files are not.
#[tokio::test]
async fn move_mode_takes_the_film_and_leaves_the_season() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut files = season_files();
    files.push(FILM_FILE.to_string());
    let files = names(&files);
    let fx = film_grab("filmmove", &[1], false, &files).await;
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();

    let deleted = import(&fx, "filmmove", &files).await;

    assert_eq!(videos_in(&fx, FILM), vec![FILM_FILE]);
    let left: HashSet<String> = std::fs::read_dir(&fx.source_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, season_files().into_iter().collect());
    assert_eq!(deleted, Vec::<String>::new());
}

/// A later season numbered on from the first holds no number the film's
/// grab claims. Its files are still the download's, which stays.
#[tokio::test]
async fn a_later_season_beside_the_film_keeps_the_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut files: Vec<String> = (25..=47)
        .map(|n| format!("[Group] Jujutsu Kaisen - {n} [1080p].mkv"))
        .collect();
    files.push("[Group] Jujutsu Kaisen 0 [1080p].mkv".to_string());
    let files = names(&files);
    let fx = film_grab("filmlater", &[1], false, &files).await;
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();

    let deleted = import(&fx, "filmlater", &files).await;

    assert_eq!(
        videos_in(&fx, FILM),
        vec!["[Group] Jujutsu Kaisen 0 [1080p].mkv"]
    );
    assert_eq!(std::fs::read_dir(&fx.source_dir).unwrap().count(), 23);
    assert_eq!(
        grabbed_torrents::import_mode(&fx.db, fx.grab_id)
            .await
            .as_deref(),
        Some("partial")
    );
    assert_eq!(deleted, Vec::<String>::new());
}

/// What the grab covers stays the film, and no episode of the season is
/// tagged as the film's.
#[tokio::test]
async fn the_season_does_not_widen_what_the_grab_covers() {
    use crate::services::auto_expand::{AutoExpandGrabContext, expand_from_files};
    use crate::services::source::ClassificationResult;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut files = season_files();
    files.push(FILM_FILE.to_string());
    let fx = film_grab("filmcover", &[1], false, &names(&files)).await;
    let detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap()
        .detail;

    let added = expand_from_files(
        &fx.db,
        &files,
        &detail,
        fx.series_id,
        &[1],
        fx.grab_id,
        PACK,
        &AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: String::new(),
            size_bytes: 0,
        },
    )
    .await;

    assert_eq!(added, 0);
    let routes = grabbed_torrents::get_series_routes(&fx.db, fx.grab_id)
        .await
        .unwrap();
    assert!(routes.is_empty(), "{routes:?}");
    let covers: String =
        sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
            .bind(fx.grab_id)
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert_eq!(covers, "[1]");
    let tagged: Vec<i32> =
        sqlx::query_scalar("SELECT episode_number FROM episode_quality_tags WHERE series_id = ?")
            .bind(fx.series_id)
            .fetch_all(&fx.db)
            .await
            .unwrap();
    assert_eq!(tagged, Vec::<i32>::new());
}

fn relation(id: i64, romaji: &str, english: &str, format: &str, relation: &str) -> RelatedEntry {
    RelatedEntry {
        id,
        id_mal: None,
        title_romaji: romaji.to_string(),
        title_english: english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        format: format.to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(if format == "TV" { 13 } else { 1 }),
        relation_type: relation.to_string(),
        season_year: None,
        media_type: "ANIME".to_string(),
    }
}

/// Makes `series_id` the AniList entry `id`, with its details cached.
#[allow(clippy::too_many_arguments)]
async fn become_entry(
    fx: &ImportFixture,
    series_id: i64,
    id: i64,
    (romaji, english): (&str, &str),
    format: &str,
    episodes: i32,
    year: i32,
    relations: Vec<RelatedEntry>,
) {
    sqlx::query(
        "UPDATE series SET anilist_id = ?1, title = ?3, title_romaji = ?2, title_english = ?3, \
         folder_name = ?4, format = ?5, episodes = ?6 WHERE id = ?7",
    )
    .bind(id)
    .bind(romaji)
    .bind(english)
    .bind(english.replace(':', ""))
    .bind(format)
    .bind(episodes)
    .bind(series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    cache_detail(fx, episodes).await;
    let mut detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap()
        .detail;
    detail.id = id;
    detail.title_romaji = romaji.to_string();
    detail.title_english = english.to_string();
    detail.format = format.to_string();
    detail.episodes = Some(episodes);
    detail.season_year = Some(year);
    detail.relations = relations;
    metadata_cache::upsert(&fx.db, series_id, id, None, &detail)
        .await
        .unwrap();
}

fn write_sources(fx: &ImportFixture, files: &[&str]) {
    for name in files {
        let path = fx.source_dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, name).unwrap();
    }
}

const VIOLET_PACK: &str = "[Anime Time] Violet Evergarden (S01+OVA+Movies) (Full Series) \
                           [Dual Audio][BD][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch]";
const VIOLET_FILM: (&str, &str) = (
    "Violet Evergarden Gaiden: Eien to Jidou Shuki Ningyou",
    "Violet Evergarden: Eternity and the Auto Memory Doll",
);
const VIOLET_FILM_DIR: &str = "Violet Evergarden Eternity and the Auto Memory Doll";
/// The film by itself, no worse than the pack's.
const FILM_RELEASE: &str =
    "[EMBER] Violet Evergarden Gaiden (movie) (2019) [1080p] [Dual-Audio HEVC BDRip]";
const VIOLET_FILM_FILE: &str = "Movie/Violet Evergarden Eternity and the Auto Memory Doll.mkv";

/// Anime Time's pack (nyaa 1445831) grabbed for the TV season (AniList
/// 21827) and downloaded, with one of its films (109190) in the library.
/// Pack detection routes `film_file` to that film. The answer is the
/// film's row id and the files.
async fn season_grab(hash: &str, film_file: &str) -> (ImportFixture, i64, Vec<String>) {
    const SEASON: (&str, &str) = ("Violet Evergarden", "Violet Evergarden");
    let mut files: Vec<String> = vec![
        film_file.to_string(),
        "Movie/Violet Evergarden the Movie.mkv".to_string(),
        "OVA/Violet Evergarden - OVA.mkv".to_string(),
    ];
    files.extend((1..=13).map(|n| format!("Violet Evergarden - {n:02}.mkv")));
    let episodes: Vec<i32> = (1..=13).collect();
    let fx = seed_import_fixture(hash, VIOLET_PACK, &episodes, true, &names(&files)).await;
    let film = crate::test_support::seed_series(&fx.db, 109190, VIOLET_FILM.1).await;
    let of_film = vec![relation(21827, SEASON.0, SEASON.1, "TV", "PREQUEL")];
    become_entry(&fx, film, 109190, VIOLET_FILM, "MOVIE", 1, 2019, of_film).await;
    let of_season = vec![relation(
        109190,
        VIOLET_FILM.0,
        VIOLET_FILM.1,
        "MOVIE",
        "SEQUEL",
    )];
    become_entry(&fx, fx.series_id, 21827, SEASON, "TV", 13, 2018, of_season).await;
    write_sources(&fx, &names(&files));
    (fx, film, files)
}

/// The film on disk, from a release of its own that still seeds.
async fn film_of_its_own(fx: &ImportFixture, film: i64, title: &str) -> i64 {
    write_library_file(
        fx,
        VIOLET_FILM_DIR,
        &format!("{VIOLET_FILM_DIR} - S01E01.mkv"),
    );
    let old = grabbed_torrents::record_grab(&fx.db, "oldfilm", title, film, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&fx.db, old, Some(1))
        .await
        .unwrap();
    crate::test_support::mark_imported(&fx.db, old)
        .await
        .unwrap();
    crate::test_support::stamp_import_mode(&fx.db, old, "hardlink")
        .await
        .unwrap();
    let source = crate::services::source::classify_release_sync(title, None);
    episode_tags::record_grab(&fx.db, film, 1, &source, title, "", 13, false)
        .await
        .unwrap();
    episode_tags::mark_completed(&fx.db, film, &[1])
        .await
        .unwrap();
    old
}

/// Nobody picked the film the season's pack brings along: with nothing
/// better in the pack, the film on disk and its torrent stay, and the
/// season's import ends whole, with no failure.
#[tokio::test]
async fn a_season_pack_does_not_replace_the_film_on_disk() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, automatic, film_file) in [
        ("seasonpick", false, VIOLET_FILM_FILE),
        ("seasonauto", true, VIOLET_FILM_FILE),
        // Numbered, so the grab wrote a row for the film.
        (
            "seasonnumbered",
            false,
            "Movie/Violet Evergarden Eternity and the Auto Memory Doll - 01.mkv",
        ),
    ] {
        let (fx, film, files) = season_grab(hash, film_file).await;
        let old = film_of_its_own(&fx, film, FILM_RELEASE).await;
        if automatic {
            grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
                .await
                .unwrap();
        }

        let deleted = import(&fx, hash, &names(&files)).await;

        assert_eq!(videos_in(&fx, "Violet Evergarden").len(), 14, "{hash}");
        assert_eq!(videos_in(&fx, VIOLET_FILM_DIR), [OLD_BODY], "{hash}");
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
        assert_eq!(grab_state(&fx, old).await, "imported", "{hash}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
        assert_eq!(mode.as_deref(), Some("hardlink"), "{hash}");
        let tag: Vec<(String, String)> = sqlx::query_as(
            "SELECT state, release_title FROM episode_quality_tags WHERE series_id = ?",
        )
        .bind(film)
        .fetch_all(&fx.db)
        .await
        .unwrap();
        assert_eq!(
            tag,
            [("completed".to_string(), FILM_RELEASE.to_string())],
            "{hash}"
        );
        let failures: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE level = 'error'")
            .fetch_one(&fx.db)
            .await
            .unwrap();
        assert_eq!(failures, 0, "{hash}");
    }
}

/// In move mode a whole import deletes the download. The film left in it
/// keeps it.
#[tokio::test]
async fn a_film_that_replaces_nothing_is_not_deleted_with_the_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, film, files) = season_grab("seasonmove", VIOLET_FILM_FILE).await;
    film_of_its_own(&fx, film, FILM_RELEASE).await;
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();

    let deleted = import(&fx, "seasonmove", &names(&files)).await;

    assert_eq!(videos_in(&fx, "Violet Evergarden").len(), 14);
    assert_eq!(videos_in(&fx, VIOLET_FILM_DIR), [OLD_BODY]);
    assert!(fx.source_dir.join(VIOLET_FILM_FILE).is_file());
    assert_eq!(deleted, Vec::<String>::new());
    let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
    assert_eq!(mode.as_deref(), Some("partial"));
}

/// The film the library lacks lands with the season's pack, and one it
/// has in a lower quality is upgraded.
#[tokio::test]
async fn a_season_pack_brings_a_missing_or_a_better_film() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _, files) = season_grab("seasonmissing", VIOLET_FILM_FILE).await;
    import(&fx, "seasonmissing", &names(&files)).await;
    assert_eq!(videos_in(&fx, VIOLET_FILM_DIR), [VIOLET_FILM_FILE]);

    let (fx, film, files) = season_grab("seasonbetter", VIOLET_FILM_FILE).await;
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    film_of_its_own(&fx, film, "[Old] Violet Evergarden Gaiden (480p WEB-DL)").await;
    let deleted = import(&fx, "seasonbetter", &names(&files)).await;
    assert_eq!(videos_in(&fx, VIOLET_FILM_DIR), [VIOLET_FILM_FILE]);
    assert_eq!(deleted, ["oldfilm"]);
}

/// EMBER's seasons with the film beside them (nyaa 1869969), grabbed for
/// the first season. The film's `10.bits` read as episode 10, a second
/// file for the season's tenth, and the whole pack was refused.
#[tokio::test]
async fn a_film_that_writes_its_bit_depth_apart_does_not_refuse_the_season() {
    const PACK: &str = "[EMBER] Spy x Family (2022-2023) (Season 1 + 2 + Movie) [BDRip] \
                        [1080p Dual Audio HEVC 10 bits DDP] (Batch)";
    const FILM_FILE: &str =
        "SpyxFamily.Code-White.1080p.Dual.Audio.BDRip.10.bits.DD+.x265-EMBER.mkv";
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut files: Vec<String> = (1..=12).map(|n| format!("S01/S01E{n:02}.mkv")).collect();
    files.push(FILM_FILE.to_string());
    let episodes: Vec<i32> = (1..=12).collect();
    let fx = seed_import_fixture("bitdepthpack", PACK, &episodes, true, &names(&files)).await;
    let film = relation(
        158927,
        "SPY×FAMILY CODE: White",
        "SPY x FAMILY CODE: White",
        "MOVIE",
        "SEQUEL",
    );
    let season = ("SPY×FAMILY", "SPY x FAMILY");
    become_entry(
        &fx,
        fx.series_id,
        140960,
        season,
        "TV",
        12,
        2022,
        vec![film],
    )
    .await;
    write_sources(&fx, &names(&files));

    import(&fx, "bitdepthpack", &names(&files)).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let mut landed = videos_in(&fx, season.1);
    landed.sort();
    assert_eq!(landed, files[..12]);
}

/// nospaceleft's pack (AnimeTosho 631657) grabbed for the season 4 OVA.
/// The two files left once the seasons are set aside are the films.
#[tokio::test]
async fn a_pack_of_seasons_and_films_does_not_replace_an_ova() {
    const PACK: &str = "[nospaceleft] Natsume's Book of Friends - 01-94 \
                        (S01-S07 + 2 Movies + Extras + OVAs) [1080p BD-Mini AV1 libaom]";
    const OVA: (&str, &str) = (
        "Natsume Yuujinchou: Itsuka Yuki no Hi ni",
        "Natsume's Book of Friends OVA",
    );
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "Movie 1 - Ephemeral Bond.mkv",
        "Movie 2 - The Waking Rock and the Strange Visitor.mkv",
        "S04/S04E01 - Natsume Captured.mkv",
        "S04/S04E02 - The Eastern Forest.mkv",
        "S04/S04E03 - The Little Ones.mkv",
        "S04/OVA/E01 - Nyanko-sensei & The First Errand.mkv",
        "S04/OVA/E02 - On a Certain Snowy Day.mkv",
        "S05/S05E01 - Unchanging Form.mkv",
        "S05/S05E02 - Mischievous Rain.mkv",
    ];
    let fx = seed_import_fixture("ovapack", PACK, &[1], true, &files).await;
    let season = relation(
        11665,
        "Natsume Yuujinchou Shi",
        "Natsume's Book of Friends Season 4",
        "TV",
        "PARENT",
    );
    become_entry(&fx, fx.series_id, 20478, OVA, "OVA", 1, 2014, vec![season]).await;
    write_sources(&fx, &files);
    write_library_file(&fx, OVA.1, &format!("{} - S01E01.mkv", OVA.1));

    import(&fx, "ovapack", &files).await;

    assert_eq!(videos_in(&fx, OVA.1), [OLD_BODY]);
}

/// One file ticked of the pack, as a batch and as a single release. The
/// season's first episode is not the film because it came alone, and the
/// film's own file is.
#[tokio::test]
async fn one_file_ticked_is_read_with_the_rest_of_the_pack() {
    use super::import_guards::{ScriptedClient, seeding};
    use super::run_once::install_pool;
    use crate::services::download_client::DownloadClient;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut files = season_files();
    files.push(FILM_FILE.to_string());
    let files = names(&files);
    for (hash, is_batch, ticked, on_disk) in [
        ("tickedseason", true, 0, OLD_BODY),
        ("tickedseasonsingle", false, 0, OLD_BODY),
        ("tickedfilm", true, 24, FILM_FILE),
        ("tickedfilmsingle", false, 24, FILM_FILE),
    ] {
        let fx = film_grab(hash, &[1], is_batch, &files).await;
        write_library_file(&fx, FILM, &format!("{FILM} - S01E01.mkv"));
        let client: std::sync::Arc<dyn DownloadClient> = std::sync::Arc::new(
            ScriptedClient::new(vec![seeding(hash, &fx.source_dir)])
                .with_files(hash, &files)
                .with_only_wanted(hash, &[ticked]),
        );
        install_pool(&fx.state, vec![(1, client, true)]).await;

        crate::services::post_processing::run_once(&fx.state).await;

        assert_eq!(videos_in(&fx, FILM), [on_disk], "{hash}");
        let state = grab_state(&fx, fx.grab_id).await;
        let landed = on_disk == FILM_FILE;
        assert_eq!(state == "imported", landed, "{hash}: {state}");
        if landed {
            // What was left unticked is not left behind.
            let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
            assert_eq!(mode.as_deref(), Some("hardlink"), "{hash}");
        }
    }
}

/// Every video of `[WIP] Hajime no Ippo - S1 + OVA and Specials`
/// (nyaa 2178831): the series' 75 episodes, `61` twice, and three specials.
const IPPO_FILES: &str =
    include_str!("../../../../tests/fixtures/pack-file-lists/nyaa-2178831-hajime-no-ippo.txt");
const IPPO: (&str, &str) = (
    "Hajime no Ippo: THE FIGHTING!",
    "Hajime no Ippo: The Fighting!",
);
const IPPO_DIR: &str = "Hajime no Ippo_ The Fighting!";
const CHAMPION_ROAD: (&str, &str) = (
    "Hajime no Ippo: Champion Road",
    "Hajime no Ippo: The Fighting! - Champion Road",
);
const BOXERS_FIST: (&str, &str) = (
    "Hajime no Ippo: THE FIGHTING! Boxer no Kobushi",
    "Hajime no Ippo: The Fighting! - Boxer's Fist",
);

/// The mappings as they are for the series (TVDB 79685, season 1). Held by
/// the test that reads them.
async fn ippo_is_a_first_season() -> tokio::sync::MutexGuard<'static, ()> {
    placed_on_tvdb(&[(263, 79685, 1, Some(0))]).await
}

async fn placed_on_tvdb(
    placements: &[(i64, i64, i32, Option<i32>)],
) -> tokio::sync::MutexGuard<'static, ()> {
    let held = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
    crate::services::anibridge::seed_tvdb_placements_for_tests(placements).await;
    held
}

/// `files` grabbed for the one-episode `special` with the AniList id `id`,
/// which AniList relates to the 75-episode series (263) by `kind`.
async fn special_grab(
    hash: &str,
    release: &str,
    (id, special): (i64, (&str, &str)),
    kind: &str,
    files: &[&str],
) -> ImportFixture {
    let fx = seed_import_fixture(hash, release, &[1], true, files).await;
    let mut series = relation(263, IPPO.0, IPPO.1, "TV", kind);
    series.episodes = Some(75);
    let relations = vec![series];
    become_entry(
        &fx,
        fx.series_id,
        id,
        special,
        "SPECIAL",
        1,
        2003,
        relations,
    )
    .await;
    write_sources(&fx, files);
    fx
}

/// The special's name holds the series', and the pack is still the series'
/// too: both land. Boxer's Fist has no file the parser can tell, so nothing
/// lands as it, another special least of all.
#[tokio::test]
async fn a_series_packed_with_its_special_lands_beside_it() {
    const PACK: &str = "[WIP] Hajime no Ippo - S1 + OVA and Specials - Boxer`s Fist, \
                        Champion Road, Kimura Tatsuya vs Mashiba Ryo [DVD]";
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = ippo_is_a_first_season().await;
    let files: Vec<&str> = IPPO_FILES.lines().collect();
    let champion_road = "[WIP] Hajime no Ippo/Hajime no Ippo Champion Road - 1 - TV Special \
                         [WIP] [BE4840C0].mkv";
    for (hash, special, kind, own) in [
        (
            "championroad",
            (264, CHAMPION_ROAD),
            "PREQUEL",
            &[champion_road][..],
        ),
        ("boxersfist", (12069, BOXERS_FIST), "PARENT", &[]),
    ] {
        let fx = special_grab(hash, PACK, special, kind, &files).await;

        let deleted = import(&fx, hash, &files).await;

        let dir = special.1.1.replace(':', "");
        assert_eq!(videos_in(&fx, &dir), own, "{hash}");
        let landed = videos_in(&fx, IPPO_DIR);
        assert_eq!(landed.len(), 75, "{hash}");
        for body in &landed {
            assert!(
                body.contains("/Hajime no Ippo The Fighting! - ") && !body.contains("Boxer"),
                "{hash}: {body}"
            );
        }
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        // The other specials are still in it.
        let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
        assert_eq!(mode.as_deref(), Some("partial"), "{hash}");
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
    }
}

/// The series' episodes on disk before the special was grabbed, `1` from a
/// better release than the pack and `2` from a worse one.
async fn episodes_of_its_own(fx: &ImportFixture) {
    let series = crate::test_support::seed_series(&fx.db, 263, IPPO.1).await;
    sqlx::query("UPDATE series SET folder_name = ?, format = 'TV', episodes = 75 WHERE id = ?")
        .bind(IPPO_DIR)
        .bind(series)
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    for (episode, title) in [
        (1, "[Group] Hajime no Ippo - The Fighting! (BD 1080p)"),
        (2, "[Group] Hajime no Ippo - The Fighting! (DVD 480p)"),
    ] {
        let name = format!("{IPPO_DIR} - S01E{episode:02}.mkv");
        write_library_file(fx, IPPO_DIR, &name);
        let source = crate::services::source::classify_release_sync(title, None);
        episode_tags::record_grab(&fx.db, series, episode, &source, title, "", 13, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&fx.db, series, &[episode])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(&fx.db, series, episode, &name, 13)
            .await
            .unwrap();
    }
}

/// HDEncodes' pack (AnimeTosho 694740), numbered through to `76`, with
/// Champion Road's file beside it.
fn numbered_through() -> Vec<String> {
    let mut files: Vec<String> = (1..=76)
        .map(|n| {
            format!(
                "[HDEncodes] Hajime no Ippo - The Fighting! - {n:02} \
                 (1080p NF WEBRip HEVC 10Bit NVENC AAC).mkv"
            )
        })
        .collect();
    files.push("[Group] Hajime no Ippo - Champion Road [1080p].mkv".to_string());
    files
}

/// The pack was picked for the special. The series it brings along fills
/// what is missing and replaces only what it improves on, which is no
/// failure, and the episode it is refused keeps the download.
#[tokio::test]
async fn a_pack_picked_for_a_special_keeps_the_series_better_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = ippo_is_a_first_season().await;
    let files = numbered_through();
    let files = names(&files);
    for (hash, import_mode) in [("ippokeep", "hardlink"), ("ippokeepmove", "move")] {
        let release = "[HDEncodes] Hajime no Ippo - The Fighting! (2000) + Champion Road \
                       (1080p NF WEBRip HEVC 10Bit NVENC AAC)";
        let fx = special_grab(hash, release, (264, CHAMPION_ROAD), "PREQUEL", &files).await;
        episodes_of_its_own(&fx).await;
        sqlx::query("UPDATE config SET post_processing_mode = ? WHERE id = 1")
            .bind(import_mode)
            .execute(&fx.db)
            .await
            .unwrap();

        let deleted = import(&fx, hash, &files).await;

        let own = CHAMPION_ROAD.1.replace(':', "");
        assert_eq!(videos_in(&fx, &own), [files[76]], "{hash}");
        let landed = videos_in(&fx, IPPO_DIR);
        assert_eq!(landed.len(), 75, "{hash}");
        let kept: Vec<&String> = landed.iter().filter(|body| *body == OLD_BODY).collect();
        assert_eq!(kept.len(), 1, "{hash}: only the better episode stays");
        assert!(!landed.iter().any(|body| body == files[0]), "{hash}");
        assert!(fx.source_dir.join(files[0]).is_file(), "{hash}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
        let failures: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE level = 'error'")
            .fetch_one(&fx.db)
            .await
            .unwrap();
        assert_eq!(failures, 0, "{hash}");
    }
}

/// `76` is past the series' end and nothing says it is the special's, so
/// the grab does not come to cover it. Without the special's own file the
/// pack is the series' alone, and brings nothing.
#[tokio::test]
async fn a_routed_series_does_not_widen_what_the_specials_grab_covers() {
    use crate::services::auto_expand::{AutoExpandGrabContext, expand_from_files};
    use crate::services::source::ClassificationResult;

    const PACK: &str = "[HDEncodes] Hajime no Ippo - The Fighting! (2000) \
                        (1080p NF WEBRip HEVC 10Bit NVENC AAC)";
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let with_special = numbered_through();
    let _mappings = ippo_is_a_first_season().await;
    for (hash, special, kind, files, expected) in [
        (
            "ippocover",
            (264, CHAMPION_ROAD),
            "PREQUEL",
            &with_special[..],
            &[(75, 0)][..],
        ),
        (
            "ippocoverbare",
            (12069, BOXERS_FIST),
            "PARENT",
            &with_special[..76],
            &[],
        ),
    ] {
        let fx = special_grab(hash, PACK, special, kind, &names(files)).await;
        let detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
            .await
            .unwrap()
            .unwrap()
            .detail;

        let added = expand_from_files(
            &fx.db,
            files,
            &detail,
            fx.series_id,
            &[1],
            fx.grab_id,
            PACK,
            &AutoExpandGrabContext {
                classification: ClassificationResult::unknown(),
                release_group: String::new(),
                size_bytes: 0,
            },
        )
        .await;

        assert_eq!(added, expected.len(), "{hash}");
        let routes = grabbed_torrents::get_series_routes(&fx.db, fx.grab_id)
            .await
            .unwrap();
        let series: Vec<(usize, i64)> = routes
            .iter()
            .filter(|r| r.series_id != fx.series_id)
            .map(|r| (r.file_indices.len(), r.episode_offset.into()))
            .collect();
        assert_eq!(series, expected, "{hash}: {routes:?}");
        let covers: String =
            sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
                .bind(fx.grab_id)
                .fetch_one(&fx.db)
                .await
                .unwrap();
        assert_eq!(covers, "[1]", "{hash}");
        let tagged: Vec<i32> = sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags WHERE series_id = ?",
        )
        .bind(fx.series_id)
        .fetch_all(&fx.db)
        .await
        .unwrap();
        assert_eq!(tagged, Vec::<i32>::new(), "{hash}");
    }
}

/// `[neoHEVC+DB] Kaguya-sama: Love is War [Season 1 + 2 + OVA]` (nyaa
/// 1504895) grabbed for the OVA, with season 2 in the library from a web
/// release: its episodes are replaced by its own from the pack, once the
/// mappings say it is the second season, and never by season 1's.
#[tokio::test]
async fn an_ova_pack_does_not_file_season_1_over_season_2() {
    const RELEASE: &str = "[neoHEVC+DB] Kaguya-sama: Love is War [Season 1 + 2 + OVA] [BD 1080p \
                           x265 HEVC AAC] [Dual Audio] Kaguya-sama wa Kokurasetai: Tensai-tachi \
                           no Renai Zunousen";
    const OVA: &str = "Kaguya-sama wa Kokurasetai: Tensaitachi no Renai Zunousen OVA";
    const DIR: &str = "Kaguya-sama - Love is War S2";
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files: Vec<&str> =
        include_str!("../../../../tests/fixtures/pack-file-lists/nyaa-1504895-kaguya-sama.txt")
            .lines()
            .collect();
    for (hash, placements, expected) in [
        ("kaguyaova", &[][..], OLD_BODY),
        (
            "kaguyaovamapped",
            &[(112641, 354198, 2, Some(0)), (101921, 354198, 1, Some(0))][..],
            "S02E",
        ),
    ] {
        let _mappings = placed_on_tvdb(placements).await;
        let fx = seed_import_fixture(hash, RELEASE, &[1], true, &files).await;
        let mut season_2 = relation(
            112641,
            "Kaguya-sama wa Kokurasetai?: Tensaitachi no Renai Zunousen",
            "Kaguya-sama: Love is War?",
            "TV",
            "PARENT",
        );
        season_2.episodes = Some(12);
        let relations = vec![season_2];
        become_entry(
            &fx,
            fx.series_id,
            125368,
            (OVA, OVA),
            "OVA",
            1,
            2021,
            relations,
        )
        .await;
        let mut detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
            .await
            .unwrap()
            .unwrap()
            .detail;
        detail.title_english = String::new();
        detail.synonyms = vec!["Kaguya-sama: Love is War OVA".to_string()];
        metadata_cache::upsert(&fx.db, fx.series_id, 125368, None, &detail)
            .await
            .unwrap();
        write_sources(&fx, &files);
        let id =
            crate::test_support::seed_series(&fx.db, 112641, "Kaguya-sama: Love is War?").await;
        sqlx::query("UPDATE series SET folder_name = ?, format = 'TV', episodes = 12 WHERE id = ?")
            .bind(DIR)
            .bind(id)
            .execute(&fx.db)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
        )
        .execute(&fx.db)
        .await
        .unwrap();
        let title = "[HorribleSubs] Kaguya-sama wa Kokurasetai S2 [720p]";
        let source = crate::services::source::classify_release_sync(title, None);
        for episode in 1..=12 {
            let name = format!("{DIR} - S01E{episode:02}.mkv");
            write_library_file(&fx, DIR, &name);
            episode_tags::record_grab(&fx.db, id, episode, &source, title, "", 13, false)
                .await
                .unwrap();
            episode_tags::mark_completed(&fx.db, id, &[episode])
                .await
                .unwrap();
            episode_tags::mark_grab_history_completed(&fx.db, id, episode, &name, 13)
                .await
                .unwrap();
        }

        import(&fx, hash, &files).await;

        let held = videos_in(&fx, DIR);
        assert_eq!(held.len(), 12, "{hash}");
        for body in &held {
            assert!(body.contains(expected), "{hash}: {body}");
        }
    }
}

/// HDEncodes' pack holds the series alone, numbered to `76`: no special is
/// in it, so a grab for the special is not imported.
#[tokio::test]
async fn a_pack_of_the_series_alone_is_no_import_of_the_special() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = ippo_is_a_first_season().await;
    let all = numbered_through();
    let files = names(&all[..76]);
    let release = "[HDEncodes] Hajime no Ippo - The Fighting! (2000) (1080p NF WEBRip HEVC 10Bit \
                   NVENC AAC)";
    let fx = special_grab("ippoalone", release, (12069, BOXERS_FIST), "PARENT", &files).await;

    import(&fx, "ippoalone", &files).await;

    assert_ne!(grab_state(&fx, fx.grab_id).await, "imported");
}

/// EMBER's pack (nyaa 1445583), whose file names leave the show out. The
/// season's first episode ticked alone for the film (AniList 109190) is
/// not the film, and what is on disk stays.
#[tokio::test]
async fn a_nameless_episode_ticked_for_a_film_replaces_nothing() {
    use super::import_guards::{ScriptedClient, seeding};
    use super::run_once::install_pool;
    use crate::services::download_client::DownloadClient;

    const PACK: &str = "[EMBER] Violet Evergarden (2018-2020) (Season 1 + OVA + Movies)";
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut files = vec!["S01E01-'I Love You' and Auto Memory Dolls.mkv".to_string()];
    files.extend((2..=13).map(|n| format!("S01E{n:02}.mkv")));
    files.push("S01E14 [OVA].mkv".to_string());
    let files = names(&files);
    for (hash, is_batch) in [("namelessbatch", true), ("namelesssingle", false)] {
        let fx = seed_import_fixture(hash, PACK, &[1], is_batch, &files).await;
        let relations = vec![
            relation(
                21827,
                "Violet Evergarden",
                "Violet Evergarden",
                "TV",
                "PREQUEL",
            ),
            relation(
                103047,
                "Violet Evergarden Movie",
                "Violet Evergarden: the Movie",
                "MOVIE",
                "SEQUEL",
            ),
        ];
        become_entry(
            &fx,
            fx.series_id,
            109190,
            VIOLET_FILM,
            "MOVIE",
            1,
            2019,
            relations,
        )
        .await;
        write_sources(&fx, &files);
        let old = film_of_its_own(&fx, fx.series_id, FILM_RELEASE).await;
        let client = std::sync::Arc::new(
            ScriptedClient::new(vec![
                seeding(hash, &fx.source_dir),
                seeding("oldfilm", &fx.source_dir),
            ])
            .with_files(hash, &files)
            .with_only_wanted(hash, &[0]),
        );
        install_pool(
            &fx.state,
            vec![(
                1,
                client.clone() as std::sync::Arc<dyn DownloadClient>,
                true,
            )],
        )
        .await;

        crate::services::post_processing::run_once(&fx.state).await;

        assert_eq!(videos_in(&fx, VIOLET_FILM_DIR), [OLD_BODY], "{hash}");
        assert_eq!(client.deleted(), Vec::<String>::new(), "{hash}");
        assert_eq!(grab_state(&fx, old).await, "imported", "{hash}");
        assert_ne!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
    }
}

/// Move mode with Remove Completed on: a whole import leaves the client
/// with its data at once.
async fn removes_what_it_imports(fx: &ImportFixture) {
    sqlx::query("UPDATE download_clients SET remove_completed = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
}

/// nyaa 1258676: the series (AniList 15731) and its special (20579), whose
/// file is numbered `S02E08.5`.
const TAMAYURA: &str =
    "[neoHEVC] Tamayura: More Aggressive [Season 2 + OVA] [BD 1080p x265 HEVC AAC]";
const TAMAYURA_SPECIAL: &str =
    "Tamayura: More Aggressive - Ichinichi dake no Shuugakuryokou, Nanode";

/// The pack's files, the special's first.
fn tamayura_files() -> Vec<String> {
    const ROOT: &str = "[neoHEVC] Tamayura More Aggressive [Season 2] [BD 1080p x265 HEVC AAC]";
    let mut files = vec![format!(
        "{ROOT}/OVA - Episode 8.5/Tamayura More Aggressive - S02E08.5.mkv"
    )];
    files.extend((1..=12).map(|n| format!("{ROOT}/Tamayura More Aggressive - S02E{n:02}.mkv")));
    files
}

async fn tamayura_on_tvdb() -> tokio::sync::MutexGuard<'static, ()> {
    placed_on_tvdb(&[(15731, 195571, 2, Some(0)), (20579, 195571, 0, Some(5))]).await
}

/// The pack grabbed for the special. The series' episodes land, nothing can
/// say the special is that file, and the download that holds its only copy
/// stays.
#[tokio::test]
async fn a_picked_special_that_cant_be_read_is_not_deleted_with_the_pack() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = tamayura_on_tvdb().await;
    let files = tamayura_files();
    let files = names(&files);
    let fx = seed_import_fixture("tamayura", TAMAYURA, &[1], true, &files).await;
    let mut season = relation(15731, "Tamayura: More Aggressive", "", "TV", "PARENT");
    season.episodes = Some(12);
    become_entry(
        &fx,
        fx.series_id,
        20579,
        (TAMAYURA_SPECIAL, TAMAYURA_SPECIAL),
        "OVA",
        1,
        2014,
        vec![season],
    )
    .await;
    write_sources(&fx, &files);
    removes_what_it_imports(&fx).await;

    let deleted = import(&fx, "tamayura", &files).await;

    let mut landed = videos_in(&fx, "Tamayura_ More Aggressive");
    landed.sort();
    assert_eq!(landed, files[1..]);
    assert_eq!(
        videos_in(&fx, &TAMAYURA_SPECIAL.replace(':', "")),
        Vec::<String>::new()
    );
    assert!(fx.source_dir.join(files[0]).is_file());
    assert_eq!(deleted, Vec::<String>::new());
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
    assert_eq!(mode.as_deref(), Some("partial"));
}

/// The picked special landed, and one more file has no number. It may be
/// another special, so the client keeps the pack unless the file's name or
/// folder calls it an extra.
#[tokio::test]
async fn another_file_that_cant_be_read_keeps_the_pack_unless_it_is_an_extra() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = ippo_is_a_first_season().await;
    for (hash, beside, is_kept) in [
        (
            "ipposecond",
            "[Group] Hajime no Ippo - Kimura vs Mashiba [1080p].mkv",
            true,
        ),
        (
            "ippolabel",
            "[Group] Hajime no Ippo - The Fighting! - NCOP [1080p].mkv",
            false,
        ),
        (
            "ippofolder",
            "Extras/[Group] Hajime no Ippo - Staff Talk [1080p].mkv",
            false,
        ),
    ] {
        let mut files = numbered_through();
        files[75] = beside.to_string();
        let files = names(&files);
        let release = "[Group] Hajime no Ippo - The Fighting! + Champion Road [1080p]";
        let fx = special_grab(hash, release, (264, CHAMPION_ROAD), "PREQUEL", &files).await;
        removes_what_it_imports(&fx).await;

        let deleted = import(&fx, hash, &files).await;

        assert_eq!(videos_in(&fx, IPPO_DIR).len(), 75, "{hash}");
        let own = CHAMPION_ROAD.1.replace(':', "");
        assert_eq!(videos_in(&fx, &own), [files[76]], "{hash}");
        assert!(fx.source_dir.join(beside).is_file(), "{hash}");
        let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
        let expected = if is_kept { "partial" } else { "move" };
        assert_eq!(mode.as_deref(), Some(expected), "{hash}");
        assert_eq!(deleted.is_empty(), is_kept, "{hash}: {deleted:?}");
    }
}

/// Picked for the second season, the pack fills only the first: the
/// season's own file has no number. It is no extra then, and the download
/// that holds it stays, also for a series with numbered episodes.
#[tokio::test]
async fn a_pack_that_fills_only_the_series_it_brings_along_is_kept() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    const SEQUEL: (&str, &str) = (
        "Hajime no Ippo: New Challenger",
        "Hajime no Ippo: New Challenger",
    );
    let files = [
        "[Group] Hajime no Ippo - The Fighting! - 01 [1080p].mkv",
        "[Group] Hajime no Ippo - The Fighting! - 02 [1080p].mkv",
        "[Group] Hajime no Ippo - New Challenger [1080p].mkv",
    ];
    let release = "[Group] Hajime no Ippo - The Fighting! + New Challenger [1080p]";
    let fx = seed_import_fixture("ipposequel", release, &[1], true, &files).await;
    let first = relation(263, IPPO.0, IPPO.1, "TV", "PREQUEL");
    become_entry(&fx, fx.series_id, 5258, SEQUEL, "TV", 26, 2009, vec![first]).await;
    let first = crate::test_support::seed_series(&fx.db, 263, IPPO.1).await;
    sqlx::query("UPDATE series SET folder_name = ?, format = 'TV', episodes = 75 WHERE id = ?")
        .bind(IPPO_DIR)
        .bind(first)
        .execute(&fx.db)
        .await
        .unwrap();
    grabbed_torrents::record_grab_series_routes(
        &fx.db,
        &[grabbed_torrents::GrabSeriesRoute {
            grab_id: fx.grab_id,
            series_id: first,
            file_indices: vec![0, 1],
            episode_numbers: vec![1, 2],
            matched_subtitle: String::new(),
            episode_offset: 0,
        }],
    )
    .await
    .unwrap();
    write_sources(&fx, &files);
    removes_what_it_imports(&fx).await;

    let deleted = import(&fx, "ipposequel", &files).await;

    assert_eq!(videos_in(&fx, IPPO_DIR).len(), 2);
    assert!(fx.source_dir.join(files[2]).is_file());
    let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
    assert_eq!(mode.as_deref(), Some("partial"));
    assert_eq!(deleted, Vec::<String>::new());
}

/// The same pack grabbed for the series, with the special in the library.
/// The twelve episodes land, `S02E08.5` is none of them, and the download
/// that holds its only copy stays.
#[tokio::test]
async fn a_season_packs_half_episode_is_not_deleted_with_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = tamayura_on_tvdb().await;
    let files = tamayura_files();
    let files = names(&files);
    let episodes: Vec<i32> = (1..=12).collect();
    let fx = seed_import_fixture("tamayuratv", TAMAYURA, &episodes, true, &files).await;
    become_entry(
        &fx,
        fx.series_id,
        15731,
        ("Tamayura: More Aggressive", "Tamayura: More Aggressive"),
        "TV",
        12,
        2013,
        vec![relation(20579, TAMAYURA_SPECIAL, "", "OVA", "SIDE_STORY")],
    )
    .await;
    let special = crate::test_support::seed_series(&fx.db, 20579, TAMAYURA_SPECIAL).await;
    sqlx::query("UPDATE series SET format = 'OVA', episodes = 1 WHERE id = ?")
        .bind(special)
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &files);
    removes_what_it_imports(&fx).await;

    let deleted = import(&fx, "tamayuratv", &files).await;

    let mut landed = videos_in(&fx, "Tamayura More Aggressive");
    landed.sort();
    assert_eq!(landed, files[1..]);
    assert!(fx.source_dir.join(files[0]).is_file());
    assert_eq!(deleted, Vec::<String>::new());
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
    assert_eq!(mode.as_deref(), Some("partial"));
}

/// Of what a season pack holds beside its episodes, only a half episode
/// nothing calls an extra keeps the download.
#[tokio::test]
async fn a_season_packs_extras_do_not_keep_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, beside, is_kept) in [
        ("halfplain", "[Group] Show Title - 02.5 [1080p].mkv", true),
        ("halfglued", "[Group]_Show_Title_Ep02.5_[1080p].mkv", true),
        (
            "halfversion",
            "[Group] Show Title - E02.5v2 [1080p].mkv",
            true,
        ),
        (
            "halffolder",
            "Extras/[Group] Show Title - 02.5 [1080p].mkv",
            false,
        ),
        (
            "halflabel",
            "[Group] Show Title - 02.5 Preview [1080p].mkv",
            false,
        ),
        (
            "nonumber",
            "[Group] Show Title - Staff Talk [1080p].mkv",
            false,
        ),
    ] {
        let files = [
            "[Group] Show Title - 01 [1080p].mkv",
            "[Group] Show Title - 02 [1080p].mkv",
            "[Group] Show Title - 03 [1080p].mkv",
            beside,
        ];
        let release = "[Group] Show Title - 01 ~ 03 [1080p]";
        let fx = seed_import_fixture(hash, release, &[1, 2, 3], true, &files).await;
        write_sources(&fx, &files);
        removes_what_it_imports(&fx).await;

        let deleted = import(&fx, hash, &files).await;

        assert_eq!(videos_in(&fx, "Show Title").len(), 3, "{hash}");
        assert!(fx.source_dir.join(beside).is_file(), "{hash}");
        let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
        let expected = if is_kept { "partial" } else { "move" };
        assert_eq!(mode.as_deref(), Some(expected), "{hash}");
        assert_eq!(deleted.is_empty(), is_kept, "{hash}: {deleted:?}");
    }
}

/// A half episode beside the one episode a grab is for is the download's
/// own, except in a usenet folder every job shares, where it is another
/// job's unless the grab is a pack.
#[tokio::test]
async fn a_half_episode_of_another_usenet_job_does_not_keep_this_one() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["Show Title - 05.mkv", "Show Title - 05.5.mkv"];
    for (hash, protocol, is_batch, is_kept) in [
        ("halfbeside", "torrent", false, true),
        ("SABnzbd_nzo_halfsingle", "usenet", false, false),
        ("SABnzbd_nzo_halfpack", "usenet", true, true),
    ] {
        let fx = seed_import_fixture(hash, "Show Title - 05", &[5], is_batch, &files).await;
        write_sources(&fx, &files);
        removes_what_it_imports(&fx).await;
        let mut client = ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]);
        if protocol == "usenet" {
            client.protocol = "usenet";
        } else {
            client = client.with_files(hash, &files);
        }
        let client = Arc::new(client);
        install_pool(
            &fx.state,
            vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
        )
        .await;

        crate::services::post_processing::run_once(&fx.state).await;

        assert_eq!(videos_in(&fx, "Show Title"), [files[0]], "{hash}");
        assert!(fx.source_dir.join(files[1]).is_file(), "{hash}");
        let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
        let expected = if is_kept { "partial" } else { "move" };
        assert_eq!(mode.as_deref(), Some(expected), "{hash}");
        assert_eq!(client.deleted().is_empty(), is_kept, "{hash}");
    }
}

/// The names of every video below the series' library folder, sorted.
fn names_in(fx: &ImportFixture, folder: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for place in ["Season 01", "Specials"] {
        let dir = fx.media_root.path().join(folder).join(place);
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            names.push(format!("{place}/{}", entry.file_name().to_string_lossy()));
        }
    }
    names.retain(|name| name.ends_with(".mkv"));
    names.sort();
    names
}

/// Trix's pack (nyaa 1809829) grabbed for the first season. `S00E20` is
/// TVDB's number for the first part of "Attack on Titan: Lost Girls", an
/// OVA of three episodes: it is the show's special and no episode 20 there.
#[tokio::test]
async fn a_shows_special_is_not_filed_as_an_episode_of_the_entry_it_names() {
    const PACK: &str = "[Trix] Shingeki no Kyojin (Complete Series + OVAs) [Dual Audio] \
                        (BD 1080p AV1 Opus) | Attack On Titan (AoT) S01-04 + OADs | \
                        L'Attaque des Titans (SnK) VOSTFR (OAV) (Batch)";
    const SHOW: (&str, &str) = ("Shingeki no Kyojin", "Attack on Titan");
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[Trix] Shingeki no Kyojin - AV1/OVAs/[Trix] Shingeki no Kyojin S00E20 - Lost Girls \
         (Part 1) (BD 1080p AV1) [BD2FC806].mkv",
        "[Trix] Shingeki no Kyojin - AV1/Season 1/[Trix] Shingeki no Kyojin S01E08 (08) \
         (BD 1080p AV1) [C84F27F1].mkv",
    ];
    let fx = seed_import_fixture("aotpack", PACK, &[8], true, &files).await;
    let mut lost_girls = relation(
        99634,
        "Shingeki no Kyojin: LOST GIRLS",
        "Attack on Titan: Lost Girls",
        "OVA",
        "SIDE_STORY",
    );
    lost_girls.episodes = Some(3);
    let relations = vec![lost_girls];
    become_entry(&fx, fx.series_id, 16498, SHOW, "TV", 25, 2013, relations).await;
    write_sources(&fx, &files);

    import(&fx, "aotpack", &files).await;

    let landed = names_in(&fx, SHOW.1);
    assert_eq!(landed.len(), 2, "{landed:?}");
    assert!(landed[0].starts_with("Season 01/Attack on Titan - S01E08"));
    assert!(landed[1].starts_with("Specials/Attack on Titan - S00E20"));
    let added = series::get_by_anilist_id(&fx.db, 99634).await.unwrap();
    assert!(added.is_none(), "nothing in the pack is an episode of it");
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
    assert_eq!(mode.as_deref(), Some("hardlink"));
}

/// The same for a web series, whose files the import reads by number
/// whatever their season: the special would be its episode 2, beside the
/// real one. It stays in the download, and the episodes land.
#[tokio::test]
async fn a_web_series_special_named_as_another_entry_stays_in_the_download() {
    const SHOW: (&str, &str) = ("Show Title", "Show Title");
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "Show Title - S00E02 - Lost Harbor (Part 1).mkv",
        "Show Title - S01E01.mkv",
        "Show Title - S01E02.mkv",
        "Show Title - S01E03.mkv",
    ];
    let title = "[Group] Show Title (Season 1 + Specials) [BD 1080p]";
    let fx = seed_import_fixture("onapack", title, &[1, 2, 3], true, &files).await;
    let mut side_story = relation(
        201,
        "Show Title: Lost Harbor",
        "Show Title: Lost Harbor",
        "OVA",
        "SIDE_STORY",
    );
    side_story.episodes = Some(3);
    let relations = vec![side_story];
    become_entry(&fx, fx.series_id, 100, SHOW, "ONA", 12, 2013, relations).await;
    write_sources(&fx, &files);

    let deleted = import(&fx, "onapack", &files).await;

    let mut landed = videos_in(&fx, SHOW.1);
    landed.sort();
    assert_eq!(landed, files[1..]);
    let added = series::get_by_anilist_id(&fx.db, 201).await.unwrap();
    assert!(added.is_none());
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
    assert_eq!(mode.as_deref(), Some("partial"));
    assert_eq!(deleted, Vec::<String>::new());
}

/// neoDESU's pack (AnimeTosho 619195) grabbed for the second season. The
/// film is TVDB's `S00E31`, and the film's own entry has the one episode.
#[tokio::test]
async fn a_film_numbered_as_a_special_goes_to_its_own_entry() {
    const PACK: &str = "[neoDESU] Miss Kobayashi's Dragon Maid [Season 2 + Movie] \
                        [BD 1080p HEVC AV1 OPUS AAC] [Dual Audio] Kobayashi-san Chi no Maid Dragon";
    const SHOW: (&str, &str) = (
        "Kobayashi-san Chi no Maidragon S",
        "Miss Kobayashi's Dragon Maid S",
    );
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // `S00E08` too: past the season's count or within it, the same film.
    for (hash, number) in [("dragonfilm", 31), ("dragonfilmlow", 8)] {
        let files = [
            format!(
                "Specials/Miss Kobayashi's Dragon Maid - S00E{number:02} \
                 [A Lonely Dragon Wants to be Loved].mkv"
            ),
            "Season 2/Miss Kobayashi's Dragon Maid - S02E01.mkv".to_string(),
        ];
        let files = names(&files);
        let fx = seed_import_fixture(hash, PACK, &[1], true, &files).await;
        let film = relation(
            181839,
            "Kobayashi-san Chi no Maidragon: Samishigariya no Ryuu",
            "Miss Kobayashi's Dragon Maid: A lonely dragon wants to be loved",
            "MOVIE",
            "SEQUEL",
        );
        become_entry(&fx, fx.series_id, 107717, SHOW, "TV", 12, 2021, vec![film]).await;
        write_sources(&fx, &files);

        import(&fx, hash, &files).await;

        let film = series::get_by_anilist_id(&fx.db, 181839)
            .await
            .unwrap()
            .expect("the film is added");
        let landed = names_in(&fx, &film.folder_name);
        assert_eq!(landed.len(), 1, "{hash}: {landed:?}");
        assert!(landed[0].contains("S01E01"), "{hash}: {landed:?}");
        assert_eq!(names_in(&fx, SHOW.1).len(), 1, "{hash}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
    }
}

const IRREGULAR_PACK: &str = "[BlackRabbit] The Irregular at Magic High School (2014) - S00 \
                              [Bluray-1080p][Opus 5.1][AV1]";
const IRREGULAR_FILM_FILE: &str = "The Irregular at Magic High School (2014) - S00E08 - The Girl \
                                   Who Summons The Stars [Bluray-1080p][Opus 5.1][AV1]\
                                   -BlackRabbit.mkv";
const IRREGULAR_ARC_FILE: &str = "The Irregular at Magic High School (2014) - S00E09 - The \
                                  Irregular at Magic High School Reminiscence Arc \
                                  [Bluray-1080p][Opus 2.0][Dual Audio][AV1]-BlackRabbit.mkv";
const IRREGULAR_FILM: (&str, &str) = (
    "Mahouka Koukou no Rettousei: Hoshi wo Yobu Shoujo",
    "The Irregular at Magic High School The Movie: The Girl Who Summons the Stars",
);
const IRREGULAR_FILM_DIR: &str =
    "The Irregular at Magic High School The Movie The Girl Who Summons the Stars";

/// A grab for the Irregular at Magic High School film. With `arc`, the
/// film's entry lists the Reminiscence Arc as a relation.
async fn irregular_film_grab(
    hash: &str,
    title: &str,
    episodes: &[i32],
    is_batch: bool,
    files: &[&str],
    arc: bool,
) -> ImportFixture {
    let fx = seed_import_fixture(hash, title, episodes, is_batch, files).await;
    let mut relations = vec![relation(
        20458,
        "Mahouka Koukou no Rettousei",
        "The Irregular at Magic High School",
        "TV",
        "PREQUEL",
    )];
    relations[0].episodes = Some(26);
    if arc {
        relations.push(relation(
            130389,
            "Mahouka Koukou no Rettousei: Tsuioku-hen",
            "The Irregular at Magic High School: Reminiscence Arc",
            "SPECIAL",
            "SIDE_STORY",
        ));
    }
    become_entry(
        &fx,
        fx.series_id,
        21684,
        IRREGULAR_FILM,
        "MOVIE",
        1,
        2017,
        relations,
    )
    .await;
    write_sources(&fx, files);
    fx
}

async fn grab_list(fx: &ImportFixture) -> Vec<i32> {
    let list: String =
        sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
            .bind(fx.grab_id)
            .fetch_one(&fx.db)
            .await
            .unwrap();
    serde_json::from_str(&list).unwrap()
}

/// BlackRabbit's pack (AnimeTosho 693217) grabbed for the film. TVDB has it
/// at 8 among the show's specials, and the film has one episode. The other
/// file is the Reminiscence Arc's, whether or not that entry is known.
#[tokio::test]
async fn a_film_grabbed_for_itself_is_its_episode_1_under_tvdbs_number() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [IRREGULAR_FILM_FILE, IRREGULAR_ARC_FILE];
    for (hash, arc) in [("irregulararc", true), ("irregularonly", false)] {
        let fx = irregular_film_grab(hash, IRREGULAR_PACK, &[1], true, &files, arc).await;

        import(&fx, hash, &files).await;

        assert_eq!(videos_in(&fx, IRREGULAR_FILM_DIR), [IRREGULAR_FILM_FILE]);
        let landed = names_in(&fx, IRREGULAR_FILM_DIR);
        assert!(landed[0].contains("S01E01"), "{hash}: {landed:?}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(grab_list(&fx).await, [1], "{hash}");
        let other = series::get_by_anilist_id(&fx.db, 130389).await.unwrap();
        assert_eq!(other.is_some(), arc);
        if let Some(other) = other {
            assert_eq!(videos_in(&fx, &other.folder_name), [IRREGULAR_ARC_FILE]);
        }
        // Nobody's file stays in the download, and the download with it.
        let mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
        let expected = if arc { "hardlink" } else { "partial" };
        assert_eq!(mode.as_deref(), Some(expected), "{hash}");
    }
}

/// The film's file alone, for a grab that lists TVDB's number (its title's)
/// or the film's one episode (a click on it).
#[tokio::test]
async fn a_lone_special_grabbed_for_a_film_is_the_film() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let bare = "The Irregular at Magic High School (2014) - S00E08 [1080p].mkv";
    for (hash, file, list, is_batch) in [
        ("irregulareight", IRREGULAR_FILM_FILE, &[8][..], false),
        ("irregularone", IRREGULAR_FILM_FILE, &[1], false),
        ("irregularbatch", IRREGULAR_FILM_FILE, &[1], true),
        ("irregularbare", bare, &[1], false),
    ] {
        let title = file.trim_end_matches(".mkv");
        let fx = irregular_film_grab(hash, title, list, is_batch, &[file], true).await;

        import(&fx, hash, &[file]).await;

        let landed = names_in(&fx, IRREGULAR_FILM_DIR);
        assert_eq!(landed.len(), 1, "{hash}: {landed:?}");
        assert!(landed[0].contains("S01E01"), "{hash}: {landed:?}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
    }
}

/// A lone special that says it is another entry's does not take the place of
/// the film on disk. Nor does another show's, a misgrab.
#[tokio::test]
async fn a_lone_special_of_another_name_does_not_replace_the_film() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let stranger = "Other Show - S00E03 [1080p].mkv";
    for (hash, file, title, list) in [
        ("arcnine", IRREGULAR_ARC_FILE, IRREGULAR_PACK, &[9][..]),
        ("arcone", IRREGULAR_ARC_FILE, IRREGULAR_PACK, &[1]),
        ("filmstranger", stranger, IRREGULAR_FILM.1, &[1]),
    ] {
        let fx = irregular_film_grab(hash, title, list, false, &[file], true).await;
        let old = format!("{IRREGULAR_FILM_DIR} - S01E01.mkv");
        write_library_file(&fx, IRREGULAR_FILM_DIR, &old);

        import(&fx, hash, &[file]).await;

        assert!(
            videos_in(&fx, IRREGULAR_FILM_DIR).contains(&OLD_BODY.to_string()),
            "{hash}"
        );
    }
}

/// VARYG numbers both recap films `S06E00`. Behind the number is which one
/// it is, and one that is not the grab's film stays in the download.
#[tokio::test]
async fn an_episode_zero_is_the_film_whose_title_follows_it() {
    const RECAP: [&str; 2] = [
        "BOCCHI THE ROCK S06E00 BOCCHI THE ROCK Recap Part 1 1080p CR WEB-DL AAC2.0 H 264-VARYG",
        "BOCCHI THE ROCK S06E00 BOCCHI THE ROCK Recap Part 2 1080p CR WEB-DL AAC2.0 H 264-VARYG",
    ];
    const SECOND: (&str, &str) = ("Bocchi the Rock! Re:Re:", "BOCCHI THE ROCK! Recap Part 2");
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let zero = "BOCCHI THE ROCK S01E00 1080p CR WEB-DL AAC2.0 H 264-VARYG";
    for (hash, name, is_batch, lands) in [
        ("recaptwo", RECAP[1], false, true),
        ("recaptwobatch", RECAP[1], true, true),
        ("recapone", RECAP[0], false, false),
        ("recapnone", zero, false, false),
    ] {
        let file = format!("{name}.mkv");
        let fx = seed_import_fixture(hash, RECAP[1], &[1], is_batch, &[&file]).await;
        let mut show = relation(
            130003,
            "Bocchi the Rock!",
            "Bocchi the Rock!",
            "TV",
            "PARENT",
        );
        show.episodes = Some(12);
        let first = relation(
            165253,
            "Bocchi the Rock! Re:",
            "BOCCHI THE ROCK! Recap Part 1",
            "MOVIE",
            "PREQUEL",
        );
        become_entry(
            &fx,
            fx.series_id,
            171099,
            SECOND,
            "MOVIE",
            1,
            2024,
            vec![show, first],
        )
        .await;
        write_sources(&fx, &[&file]);

        import(&fx, hash, &[&file]).await;

        let landed = names_in(&fx, SECOND.1);
        let said: Vec<String> =
            sqlx::query_scalar("SELECT detail FROM logs WHERE message LIKE 'Nothing of %'")
                .fetch_all(&fx.db)
                .await
                .unwrap();
        if lands {
            assert_eq!(landed.len(), 1, "{hash}: {landed:?}");
            assert!(landed[0].contains("S01E01"), "{hash}: {landed:?}");
            assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
            assert!(said.is_empty(), "{hash}: {said:?}");
        } else {
            assert_eq!(landed, Vec::<String>::new(), "{hash}");
            assert_eq!(grab_state(&fx, fx.grab_id).await, "pending", "{hash}");
            assert_eq!(said.len(), 1, "{hash}: {said:?}");
            assert!(said[0].contains(&file), "{hash}: {said:?}");
        }
    }
}

/// MoodiSubs' pack (AnimeTosho 685194): the three episodes of Lord of
/// Mysteries Specials are TVDB's `S00E18` to `E20`. With a gap in the run
/// nothing says which episode a file is, and it keeps its number.
#[tokio::test]
async fn an_entrys_run_of_specials_is_its_own_episodes() {
    const PACK: &str = "[MoodiSubs] Lord of Mysteries S00E18-E20 [CR WEB-DL 1440p H.264 E-AC-3] \
                        [Multi-Subs]";
    const SPECIALS: (&str, &str) = ("Guimi Zhi Zhu Specials", "Lord of Mysteries Specials");
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, numbers, expected) in [
        ("mysteries", [18, 19, 20], [1, 2, 3]),
        ("mysteriesgap", [18, 19, 21], [18, 19, 21]),
    ] {
        let titles = [
            "City of Silver",
            "The Marked Hunt (1)",
            "The Marked Hunt (2)",
        ];
        let files: Vec<String> = numbers
            .iter()
            .zip(titles)
            .map(|(n, title)| {
                format!(
                    "[MoodiSubs] Lord of Mysteries - S00E{n} - {title} \
                     (CR WEB-DL 1440p H.264 E-AC-3).mkv"
                )
            })
            .collect();
        let files = names(&files);
        let fx = seed_import_fixture(hash, PACK, &[1, 2, 3], true, &files).await;
        let mut show = relation(
            137667,
            "Guimi Zhi Zhu: Xiaochou Pian",
            "Lord of Mysteries",
            "ONA",
            "PARENT",
        );
        show.episodes = Some(13);
        become_entry(
            &fx,
            fx.series_id,
            199448,
            SPECIALS,
            "ONA",
            3,
            2025,
            vec![show],
        )
        .await;
        write_sources(&fx, &files);

        import(&fx, hash, &files).await;

        let landed = names_in(&fx, SPECIALS.1);
        assert_eq!(landed.len(), 3, "{hash}: {landed:?}");
        for (name, n) in landed.iter().zip(expected) {
            assert!(name.contains(&format!("S01E{n:02}")), "{hash}: {landed:?}");
        }
    }
}

/// Places entries in season 0 of the show `tvdb_id`, each as its AniList id
/// and its numbers there.
async fn specials_on_tvdb(
    tvdb_id: i64,
    entries: &[(i64, std::ops::RangeInclusive<i32>)],
) -> tokio::sync::MutexGuard<'static, ()> {
    let held = placed_on_tvdb(&[]).await;
    let spans: Vec<_> = entries
        .iter()
        .map(|(id, at)| (tvdb_id, 0, *at.start(), *at.end(), *id, 1))
        .collect();
    crate::services::anibridge::add_tvdb_episode_spans_for_tests(&spans).await;
    held
}

/// Records on the grab the episodes a dispatch would.
async fn record_list(fx: &ImportFixture, title: &str, target: GrabFor, is_batch: bool) -> Vec<i32> {
    let series = GrabSeries::load(&fx.db, fx.series_id).await;
    let list = grab_episode_list(title, &series, target, is_batch);
    sqlx::query("UPDATE grabbed_torrents SET episode_numbers = ? WHERE id = ?")
        .bind(serde_json::to_string(&list).unwrap())
        .bind(fx.grab_id)
        .execute(&fx.db)
        .await
        .unwrap();
    list
}

/// A worse file of the film in the library, from a download that seeds.
async fn film_on_disk(fx: &ImportFixture, dir: &str) {
    let title = "[Old] Show Title Movie (DVD 480p)";
    seed_imported_grab(fx, "olddownload", title, &[1], "hardlink").await;
    write_library_file(fx, dir, &format!("{dir} - S01E01.mkv"));
    let was = crate::services::source::classify_release_sync(title, None);
    episode_tags::record_grab(&fx.db, fx.series_id, 1, &was, title, "Old", 13, false)
        .await
        .unwrap();
    episode_tags::mark_completed(&fx.db, fx.series_id, &[1])
        .await
        .unwrap();
}

/// A&C's second film (AnimeTosho 628783), taken for the first. Its name says
/// nothing of which it is, and TVDB has the first at `S00E02`. The second is
/// filed under its number and the first is left alone, whichever way the
/// release was picked. The first film's own release is the first film.
#[tokio::test]
async fn another_film_of_the_show_is_not_the_one_grabbed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _placed = specials_on_tvdb(81797, &[(459, 2..=2), (460, 4..=4), (461, 6..=6)]).await;
    let first = "[A&C] One Piece - S00E02 - Movie 01 (BD 1080p HEVC) [Multi-Subs] [v2]";
    let second = "[A&C] One Piece - S00E04 - Movie 02 (BD 1080p HEVC) [Multi-Subs] [v2]";
    let dir = "ONE PIECE The Movie";
    for (hash, title, target, on_disk, episode) in [
        ("secondfilm", second, GrabFor::Single, false, 4),
        ("secondfilmclicked", second, GrabFor::Episode(1), false, 4),
        ("secondfilmbeside", second, GrabFor::Single, true, 4),
        ("secondfilmpicked", second, GrabFor::Episode(1), true, 4),
        ("firstfilm", first, GrabFor::Single, false, 1),
        ("firstfilmclicked", first, GrabFor::Episode(1), false, 1),
    ] {
        let file = format!("{title}.mkv");
        let fx = seed_import_fixture(hash, title, &[1], false, &[&file]).await;
        let mut show = relation(21, "ONE PIECE", "ONE PIECE", "TV", "PARENT");
        show.episodes = None;
        let sequel = relation(
            460,
            "ONE PIECE: Nejimaki-jima no Bouken",
            "One Piece: Clockwork Island Adventure",
            "MOVIE",
            "SEQUEL",
        );
        let names = ("ONE PIECE (Movie)", "ONE PIECE: The Movie");
        let relations = vec![show, sequel];
        become_entry(&fx, fx.series_id, 459, names, "MOVIE", 1, 2000, relations).await;
        write_sources(&fx, &[&file]);
        if on_disk {
            film_on_disk(&fx, dir).await;
        }
        assert_eq!(
            record_list(&fx, title, target, false).await,
            [episode],
            "{hash}"
        );

        let deleted = import(&fx, hash, &[&file]).await;

        let mut landed = names_in(&fx, dir);
        landed.retain(|name| name.contains(&format!("S01E{episode:02}")));
        assert_eq!(landed.len(), 1, "{hash}: {:?}", names_in(&fx, dir));
        let expected = if on_disk { 2 } else { 1 };
        let held = videos_in(&fx, dir);
        assert_eq!(held.len(), expected, "{hash}: {held:?}");
        assert_eq!(held.contains(&OLD_BODY.to_string()), on_disk, "{hash}");
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
    }
}

/// A pack of films, for one of which a file of it is ticked.
struct Pack {
    hash: &'static str,
    /// The one grabbed for: its AniList id, titles and year.
    film: (i64, &'static str, &'static str, i32),
    format: &'static str,
    /// Its show, and the film after or before it.
    related: [(i64, &'static str, &'static str, &'static str); 2],
    alternate: &'static str,
    title: &'static str,
    own: &'static str,
    others: &'static [&'static str],
}

/// Imports the pack with each file ticked alone, beside a worse file of the
/// film in the library. Another film's file stays in the client, and nothing
/// goes. The film's own replaces it, as episode 1 alone whatever the pack's
/// title counts.
async fn only_its_own_file_replaces_the_film(pack: Pack) {
    const SECOND_ONE_PIECE_DIR: &str = "One Piece_ Clockwork Island Adventure";
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _placed = placed_on_tvdb(&[]).await;
    let files: Vec<&str> = std::iter::once(pack.own)
        .chain(pack.others.iter().copied())
        .collect();
    for ticked in 0..files.len() {
        let case = format!("{}: {}", pack.title, files[ticked]);
        let hash = format!("{}{ticked}", pack.hash);
        let fx = seed_import_fixture(&hash, pack.title, &[1], true, &files).await;
        let (id, romaji, english, year) = pack.film;
        let relations = pack.related.map(|(id, romaji, english, kind)| {
            let format = if kind == "PARENT" { "TV" } else { pack.format };
            let mut entry = relation(id, romaji, english, format, kind);
            // The two halves are of one year.
            entry.season_year = (kind == "PREQUEL").then_some(year);
            if kind == "ALTERNATIVE" {
                (entry.format, entry.episodes) = ("ONA".to_string(), Some(18));
            }
            entry
        });
        let names = (romaji, english);
        become_entry(
            &fx,
            fx.series_id,
            id,
            names,
            pack.format,
            1,
            year,
            relations.to_vec(),
        )
        .await;
        sqlx::query("UPDATE series SET alternate_titles = ? WHERE id = ?")
            .bind(pack.alternate)
            .bind(fx.series_id)
            .execute(&fx.db)
            .await
            .unwrap();
        write_sources(&fx, &files);
        let dir = english.replace(':', "");
        film_on_disk(&fx, &dir).await;
        // The row as the picker's Confirm writes it: the rest has no name.
        let mut kept = vec![String::new(); files.len()];
        kept[ticked] = files[ticked].to_string();
        let series = GrabSeries::load(&fx.db, fx.series_id).await;
        let list = crate::services::grab_commit::committed_episodes(
            &fx.db,
            fx.series_id,
            pack.title,
            &kept,
            &series,
        )
        .await;
        sqlx::query("UPDATE grabbed_torrents SET episode_numbers = ? WHERE id = ?")
            .bind(serde_json::to_string(&list).unwrap())
            .bind(fx.grab_id)
            .execute(&fx.db)
            .await
            .unwrap();
        let client = Arc::new(
            ScriptedClient::new(vec![seeding(&hash, &fx.source_dir)])
                .with_files(&hash, &files)
                .with_only_wanted(&hash, &[ticked]),
        );
        install_pool(&fx.state, vec![(1, client.clone(), true)]).await;

        crate::services::post_processing::run_once(&fx.state).await;

        let on_disk = if ticked == 0 { pack.own } else { OLD_BODY };
        assert_eq!(videos_in(&fx, &dir), [on_disk], "{case}");
        let names = names_in(&fx, &dir);
        assert!(
            names[0].contains("S01E01") && !names[0].contains("S01E01-"),
            "{case}: {names:?}"
        );
        let state = grab_state(&fx, fx.grab_id).await;
        // Auto-expand has the second film's file go to the second film.
        let filed_as_its_own = videos_in(&fx, SECOND_ONE_PIECE_DIR) == [files[ticked]];
        let done = ticked == 0 || filed_as_its_own;
        assert_eq!(state == "imported", done, "{case}: {state}");
        assert_eq!(client.deleted(), Vec::<String>::new(), "{case}");
    }
}

/// nyaa.si 1176800.
#[tokio::test]
async fn another_film_ticked_alone_does_not_replace_the_one_piece_one() {
    only_its_own_file_replaces_the_film(Pack {
        hash: "onepiece",
        film: (459, "ONE PIECE (Movie)", "ONE PIECE: The Movie", 2000),
        format: "MOVIE",
        related: [
            (21, "ONE PIECE", "ONE PIECE", "PARENT"),
            (
                460,
                "ONE PIECE: Nejimaki-jima no Bouken",
                "One Piece: Clockwork Island Adventure",
                "SEQUEL",
            ),
        ],
        alternate: "",
        title: "[Judas] One Piece - Movies 01-06 [BD 1080p][HEVC][x265][10bit][Eng-Subs]",
        own: "[Hakata Ramen] One Piece - Movie 01 - One Piece the Movie.mkv",
        others: &[
            "[Hakata Ramen] One Piece - Movie 02 - Adventures on Clockwork Island.mkv",
            "[Hakata Ramen] One Piece - Movie 04 - The Adventure of Dead End.mkv",
        ],
    })
    .await;
}

/// nyaa.si 405889.
#[tokio::test]
async fn another_film_ticked_alone_does_not_replace_the_inuyasha_one() {
    only_its_own_file_replaces_the_film(Pack {
        hash: "inuyasha",
        film: (
            452,
            "Inuyasha: Toki wo Koeru Omoi",
            "InuYasha the Movie: Affections Touching Across Time",
            2001,
        ),
        format: "MOVIE",
        related: [
            (249, "Inuyasha", "InuYasha", "PARENT"),
            (
                450,
                "Inuyasha: Kagami no Naka no Mugenjo",
                "InuYasha the Movie 2: The Castle Beyond the Looking Glass",
                "SEQUEL",
            ),
        ],
        alternate: "",
        title: "Inuyasha All 4 Movies",
        own: "Inuyasha Movie 1/Inu Yasha Movie 1 - Affections Touching Across Time.mkv",
        others: &[
            "Inuyasha Movie 2/Inuyasha Movie 2.mkv",
            "Inuyasha Movie 3/Inuyasha Movie 3.mkv",
        ],
    })
    .await;
}

/// nyaa.si 1739919.
#[tokio::test]
async fn another_film_ticked_alone_does_not_replace_the_edinburgh_one() {
    only_its_own_file_replaces_the_film(Pack {
        hash: "edinburgh",
        film: (
            141352,
            "Nanatsu no Taizai: Ensa no Edinburgh - Zenpen",
            "The Seven Deadly Sins: Grudge of Edinburgh Part 1",
            2022,
        ),
        format: "ONA",
        related: [
            (
                20789,
                "Nanatsu no Taizai",
                "The Seven Deadly Sins",
                "PARENT",
            ),
            (
                2,
                "Nanatsu no Taizai: Ensa no Edinburgh - Kouhen",
                "The Seven Deadly Sins: Grudge of Edinburgh Part 2",
                "SEQUEL",
            ),
        ],
        alternate: "",
        title: "[Anime Time] The Seven Deadly Sins - Grudge of Edinburgh (Part 01+Part 02) \
        [Dual Audio][1080p][HEVC 10bit x265][Multi Sub] [Batch]",
        own: "[Anime Time] The Seven Deadly Sins - Grudge of Edinburgh Part 01.mkv",
        others: &["[Anime Time] The Seven Deadly Sins - Grudge of Edinburgh Part 02.mkv"],
    })
    .await;
}

/// nyaa.si 2169761.
#[tokio::test]
async fn another_film_ticked_alone_does_not_replace_the_dededede_one() {
    only_its_own_file_replaces_the_film(Pack {
        hash: "dededede",
        film: (
            176218,
            "Dead Dead Demon's Dededededestruction Koushou",
            "Dead Dead Demon's Dededededestruction Koushou",
            2024,
        ),
        format: "MOVIE",
        related: [
            (
                177697,
                "Dead Dead Demon's Dededededestruction",
                "DEAD DEAD DEMONS DEDEDEDE DESTRUCTION",
                "ALTERNATIVE",
            ),
            (
                146609,
                "Dead Dead Demon's Dededededestruction Zenshou",
                "",
                "PREQUEL",
            ),
        ],
        alternate: "Dead Dead Demons Dededede Destruction",
        title: "Dead Dead Demons Dededede Destruction Movies BDRip 1080p AV1 Opus",
        own: "Dead Dead Demons Dededede Destruction Movie 2 BDRip 1080p AV1 Opus.mkv",
        others: &["Dead Dead Demons Dededede Destruction Movie 1 BDRip 1080p AV1 Opus.mkv"],
    })
    .await;
}

/// nyaa.si 1196187.
#[tokio::test]
async fn another_film_ticked_alone_does_not_replace_the_keroro_one() {
    only_its_own_file_replaces_the_film(Pack {
        hash: "keroro",
        film: (
            2407,
            "Keroro Gunsou Movie 1",
            "Sergeant Keroro: The Super Duper Movie",
            2006,
        ),
        format: "MOVIE",
        related: [
            (516, "Keroro Gunsou", "Sgt. Frog", "PARENT"),
            (
                2408,
                "Keroro Gunsou Movie 2: Shinkai no Princess de Arimasu!",
                "Sergeant Keroro: The Super Duper Movie 2",
                "SEQUEL",
            ),
        ],
        alternate: "",
        title: "Keroro Gunsou Movies  1-5",
        own: "Keroro Gunsou Movie 1.mkv",
        others: &["Keroro Gunsou Movie 2.mkv", "Keroro Gunsou Movie 3.mkv"],
    })
    .await;
}

/// What a sibling leaves of a pack is the grabbed film only when something
/// says so. BlackRabbit's pack (AnimeTosho 700561) has Mugen Train under a
/// name no entry goes by, and the third Infinity Castle film has no number on
/// TVDB yet.
#[tokio::test]
async fn a_special_the_other_films_leave_is_not_the_one_grabbed() {
    const PACK: &str = "[BlackRabbit] Demon Slayer - Kimetsu no Yaiba (2019) - S00 \
                        [Bluray-1080p][Opus 5.1][Dual Audio][AV1]";
    const TRAIN: &str = "Demon Slayer - Kimetsu no Yaiba (2019) - S00E02 - Demon Slayer Movie \
                         Mugen Train [Bluray-1080p][Opus 5.1][Dual Audio][AV1]-BlackRabbit.mkv";
    const CASTLE: &str = "Demon Slayer - Kimetsu no Yaiba (2019) - S00E16 - Demon Slayer Kimetsu \
                          no Yaiba Infinity Castle I [WEBDL-1080p][Opus 5.1][Dual Audio][AV1]\
                          -BlackRabbit.mkv";
    const THIRD: &str = "Kimetsu no Yaiba: Mugenjou-hen Movie 3";
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let trains = [(112151, 2..=2), (178788, 16..=16)];
    // Without the mappings nothing says whose it is either.
    for (hash, placed) in [("castlethree", &trains[..]), ("castleunplaced", &[])] {
        let _placed = specials_on_tvdb(348545, placed).await;
        let files = [TRAIN, CASTLE];
        let fx = seed_import_fixture(hash, PACK, &[1], true, &files).await;
        let relations = vec![relation(
            178788,
            "Kimetsu no Yaiba: Mugenjou-hen Movie 1 - Akaza Sairai",
            "Demon Slayer: Kimetsu no Yaiba Infinity Castle",
            "MOVIE",
            "PREQUEL",
        )];
        let names = (THIRD, THIRD);
        become_entry(
            &fx,
            fx.series_id,
            195201,
            names,
            "MOVIE",
            1,
            2029,
            relations,
        )
        .await;
        write_sources(&fx, &files);
        if placed.is_empty() {
            // A franchise is cached until the library changes.
            crate::test_support::seed_series(&fx.db, 900001, "Other Show").await;
        }
        record_list(&fx, PACK, GrabFor::Single, true).await;

        import(&fx, hash, &files).await;

        let landed = names_in(&fx, &THIRD.replace(':', ""));
        assert!(
            !landed.iter().any(|name| name.contains("S01E01")),
            "{hash}: {landed:?}"
        );
    }
}

/// The same with the film on disk: a short that is not it by its number
/// leaves the film and its download.
#[tokio::test]
async fn a_short_the_other_special_leaves_does_not_replace_the_film() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _placed = specials_on_tvdb(278329, &[(21684, 8..=8), (130389, 9..=9)]).await;
    let short = "The Irregular at Magic High School (2014) - S00E05 [Bluray-1080p].mkv";
    let pack = &[short, IRREGULAR_ARC_FILE][..];
    for (hash, files) in [("shortandarc", pack), ("shortalone", &pack[..1])] {
        let fx = irregular_film_grab(hash, IRREGULAR_PACK, &[1], true, files, true).await;
        film_on_disk(&fx, IRREGULAR_FILM_DIR).await;

        let deleted = import(&fx, hash, files).await;

        let held = videos_in(&fx, IRREGULAR_FILM_DIR);
        assert!(held.contains(&OLD_BODY.to_string()), "{hash}: {held:?}");
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
    }
}

/// A pack of films under a shorter name, grabbed whole for the second
/// (AniList 2408). The later films are other entries, not its episodes 2
/// to 4.
#[tokio::test]
async fn a_pack_of_films_gives_the_picked_one_its_own_file_alone() {
    const FILMS: [(i64, &str, &str); 3] = [
        (
            2407,
            "Keroro Gunsou Movie 1",
            "Sergeant Keroro: The Super Duper Movie",
        ),
        (
            2408,
            "Keroro Gunsou Movie 2: Shinkai no Princess de Arimasu!",
            "Sergeant Keroro: The Super Duper Movie 2",
        ),
        (
            5290,
            "Keroro Gunsou Movie 3: Tenkuu Daikessen de Arimasu!",
            "Sergeant Keroro: The Super Duper Movie 3",
        ),
    ];
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files: Vec<String> = (1..=5)
        .map(|n| format!("Keroro Super Duper Movie {n} [1080p] [NETFLIX].mkv"))
        .collect();
    let files = names(&files);
    for (hash, episodes) in [("filmsbatch", &[][..]), ("filmsbatchlist", &[1][..])] {
        let pack = "Keroro Super Duper Movie 1-5 [1080p] [NETFLIX]";
        let fx = seed_import_fixture(hash, pack, episodes, true, &files).await;
        let (id, romaji, english) = FILMS[1];
        let others = vec![
            relation(FILMS[0].0, FILMS[0].1, FILMS[0].2, "MOVIE", "PREQUEL"),
            relation(FILMS[2].0, FILMS[2].1, FILMS[2].2, "MOVIE", "SEQUEL"),
        ];
        let titles = (romaji, english);
        become_entry(&fx, fx.series_id, id, titles, "MOVIE", 1, 2007, others).await;
        write_sources(&fx, &files);

        let deleted = import(&fx, hash, &files).await;

        let folder = english.replace(':', "");
        assert_eq!(videos_in(&fx, &folder), [files[1]], "{hash}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
    }
}
