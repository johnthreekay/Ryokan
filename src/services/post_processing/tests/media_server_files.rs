//! The files the media server reads a series by (NFOs, or Plex's
//! `.plexmatch`, per `MetadataFiles`): what an import writes, and what a
//! refresh may write over.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{cached_cover, grab_state};
use super::run_once::{ImportFixture, seed_import_fixture, write_sources};
use crate::models::grabbed_torrents;
use crate::services::anibridge::{
    TEST_CACHE_LOCK, clear_cache_for_tests, seed_tmdb_episode_spans_for_tests,
};
use crate::services::{plexmatch, post_processing};

const FILE: &str = "Show Title - 01.mkv";
const TITLE: &str = "[Group] Show Title - 01 (1080p)";
const PLEX_HEAD: &str = "# Written by Ryokan. Changes to this file are overwritten.\n";

async fn set(fx: &ImportFixture, column: &str, value: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE config SET {column} = ? WHERE id = 1"
    )))
    .bind(value)
    .execute(&fx.db)
    .await
    .unwrap();
}

fn series_dir(fx: &ImportFixture) -> std::path::PathBuf {
    fx.media_root.path().join("Show Title")
}

/// Every file under the series folder, as paths below it, sorted.
fn files_in(fx: &ImportFixture) -> Vec<String> {
    fn walk(dir: &std::path::Path, below: &str, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = format!("{below}{}", entry.file_name().to_string_lossy());
            if entry.path().is_dir() {
                walk(&entry.path(), &format!("{name}/"), out);
            } else {
                out.push(name);
            }
        }
    }
    let mut out = Vec::new();
    walk(&series_dir(fx), "", &mut out);
    out.sort();
    out
}

/// A second grab of the fixture's series, complete in the client.
async fn second_grab(fx: &ImportFixture, hash: &str, episode: i32) {
    use super::import_guards::{ScriptedClient, seeding};
    use super::run_once::install_pool;
    let name = format!("Show Title - {episode:02}.mkv");
    let title = format!("[Group] Show Title - {episode:02} (1080p)");
    let id = grabbed_torrents::record_grab(&fx.db, hash, &title, fx.series_id, &[episode], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&fx.db, id, Some(1))
        .await
        .unwrap();
    write_sources(fx, &[name.as_str()]);
    let client =
        ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]).with_files(hash, &[name.as_str()]);
    install_pool(&fx.state, vec![(1, std::sync::Arc::new(client), true)]).await;
}

/// The switch off: the import lands the episode and its artwork, writes
/// no NFO, and leaves existing ones alone.
#[tokio::test]
async fn an_import_writes_no_nfo_with_the_switch_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("nfooff", TITLE, &[1], false, &[FILE]).await;
    write_sources(&fx, &[FILE]);
    set(&fx, "write_nfo_files", "0").await;
    let cover = cached_cover(&fx, "nfooff").await;
    std::fs::create_dir_all(series_dir(&fx)).unwrap();
    std::fs::write(series_dir(&fx).join("tvshow.nfo"), "an older file").unwrap();

    post_processing::run_once(&fx.state).await;
    let _ = std::fs::remove_file(cover);

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(
        files_in(&fx),
        [
            "Season 01/Show Title - S01E01.mkv",
            "Season 01/folder.jpg",
            "poster.jpg",
            "tvshow.nfo",
        ]
    );
    assert_eq!(
        std::fs::read_to_string(series_dir(&fx).join("tvshow.nfo")).unwrap(),
        "an older file"
    );
}

/// The switch on and the Type at Jellyfin (the default): all three kinds
/// of NFO.
#[tokio::test]
async fn an_import_writes_the_nfos_by_default() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("nfoon", TITLE, &[1], false, &[FILE]).await;
    write_sources(&fx, &[FILE]);

    post_processing::run_once(&fx.state).await;

    assert_eq!(
        files_in(&fx),
        [
            "Season 01/Show Title - S01E01.mkv",
            "Season 01/Show Title - S01E01.nfo",
            "Season 01/season.nfo",
            "tvshow.nfo",
        ]
    );
}

