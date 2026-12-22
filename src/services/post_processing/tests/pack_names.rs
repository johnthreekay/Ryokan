//! A pack of several seasons, each numbered from 1, where only a file's name
//! says which season it is. The files are those of `[Anime Time] Okusama Ga
//! Seitokaichou! [S1+S2+OVA]`, whose second season differs from the first by
//! punctuation alone.

use std::path::Path;
use std::sync::Arc;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, ScriptedClient, cache_detail, done_file, landed, seeding, write_library_episode,
};
use super::pack_corpus::close_providers;
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, state_and_reason};
use crate::models::{grabbed_torrents, metadata_cache};
use crate::services::anilist::RelatedEntry;
use crate::services::download_client::DownloadClient;
use crate::services::post_processing;

const PACK: &str = "[Anime Time] Okusama Ga Seitokaichou! [S1+S2+OVA][Uncensored][BD][1080p][HEVC 10bit x265][AAC][Eng Sub]";
const FIRST: (i64, &str) = (20984, "Okusama ga Seitokaichou!");
const OVA: (i64, &str) = (900_001, "Okusama ga Seitokaichou! OVA");
const SECOND: (i64, &str) = (21610, "Okusama ga Seitokaichou!+!");

fn pack_files() -> Vec<String> {
    let run = |season: &str, name: &str| -> Vec<String> {
        (1..=12)
            .map(|n| format!("{season}/{name} - {n:02}.mkv"))
            .collect()
    };
    let mut files = run("S1", "Okusama Ga Seitokaichou!");
    files.push("S1/OVA/Okusama Ga Seitokaichou! - Ova.mkv".to_string());
    files.extend(run("S2", "Okusama Ga Seitokaichou!+!"));
    files
}

fn is_second(name: &str) -> bool {
    name.starts_with("S2/")
}

/// The pack downloaded for the first season, with the files `wanted` ticked
/// and each holding its own name. AniList has the OVA between the seasons, so
/// the first season's own relations do not list the second.
async fn grabbed_for_the_first_season(
    hash: &str,
    wanted: fn(&str) -> bool,
) -> (ImportFixture, Arc<ScriptedClient>) {
    close_providers();
    let files = pack_files();
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    let episodes: Vec<i32> = (1..=12).collect();
    let fx = seed_import_fixture(hash, PACK, &episodes, true, &names).await;
    sqlx::query(
        "UPDATE series SET anilist_id = ?, title_romaji = ?, format = 'TV', episodes = 12, \
         status = 'FINISHED', cumulative_offset_known = 1 WHERE id = ?",
    )
    .bind(FIRST.0)
    .bind(FIRST.1)
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    for ((from, _), (to, title), relation, format, episodes) in [
        (FIRST, OVA, "SEQUEL", "OVA", 1),
        (OVA, SECOND, "SEQUEL", "TV", 12),
        (SECOND, OVA, "PREQUEL", "OVA", 1),
    ] {
        sqlx::query(
            "INSERT INTO provider_relations_cache (provider_id, related_provider_id, \
             title_romaji, relation_type, format, episodes, media_type) \
             VALUES (?, ?, ?, ?, ?, ?, 'ANIME')",
        )
        .bind(from)
        .bind(to)
        .bind(title)
        .bind(relation)
        .bind(format)
        .bind(episodes)
        .execute(&fx.db)
        .await
        .unwrap();
    }
    cache_detail(&fx, 12).await;
    let mut detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap()
        .detail;
    detail.id = FIRST.0;
    detail.title_romaji = FIRST.1.to_string();
    detail.title_english = "My Wife is the Student Council President".to_string();
    detail.relations = vec![RelatedEntry {
        id: OVA.0,
        id_mal: None,
        title_romaji: OVA.1.to_string(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "OVA".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(1),
        relation_type: "SEQUEL".to_string(),
        season_year: Some(2015),
        media_type: "ANIME".to_string(),
    }];
    metadata_cache::upsert(&fx.db, fx.series_id, FIRST.0, None, &detail)
        .await
        .unwrap();

    for name in files.iter().filter(|name| wanted(name)) {
        let path = fx.source_dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, name).unwrap();
    }
    let listed = files
        .iter()
        .map(|name| crate::services::download_client::DownloadFile {
            wanted: wanted(name),
            ..done_file(name)
        })
        .collect();
    let client = Arc::new(
        ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]).with_file_list(hash, listed),
    );
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    (fx, client)
}

async fn add_second_season(fx: &ImportFixture) -> i64 {
    let id = crate::test_support::seed_series(&fx.db, SECOND.0, "Second Season").await;
    sqlx::query(
        "UPDATE series SET title_romaji = ?, format = 'TV', episodes = 12, \
         status = 'FINISHED', cumulative_prior_episodes = 12, cumulative_offset_known = 1 \
         WHERE id = ?",
    )
    .bind(SECOND.1)
    .bind(id)
    .execute(&fx.db)
    .await
    .unwrap();
    id
}

