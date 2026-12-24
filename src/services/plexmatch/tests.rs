use super::*;
use crate::models::config::save_config;
use crate::services::anibridge::{
    TEST_CACHE_LOCK, clear_cache_for_tests, seed_tmdb_episode_spans_for_tests,
};
use crate::test_support::{in_memory_pool, seed_series};

const HEAD: &str = "# Written by Ryokan. Changes to this file are overwritten.\n";

fn file(path: &str, first: i32, last: i32) -> HintedFile {
    HintedFile {
        path: path.to_string(),
        first,
        last,
        tagged: None,
    }
}

/// TMDB show 500, as the mappings would have it: a first season (entry
/// 11), a sequel that is season 2 (12), one TMDB counts on inside season
/// 1 (13), one it splits over seasons 3 and 4 (14), an OVA among the
/// specials (15), and one the mappings give two numbers in a season
/// (16).
async fn seed_show() {
    seed_tmdb_episode_spans_for_tests(&[
        (500, 1, 1, 12, 11, 1),
        (500, 2, 1, 13, 12, 1),
        (500, 1, 13, 24, 13, 1),
        (500, 3, 1, 10, 14, 1),
        (500, 4, 1, 5, 14, 11),
        (500, 0, 3, 4, 15, 1),
        (500, 5, 1, 3, 16, 1),
        (500, 5, 2, 4, 16, 1),
    ])
    .await;
}

async fn place(entry: i64) -> TmdbPlace {
    anibridge::tmdb_place(entry, None).await.unwrap().unwrap()
}

#[tokio::test]
async fn a_sequel_names_its_show_and_each_file_its_episode_there() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let files = [
        file("Season 01/Show II - S01E02.mkv", 2, 2),
        file("Season 01/Show II - S01E01.mkv", 1, 1),
    ];
    assert_eq!(
        render(Some(&place(12).await), &files, Some(2019)),
        format!(
            "{HEAD}tmdbid: 500\n\
             ep: S02E01: Season 01/Show II - S01E01.mkv\n\
             ep: S02E02: Season 01/Show II - S01E02.mkv\n"
        )
    );
    // A first season says the same of itself, so a name Plex cannot
    // read is still filed.
    assert_eq!(
        render(
            Some(&place(11).await),
            &[file("[Group] Show - 05.mkv", 5, 5)],
            None
        ),
        format!("{HEAD}tmdbid: 500\nep: S01E05: [Group] Show - 05.mkv\n")
    );
    clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_file_lands_where_tmdb_counts_its_episode() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    // Counted on inside season 1.
    assert_eq!(
        render(Some(&place(13).await), &[file("S01E01.mkv", 1, 1)], None),
        format!("{HEAD}tmdbid: 500\nep: S01E13: S01E01.mkv\n")
    );
    // Split over two seasons, the lines in TMDB's order.
    let split = [
        file("Season 01/S01E11.mkv", 11, 11),
        file("Season 01/S01E10.mkv", 10, 10),
    ];
    assert_eq!(
        render(Some(&place(14).await), &split, None),
        format!(
            "{HEAD}tmdbid: 500\n\
             ep: S03E10: Season 01/S01E10.mkv\n\
             ep: S04E01: Season 01/S01E11.mkv\n"
        )
    );
    clear_cache_for_tests().await;
}

