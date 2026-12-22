//! Whose subtitles are whose in a pack that ships them as files: `run_once`
//! over the file list of a real release, each file with its own name for a
//! body so the library shows which one landed.

use std::path::Path;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::cache_detail;
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason};
use crate::models::metadata_cache;
use crate::services::post_processing;

/// The first season's folder of nyaa 1947160: every episode and every
/// special has its own pair of subtitles, under names that differ in
/// `[01]` / `[SP01]` alone.
const PACK: &str =
    "[Nekomoe kissaten&VCB-Studio] Kage no Jitsuryokusha ni Naritakute! [Ma10p_1080p]";
const SHOW: &str = "[Nekomoe kissaten&VCB-Studio] Kage no Jitsuryokusha ni Naritakute!";
const TAGS: &str = "[Ma10p_1080p][x265_flac]";

fn pack_files() -> Vec<String> {
    let mut files = Vec::new();
    for number in ["01", "02"] {
        for ext in ["JPSC.ass", "JPTC.ass", "mkv"] {
            files.push(format!("{PACK}/SPs/{SHOW} [SP{number}]{TAGS}.{ext}"));
        }
    }
    files.push(format!("{PACK}/SPs/{SHOW} [NCOP01]{TAGS}.mkv"));
    for number in ["01", "02", "03"] {
        for ext in ["JPSC.ass", "JPTC.ass", "mkv"] {
            files.push(format!("{PACK}/{SHOW} [{number}]{TAGS}.{ext}"));
        }
    }
    files
}

async fn pack_grab(hash: &str, mode: &str, files: &[String]) -> ImportFixture {
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    let fx = seed_import_fixture(hash, PACK, &[1, 2, 3], true, &names).await;
    sqlx::query(
        "UPDATE series SET format = 'TV', episodes = 20, \
         title_romaji = 'Kage no Jitsuryokusha ni Naritakute!', \
         title_english = 'The Eminence in Shadow' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE config SET post_processing_mode = ?, import_extra_files = 1, \
         extra_file_extensions = 'srt,ass' WHERE id = 1",
    )
    .bind(mode)
    .execute(&fx.db)
    .await
    .unwrap();
    cache_detail(&fx, 20).await;
    let cached = metadata_cache::get_by_series_id(&fx.db, fx.series_id).await;
    let mut detail = cached.unwrap().unwrap().detail;
    detail.title_romaji = "Kage no Jitsuryokusha ni Naritakute!".to_string();
    detail.title_english = "The Eminence in Shadow".to_string();
    metadata_cache::upsert(&fx.db, fx.series_id, 1, None, &detail)
        .await
        .unwrap();
    for name in files {
        let path = fx.source_dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, name).unwrap();
    }
    fx
}

/// `(file name after the tag, body)` of each subtitle beside `S01E..`.
fn subtitles_of(season_dir: &Path, tag: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = std::fs::read_dir(season_dir)
        .expect("season dir")
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let (_, rest) = name.split_once(tag)?;
            let body = std::fs::read_to_string(e.path()).ok()?;
            let file = body.rsplit('/').next()?.to_string();
            rest.ends_with(".ass").then(|| (rest.to_string(), file))
        })
        .collect();
    found.sort();
    found
}

#[tokio::test]
async fn an_episode_takes_its_own_subtitles_and_not_the_same_numbered_specials() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for mode in ["copy", "move"] {
        let files = pack_files();
        let fx = pack_grab(&format!("packsubs{mode}"), mode, &files).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        let season_dir = fx.media_root.path().join("Show Title").join("Season 01");
        for number in ["01", "02", "03"] {
            assert_eq!(
                subtitles_of(&season_dir, &format!("S01E{number}")),
                [
                    (
                        ".1.ass".to_string(),
                        format!("{SHOW} [{number}]{TAGS}.JPSC.ass")
                    ),
                    (
                        ".2.ass".to_string(),
                        format!("{SHOW} [{number}]{TAGS}.JPTC.ass")
                    ),
                ],
                "episode {number}, {mode}"
            );
        }
        // Move mode takes nothing of the special's out of the download.
        for ext in ["JPSC.ass", "JPTC.ass"] {
            let special = format!("{PACK}/SPs/{SHOW} [SP01]{TAGS}.{ext}");
            assert!(fx.source_dir.join(&special).exists(), "{special}, {mode}");
        }
    }
}
