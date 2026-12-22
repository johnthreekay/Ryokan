//! A pack with a series and its film (`Jujutsu Kaisen S1+0 Movie`),
//! grabbed for the film. Each test drives `run_once` over a real temp
//! filesystem with only the download client mocked.

use std::collections::HashSet;
use std::path::Path;

use crate::models::{episode_tags, grabbed_torrents, metadata_cache, series};
use crate::services::anilist::RelatedEntry;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, cache_detail, grab_state, run_recording_deletes, seed_imported_grab,
};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason};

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
    unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9") };
    let deleted = run_recording_deletes(fx, hash, files).await;
    unsafe { std::env::remove_var("RYOKAN_ANILIST_API_BASE") };
    deleted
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

    unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9") };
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
    unsafe { std::env::remove_var("RYOKAN_ANILIST_API_BASE") };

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
    grabbed_torrents::mark_imported(&fx.db, old).await.unwrap();
    grabbed_torrents::stamp_import_mode(&fx.db, old, "hardlink")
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

        unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9") };
        crate::services::post_processing::run_once(&fx.state).await;
        unsafe { std::env::remove_var("RYOKAN_ANILIST_API_BASE") };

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