/// All or nothing: one file that cannot be placed takes every line and
/// the show's id with it, leaving the year.
#[tokio::test]
async fn a_series_that_cannot_be_placed_gives_its_year_alone() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let sequel = place(12).await;
    let year_alone = format!("{HEAD}year: 2019\n");
    let unplaced = |place: Option<&TmdbPlace>, files: &[HintedFile]| {
        assert_eq!(render(place, files, Some(2019)), year_alone);
        assert_eq!(render(place, files, None), HEAD);
    };

    // An episode past what TMDB has in the season.
    unplaced(
        Some(&sequel),
        &[file("S01E01.mkv", 1, 1), file("S01E14.mkv", 14, 14)],
    );
    // Two numbers for an episode is no place.
    unplaced(Some(&place(16).await), &[file("a.mkv", 1, 1)]);
    // A place among the show's specials is not one to rely on.
    unplaced(Some(&place(15).await), &[file("OVA 02.mkv", 2, 2)]);
    // A name that would break the line it is written on.
    unplaced(Some(&sequel), &[file("S01E01\n.mkv", 1, 1)]);
    // An entry TMDB has in no show: a film.
    unplaced(None, &[file("S01E01.mkv", 1, 1)]);

    assert!(says_nothing(HEAD));
    assert!(!says_nothing(&year_alone));
    // A year the row does not have is not written.
    assert_eq!(render(None, &[], Some(0)), HEAD);
    // A show with no file yet still says which show it is.
    assert_eq!(
        render(Some(&sequel), &[], Some(2019)),
        format!("{HEAD}tmdbid: 500\n")
    );
    clear_cache_for_tests().await;
}

/// Plex takes one episode from a line, and both from a name it reads
/// itself.
#[tokio::test]
async fn a_file_of_several_episodes_keeps_its_line_only_when_its_name_is_wrong() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let double = |tagged| HintedFile {
        path: "Season 01/Show - S01E01-E02.mkv".to_string(),
        first: 1,
        last: 2,
        tagged,
    };
    // A first season's own name says season 1, episodes 1 and 2.
    assert_eq!(
        render(Some(&place(11).await), &[double(Some((1, 1, 2)))], None),
        format!("{HEAD}tmdbid: 500\n")
    );
    // The same name in a sequel's folder is season 2 to TMDB.
    assert_eq!(
        render(Some(&place(12).await), &[double(Some((1, 1, 2)))], None),
        format!("{HEAD}tmdbid: 500\nep: S02E01-E02: Season 01/Show - S01E01-E02.mkv\n")
    );
    // A name with no season says nothing Plex can be left to read.
    assert_eq!(
        render(Some(&place(11).await), &[double(None)], None),
        format!("{HEAD}tmdbid: 500\nep: S01E01-E02: Season 01/Show - S01E01-E02.mkv\n")
    );
    // One file over the end of a TMDB season has no single place.
    assert_eq!(
        render(
            Some(&place(14).await),
            &[file("S01E10-E11.mkv", 10, 11)],
            None
        ),
        HEAD
    );
    clear_cache_for_tests().await;
}

// ── The file on disk ─────────────────────────────────────────────────

struct Library {
    db: SqlitePool,
    cfg: Config,
    root: tempfile::TempDir,
}

impl Library {
    /// A library whose media server is Plex, with nothing in it.
    async fn new() -> Self {
        let db = in_memory_pool().await;
        let root = tempfile::tempdir().unwrap();
        let cfg = Config {
            media_root: root.path().to_string_lossy().into_owned(),
            media_server_kind: "plex".to_string(),
            ..Config::default()
        };
        save_config(&db, &cfg).await.unwrap();
        Self { db, cfg, root }
    }

    /// A series under its AniList id, in a folder of its title.
    async fn series(&self, anilist_id: i64, title: &str) -> Series {
        let id = seed_series(&self.db, anilist_id, title).await;
        series::get_by_id(&self.db, id).await.unwrap().unwrap()
    }

    fn touch(&self, path: &str) {
        let path = self.root.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"video").unwrap();
    }

    fn read(&self, folder: &str) -> Option<String> {
        std::fs::read_to_string(self.root.path().join(folder).join(FILE_NAME)).ok()
    }
}