/// What each episode file of a series folder holds, in episode order.
fn bodies(fx: &ImportFixture, folder: &str) -> Vec<String> {
    let season: &Path = &fx.media_root.path().join(folder).join("Season 01");
    let mut paths: Vec<_> = std::fs::read_dir(season)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "mkv"))
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect()
}

fn of_season(season: &str) -> Vec<String> {
    pack_files()
        .into_iter()
        .filter(|name| name.starts_with(season) && !name.contains("/OVA/"))
        .collect()
}

#[tokio::test]
async fn a_pack_whose_names_alone_tell_two_seasons_apart_lands_in_both() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = grabbed_for_the_first_season("bothseasons", |_| true).await;
    add_second_season(&fx).await;
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(bodies(&fx, "Show Title"), of_season("S1/"));
    assert_eq!(bodies(&fx, "Second Season"), of_season("S2/"));
    assert_eq!(client.deleted(), Vec::<String>::new());
}

/// Only the second season's files ticked in the picker, from the first
/// season's page.
#[tokio::test]
async fn the_second_seasons_files_ticked_alone_leave_the_first_season_as_it_is() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = grabbed_for_the_first_season("secondonly", is_second).await;
    let second = add_second_season(&fx).await;
    write_library_episode(&fx, 1);
    write_library_episode(&fx, 2);
    // The picker read the ticked files as the first season's own.
    fx.seed_grab_tags(PACK, &(1..=12).collect::<Vec<_>>()).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(bodies(&fx, "Show Title"), [OLD_BODY, OLD_BODY]);
    assert_eq!(bodies(&fx, "Second Season"), of_season("S2/"));
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(client.deleted(), Vec::<String>::new());
    assert!(
        fx.tag_states().await.iter().all(|(_, s)| s != "grabbed"),
        "the first season still reads as downloading: {:?}",
        fx.tag_states().await
    );
    let feeds = |series_id, episode| {
        let db = fx.db.clone();
        async move {
            !grabbed_torrents::find_imported_for_episode(&db, series_id, episode)
                .await
                .unwrap()
                .is_empty()
        }
    };
    assert!(!feeds(fx.series_id, 1).await, "the pack holds none of it");
    assert!(feeds(second, 1).await);
}

/// With no series to file them under, the second season's files stay in the
/// download.
#[tokio::test]
async fn files_of_a_season_nothing_can_take_are_left_in_the_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, wanted) in [
        ("nosecond", is_second as fn(&str) -> bool),
        ("nosecondall", |_: &str| true),
    ] {
        let (fx, client) = grabbed_for_the_first_season(hash, wanted).await;
        write_library_episode(&fx, 1);

        post_processing::run_once(&fx.state).await;

        let landed_files = landed(&fx);
        let held = bodies(&fx, "Show Title");
        assert!(held.iter().all(|body| !is_second(body)), "{held:?}");
        if hash == "nosecond" {
            assert_eq!(landed_files, ["Show Title - S01E01.mkv"]);
            assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
        } else {
            assert_eq!(held, of_season("S1/"));
            assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        }
        assert_eq!(client.deleted(), Vec::<String>::new());
        assert!(fx.source_dir.join(&of_season("S2/")[0]).exists());
    }
}

/// The pack was picked for the first season. The second season's pinned file
/// is not the pick's to replace.
#[tokio::test]
async fn a_persons_pack_leaves_a_pinned_file_of_the_other_season() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = grabbed_for_the_first_season("pinnedsecond", |_| true).await;
    let second = add_second_season(&fx).await;
    let season = fx.media_root.path().join("Second Season/Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let pinned = season.join("Second Season - S01E01.mkv");
    std::fs::write(&pinned, OLD_BODY).unwrap();
    crate::models::episode_tags::set_manual_override(
        &fx.db, second, 1, "BluRay", "1080p", false, false, "",
    )
    .await
    .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(bodies(&fx, "Show Title"), of_season("S1/"));
    assert_eq!(std::fs::read_to_string(&pinned).unwrap(), OLD_BODY);
    let mut held = bodies(&fx, "Second Season");
    held.retain(|body| body != OLD_BODY);
    assert_eq!(held, of_season("S2/")[1..]);
    assert_eq!(client.deleted(), Vec::<String>::new());
    // The library has that episode already, so nothing failed.
    let failed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM episode_grab_history WHERE series_id = ? AND state = 'failed'",
    )
    .bind(second)
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(failed, 0);
}