/// Plex reads no NFO: the import writes only its `.plexmatch`. Changing
/// the Type changes what the next import writes, not what is there, and
/// never fails an import.
#[tokio::test]
async fn an_import_for_plex_writes_the_match_file_in_place_of_the_nfos() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = TEST_CACHE_LOCK.lock().await;
    // The fixture's series (AniList 1) is season 2 of TMDB show 500.
    seed_tmdb_episode_spans_for_tests(&[(500, 2, 1, 12, 1, 1)]).await;
    let fx = seed_import_fixture("forplex", TITLE, &[1], false, &[FILE]).await;
    write_sources(&fx, &[FILE]);
    set(&fx, "media_server_kind", "plex").await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(
        files_in(&fx),
        [".plexmatch", "Season 01/Show Title - S01E01.mkv"]
    );
    let first = format!("{PLEX_HEAD}tmdbid: 500\nep: S02E01: Season 01/Show Title - S01E01.mkv\n");
    let read = || std::fs::read_to_string(series_dir(&fx).join(plexmatch::FILE_NAME)).unwrap();
    assert_eq!(read(), first);

    // To Jellyfin: the next import writes NFOs. Plex's file stays.
    set(&fx, "media_server_kind", "jellyfin").await;
    second_grab(&fx, "forjellyfin", 2).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(
        files_in(&fx),
        [
            ".plexmatch",
            "Season 01/Show Title - S01E01.mkv",
            "Season 01/Show Title - S01E02.mkv",
            "Season 01/Show Title - S01E02.nfo",
            "Season 01/season.nfo",
            "tvshow.nfo",
        ]
    );
    assert_eq!(read(), first);

    // And back: the file is brought up to the folder, and no NFO is
    // added for the new episode.
    set(&fx, "media_server_kind", "plex").await;
    second_grab(&fx, "forplexagain", 3).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(
        read(),
        format!(
            "{PLEX_HEAD}tmdbid: 500\n\
             ep: S02E01: Season 01/Show Title - S01E01.mkv\n\
             ep: S02E02: Season 01/Show Title - S01E02.mkv\n\
             ep: S02E03: Season 01/Show Title - S01E03.mkv\n"
        )
    );
    assert!(
        !series_dir(&fx)
            .join("Season 01/Show Title - S01E03.nfo")
            .exists()
    );
    clear_cache_for_tests().await;
}

/// Pictures and NFOs that were in the series' folders before Ryokan (a
/// media server's, a person's own) stay through every import, with the NFO
/// switch on and off.
#[tokio::test]
async fn an_import_leaves_the_pictures_and_nfos_it_did_not_write() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let own = [
        "poster.jpg",
        "tvshow.nfo",
        "Season 01/folder.jpg",
        "Season 01/season.nfo",
    ];
    for (hash, write_nfos) in [("ownfileson", "1"), ("ownfilesoff", "0")] {
        let fx = seed_import_fixture(hash, TITLE, &[1], false, &[FILE]).await;
        write_sources(&fx, &[FILE]);
        set(&fx, "write_nfo_files", write_nfos).await;
        let cover = cached_cover(&fx, hash).await;
        std::fs::create_dir_all(series_dir(&fx).join("Season 01")).unwrap();
        for name in own {
            std::fs::write(series_dir(&fx).join(name), format!("my own {name}")).unwrap();
        }

        post_processing::run_once(&fx.state).await;
        second_grab(&fx, &format!("{hash}2"), 2).await;
        post_processing::run_once(&fx.state).await;
        let _ = std::fs::remove_file(cover);

        assert!(files_in(&fx).contains(&"Season 01/Show Title - S01E02.mkv".to_string()));
        for name in own {
            assert_eq!(
                std::fs::read_to_string(series_dir(&fx).join(name)).unwrap(),
                format!("my own {name}")
            );
        }
    }
}

/// The release is in the library already, with an NFO beside it that a
/// tool of the user's wrote.
#[tokio::test]
async fn an_import_of_a_file_already_there_leaves_the_nfo_beside_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("nfobeside", TITLE, &[1], false, &[FILE]).await;
    write_sources(&fx, &[FILE]);
    let season = series_dir(&fx).join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    std::fs::hard_link(fx.source_dir.join(FILE), season.join(FILE)).unwrap();
    let nfo = season.join(FILE).with_extension("nfo");
    std::fs::write(&nfo, "my own").unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(std::fs::read_to_string(&nfo).unwrap(), "my own");
}

// ── A series already in the library, refreshed ───────────────────────

/// A library series with one imported episode, so its NFOs are Ryokan's.
async fn imported_series(hash: &str) -> ImportFixture {
    let fx = seed_import_fixture(hash, TITLE, &[1], false, &[FILE]).await;
    write_sources(&fx, &[FILE]);
    post_processing::run_once(&fx.state).await;
    assert!(series_dir(&fx).join("tvshow.nfo").is_file());
    fx
}

#[cfg(unix)]
fn inode(path: &std::path::Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().ino()
}