#[tokio::test]
async fn the_file_is_written_whole_from_the_folder_and_follows_it() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let lib = Library::new().await;
    let sequel = lib.series(12, "Show II").await;
    lib.touch("Show II/Season 01/Show II - S01E01.mkv");
    lib.touch("Show II/Season 01/Show II - S01E02.strm");
    lib.touch("Show II/[Group] Show II - 03 (1080p).mkv");
    // Not episode files of the series: a special, an extra, a subtitle.
    lib.touch("Show II/Specials/Show II - S00E01.mkv");
    lib.touch("Show II/Season 01/Extras/NCOP1.mkv");
    lib.touch("Show II/Season 01/Show II - S01E01.en.ass");

    assert_eq!(sync(&lib.db, &lib.cfg, &sequel).await, Synced::Written);
    assert_eq!(
        lib.read("Show II").unwrap(),
        format!(
            "{HEAD}tmdbid: 500\n\
             ep: S02E01: Season 01/Show II - S01E01.mkv\n\
             ep: S02E02: Season 01/Show II - S01E02.strm\n\
             ep: S02E03: [Group] Show II - 03 (1080p).mkv\n"
        )
    );
    assert_eq!(sync(&lib.db, &lib.cfg, &sequel).await, Synced::Unchanged);
    assert!(
        !lib.root.path().join("Show II").join(STAGED_NAME).exists(),
        "nothing is left of the staging"
    );

    // An episode deleted, another renamed by an upgrade.
    std::fs::remove_file(
        lib.root
            .path()
            .join("Show II/Season 01/Show II - S01E01.mkv"),
    )
    .unwrap();
    std::fs::rename(
        lib.root
            .path()
            .join("Show II/[Group] Show II - 03 (1080p).mkv"),
        lib.root
            .path()
            .join("Show II/Season 01/Show II - S01E03.mkv"),
    )
    .unwrap();
    assert_eq!(sync_series(&lib.db, sequel.id).await, Synced::Written);
    assert_eq!(
        lib.read("Show II").unwrap(),
        format!(
            "{HEAD}tmdbid: 500\n\
             ep: S02E02: Season 01/Show II - S01E02.strm\n\
             ep: S02E03: Season 01/Show II - S01E03.mkv\n"
        )
    );

    // A file past what TMDB has: every hint goes, the file stays
    // Ryokan's, and comes back whole once the folder can be placed.
    lib.touch("Show II/Season 01/Show II - S01E14.mkv");
    assert_eq!(sync(&lib.db, &lib.cfg, &sequel).await, Synced::Written);
    assert_eq!(lib.read("Show II").unwrap(), HEAD);
    std::fs::remove_file(
        lib.root
            .path()
            .join("Show II/Season 01/Show II - S01E14.mkv"),
    )
    .unwrap();
    assert_eq!(sync(&lib.db, &lib.cfg, &sequel).await, Synced::Written);
    assert!(lib.read("Show II").unwrap().contains("ep: S02E03: "));
    clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_plexmatch_somebody_else_wrote_is_left_as_it_is() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let lib = Library::new().await;
    let sequel = lib.series(12, "Show II").await;
    lib.touch("Show II/Season 01/Show II - S01E01.mkv");
    let own = "tvdbid: 1234\nseason: 2\n";
    std::fs::write(lib.root.path().join("Show II").join(FILE_NAME), own).unwrap();

    assert_eq!(sync(&lib.db, &lib.cfg, &sequel).await, Synced::NotRyokans);
    assert_eq!(lib.read("Show II").unwrap(), own);

    // Nor is a link of that name followed, or replaced.
    #[cfg(unix)]
    {
        let linked = lib.series(13, "Show III").await;
        lib.touch("Show III/S01E01.mkv");
        let elsewhere = lib.root.path().join("elsewhere");
        std::fs::write(&elsewhere, HEAD).unwrap();
        let link = lib.root.path().join("Show III").join(FILE_NAME);
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        assert_eq!(sync(&lib.db, &lib.cfg, &linked).await, Synced::NotRyokans);
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), HEAD);
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    }
    clear_cache_for_tests().await;
}

#[tokio::test]
async fn nothing_is_written_where_there_is_nothing_to_say_or_nowhere_to_say_it() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let lib = Library::new().await;

    // A series with no folder gets none.
    let unplaced = lib.series(12, "Show II").await;
    assert_eq!(sync(&lib.db, &lib.cfg, &unplaced).await, Synced::Skipped);
    assert!(!lib.root.path().join("Show II").exists());

    // A film TMDB has in no show, with no year on record: no file is
    // made to say nothing.
    let film = lib.series(77, "A Film").await;
    lib.touch("A Film/Season 01/A Film - S01E01.mkv");
    assert_eq!(sync(&lib.db, &lib.cfg, &film).await, Synced::Unchanged);
    assert_eq!(lib.read("A Film"), None);
    // Its year, once known, is all it says.
    sqlx::query("UPDATE series SET season_year = 2013 WHERE id = ?")
        .bind(film.id)
        .execute(&lib.db)
        .await
        .unwrap();
    assert_eq!(sync_series(&lib.db, film.id).await, Synced::Written);
    assert_eq!(lib.read("A Film").unwrap(), format!("{HEAD}year: 2013\n"));

    // The mappings not loaded: what they would say is not known, and a
    // file that is there keeps its hints.
    let sequel = lib.series(13, "Show III").await;
    lib.touch("Show III/S01E01.mkv");
    assert_eq!(sync(&lib.db, &lib.cfg, &sequel).await, Synced::Written);
    let written = lib.read("Show III").unwrap();
    clear_cache_for_tests().await;
    lib.touch("Show III/S01E02.mkv");
    assert_eq!(sync(&lib.db, &lib.cfg, &sequel).await, Synced::Skipped);
    assert_eq!(lib.read("Show III").unwrap(), written);
}

/// The Media Server card decides: no `.plexmatch` for Jellyfin or Emby,
/// and none with the switch off, where one that is there stays.
#[tokio::test]
async fn only_plex_with_the_switch_on_gets_the_file() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let lib = Library::new().await;
    let sequel = lib.series(12, "Show II").await;
    lib.touch("Show II/Season 01/Show II - S01E01.mkv");

    for kind in ["jellyfin", "emby"] {
        let cfg = Config {
            media_server_kind: kind.to_string(),
            ..lib.cfg.clone()
        };
        assert_eq!(sync(&lib.db, &cfg, &sequel).await, Synced::Skipped);
    }
    assert_eq!(lib.read("Show II"), None);

    assert_eq!(sync(&lib.db, &lib.cfg, &sequel).await, Synced::Written);
    let written = lib.read("Show II").unwrap();
    let off = Config {
        write_nfo_files: false,
        ..lib.cfg.clone()
    };
    save_config(&lib.db, &off).await.unwrap();
    lib.touch("Show II/Season 01/Show II - S01E02.mkv");
    assert_eq!(sync(&lib.db, &off, &sequel).await, Synced::Skipped);
    assert_eq!(sync_series(&lib.db, sequel.id).await, Synced::Skipped);
    assert_eq!(lib.read("Show II").unwrap(), written);
    clear_cache_for_tests().await;
}

/// A folder that also holds a later season's files (a library kept the
/// way TMDB numbers it) hints only the series' own: the others already
/// say where they belong.
#[tokio::test]
async fn a_later_seasons_file_in_the_folder_gets_no_line() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let lib = Library::new().await;
    let first = lib.series(11, "Show").await;
    lib.touch("Show/Season 01/Show - S01E01.mkv");
    lib.touch("Show/Season 02/Show - S02E01.mkv");

    assert_eq!(sync(&lib.db, &lib.cfg, &first).await, Synced::Written);
    assert_eq!(
        lib.read("Show").unwrap(),
        format!("{HEAD}tmdbid: 500\nep: S01E01: Season 01/Show - S01E01.mkv\n")
    );
    clear_cache_for_tests().await;
}

/// Only a name that says its own place goes without a line. The season of
/// a folder is not in the name, so `Show - 05-06.mkv` keeps its line.
#[tokio::test]
async fn a_folder_s_season_is_no_tag_in_the_name() {
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_show().await;
    let lib = Library::new().await;
    let first = lib.series(11, "Show").await;
    lib.touch("Show/Show Season 1 (2009)/Show - 05-06.mkv");
    lib.touch("Show/Show Season 1 (2009)/Show - S01E07-E08.mkv");

    assert_eq!(sync(&lib.db, &lib.cfg, &first).await, Synced::Written);
    assert_eq!(
        lib.read("Show").unwrap(),
        format!("{HEAD}tmdbid: 500\nep: S01E05-E06: Show Season 1 (2009)/Show - 05-06.mkv\n")
    );
    clear_cache_for_tests().await;
}