/// A refresh rewrites the two series NFOs, and touches neither when it
/// would write the same.
#[tokio::test]
async fn a_refresh_rewrites_ryokans_nfos_only_when_they_changed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = imported_series("refreshed").await;
    let tvshow = series_dir(&fx).join("tvshow.nfo");
    let season = series_dir(&fx).join("Season 01/season.nfo");
    let before = files_in(&fx);

    #[cfg(unix)]
    let untouched = (inode(&tvshow), inode(&season));
    post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
        .await
        .unwrap();
    #[cfg(unix)]
    assert_eq!((inode(&tvshow), inode(&season)), untouched);
    assert_eq!(files_in(&fx), before, "nothing staged is left behind");

    sqlx::query(
        "UPDATE series SET status = 'FINISHED', title_english = 'Another Name' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
        .await
        .unwrap();
    let text = std::fs::read_to_string(&tvshow).unwrap();
    assert!(text.contains("<status>Ended</status>"), "{text}");
    assert!(text.contains("<title>Another Name</title>"), "{text}");
    assert!(
        std::fs::read_to_string(&season)
            .unwrap()
            .contains("<title>Another Name</title>")
    );
    assert_eq!(files_in(&fx), before);
}

/// A `tvshow.nfo` Ryokan didn't write is not replaced by a refresh.
#[tokio::test]
async fn a_refresh_leaves_an_nfo_ryokan_did_not_write() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = imported_series("notours").await;
    let tvshow = series_dir(&fx).join("tvshow.nfo");
    let ryokans = std::fs::read_to_string(&tvshow).unwrap();
    sqlx::query("UPDATE series SET status = 'FINISHED' WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    let before = files_in(&fx);

    let others = [
        // Jellyfin's own NFO saver.
        "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n<tvshow>\n  <plot>x</plot>\n  \
         <lockdata>false</lockdata>\n  <anilistid>1</anilistid>\n</tvshow>\n"
            .to_string(),
        // Ryokan's shape for another series: a folder two shows were
        // pointed at, or a file copied over.
        ryokans.replace(">1</uniqueid>", ">2</uniqueid>"),
        "by hand".to_string(),
    ];
    for other in others {
        std::fs::write(&tvshow, &other).unwrap();
        post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&tvshow).unwrap(), other);
        assert_eq!(files_in(&fx), before);
    }

    // Ryokan's own, from before the refresh: replaced.
    std::fs::write(&tvshow, &ryokans).unwrap();
    post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
        .await
        .unwrap();
    assert!(
        std::fs::read_to_string(&tvshow)
            .unwrap()
            .contains("<status>Ended</status>")
    );
}

/// A refresh makes no folder: not a series folder for a show with no
/// files, and not a season folder in a library kept flat.
#[tokio::test]
async fn a_refresh_creates_no_folder_and_copies_no_artwork() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("nofolder", TITLE, &[1], false, &[FILE]).await;
    let cover = cached_cover(&fx, "nofolder").await;

    post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
        .await
        .unwrap();
    assert!(!series_dir(&fx).exists(), "a folder was made for the show");

    // A flat library: the show's NFO is written where there was none,
    // the season's is not, and the cached cover is not copied in.
    std::fs::create_dir_all(series_dir(&fx)).unwrap();
    std::fs::write(series_dir(&fx).join("Show Title - 01.mkv"), b"video").unwrap();
    post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
        .await
        .unwrap();
    let _ = std::fs::remove_file(cover);
    assert_eq!(files_in(&fx), ["Show Title - 01.mkv", "tvshow.nfo"]);
    let text = std::fs::read_to_string(series_dir(&fx).join("tvshow.nfo")).unwrap();
    assert!(!text.contains("<art>"), "{text}");

    // The NFO names the pictures that are in the folder.
    std::fs::write(series_dir(&fx).join("poster.jpg"), b"jpg").unwrap();
    post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
        .await
        .unwrap();
    let text = std::fs::read_to_string(series_dir(&fx).join("tvshow.nfo")).unwrap();
    assert!(text.contains("<poster>poster.jpg</poster>"), "{text}");
}

/// With the switch off a refresh writes nothing, and with the Type at
/// Plex it writes Plex's file and leaves the NFOs alone.
#[tokio::test]
async fn a_refresh_follows_the_switch_and_the_type() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = TEST_CACHE_LOCK.lock().await;
    seed_tmdb_episode_spans_for_tests(&[(500, 2, 1, 12, 1, 1)]).await;
    let fx = imported_series("followed").await;
    let tvshow = series_dir(&fx).join("tvshow.nfo");
    let written = std::fs::read_to_string(&tvshow).unwrap();
    sqlx::query("UPDATE series SET status = 'FINISHED' WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    let before = files_in(&fx);

    set(&fx, "write_nfo_files", "0").await;
    post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&tvshow).unwrap(), written);
    assert_eq!(files_in(&fx), before);

    set(&fx, "write_nfo_files", "1").await;
    set(&fx, "media_server_kind", "plex").await;
    post_processing::refresh_series_sidecars(&fx.state, fx.series_id)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&tvshow).unwrap(), written);
    assert_eq!(
        std::fs::read_to_string(series_dir(&fx).join(plexmatch::FILE_NAME)).unwrap(),
        format!("{PLEX_HEAD}tmdbid: 500\nep: S02E01: Season 01/Show Title - S01E01.mkv\n")
    );
    clear_cache_for_tests().await;
}
