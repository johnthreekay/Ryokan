//! A film's download holding more videos than the film: `run_once` over the
//! file lists of real releases, each file with a body of its own so the
//! library shows which one landed.

use std::sync::Arc;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, ScriptedClient, cache_detail, library_bodies, seeding, write_library_episode,
};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, state_and_reason};
use crate::models::metadata_cache;
use crate::services::download_client::DownloadClient;
use crate::services::post_processing;

const FILM: &str = "the film";

/// `[DmonHiro] Youjo Senki - The Movie (BD,720p)`, nyaa 1176419.
const YOUJO_SENKI: &[&str] = &[
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Bluray Extras/Movie Theater Behavior Instructions.mkv",
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Bluray Extras/Preview 1.mkv",
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Bluray Extras/Preview 2.mkv",
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Bluray Extras/Preview 3.mkv",
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Bluray Extras/Preview 4.mkv",
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Bluray Extras/Preview 5.mkv",
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Bluray Scans/1 Front Cover.jpg",
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Youjo Senki - The Movie.ass",
    "[DmonHiro] Youjo Senki - The Movie (BD,720p)/Youjo Senki - The Movie.mkv",
];
const YOUJO_SENKI_NAMES: [&str; 3] = [
    "Youjo Senki Movie",
    "Saga of Tanya the Evil - the Movie -",
    "",
];

/// A finished grab of `title` for a film, `film` being the file that is it.
/// Its AniList details are cached, with no relations.
async fn film_grab(
    hash: &str,
    title: &str,
    [romaji, english, native]: [&str; 3],
    is_batch: bool,
    files: &[&str],
    film: &str,
) -> ImportFixture {
    let fx = seed_import_fixture(hash, title, &[1], is_batch, files).await;
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', episodes = 1, title_romaji = ?, title_english = ?, \
         title_native = ? WHERE id = ?",
    )
    .bind(romaji)
    .bind(english)
    .bind(native)
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    cache_detail(&fx, 1).await;
    let cached = metadata_cache::get_by_series_id(&fx.db, fx.series_id).await;
    let mut detail = cached.unwrap().unwrap().detail;
    detail.title_romaji = romaji.to_string();
    detail.title_english = english.to_string();
    detail.title_native = native.to_string();
    detail.format = "MOVIE".to_string();
    metadata_cache::upsert(&fx.db, fx.series_id, 1, None, &detail)
        .await
        .unwrap();
    for name in files {
        let path = fx.source_dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = if name.ends_with(film) { FILM } else { name };
        std::fs::write(path, body).unwrap();
    }
    sized_client(&fx, hash, files, film).await;
    fx
}

/// Gives the fixture a client that lists `film` as the biggest file.
async fn sized_client(
    fx: &ImportFixture,
    hash: &str,
    files: &[&str],
    film: &str,
) -> Arc<ScriptedClient> {
    let sized: Vec<(&str, i64)> = files
        .iter()
        .map(|name| (*name, if name.ends_with(film) { 4_000 } else { 100 }))
        .collect();
    let client = Arc::new(
        ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]).with_sized_files(hash, &sized),
    );
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    client
}

async fn import_mode(fx: &ImportFixture) -> String {
    sqlx::query_scalar("SELECT import_mode FROM grabbed_torrents WHERE id = ?")
        .bind(fx.grab_id)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_film_with_its_discs_extras_is_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for is_batch in [false, true] {
        let fx = film_grab(
            &format!("filmextras{is_batch}"),
            "[DmonHiro] Youjo Senki - The Movie (BD,720p)",
            YOUJO_SENKI_NAMES,
            is_batch,
            YOUJO_SENKI,
            "Youjo Senki - The Movie.mkv",
        )
        .await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(library_bodies(&fx), [FILM], "is_batch={is_batch}");
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(import_mode(&fx).await, "hardlink");
    }
}

/// The extras lie beside the film, and the film's name counts the
/// franchise's films (nyaa 1026766).
#[tokio::test]
async fn a_numbered_film_with_its_credits_beside_it_is_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = film_grab(
        "filmnumbered",
        "Crayon Shin-chan - Movie 23 - Japanese with official English subtitles [BD][1080p][ATTKC]",
        [
            "Crayon Shin-chan: Ora no Hikkoshi Monogatari - Saboten Daishuugeki",
            "Crayon Shin-chan: My Moving Story! Cactus Large Attack!",
            "",
        ],
        false,
        &[
            "Crayon Shin-chan - Movie 23 [BD][1080p][ATTKC]/Crayon Shin-chan - Movie 23 - Teaser [BD][1080p][ATTKC][FE40E280].mkv",
            "Crayon Shin-chan - Movie 23 [BD][1080p][ATTKC]/Crayon Shin-chan - Movie 23 - Textless Ending [BD][1080p][ATTKC][20D21BD2].mkv",
            "Crayon Shin-chan - Movie 23 [BD][1080p][ATTKC]/Crayon Shin-chan - Movie 23 - Textless Opening [BD][1080p][ATTKC][4D5287E0].mkv",
            "Crayon Shin-chan - Movie 23 [BD][1080p][ATTKC]/Crayon Shin-chan - Movie 23 [BD][1080p][ATTKC][CCF9B4C0].mkv",
        ],
        "[CCF9B4C0].mkv",
    )
    .await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(library_bodies(&fx), [FILM]);
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
}

/// Extras no word gives away, in a folder below the film and named after it
/// (the AnimeTosho corpus, 579500). They stay in the download, so moving
/// the film out must not delete it.
#[tokio::test]
async fn the_film_is_the_one_above_the_folders_and_the_rest_is_kept() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let interview =
        "SPs/[VCB-Studio] Mobile Suit Gundam Seed Freedom [IV01][Ma10p_1080p][x265_aac].mkv";
    let fx = film_grab(
        "filmabove",
        "[VCB-Studio] Mobile Suit Gundam Seed Freedom 10-bit 1080p HEVC BDRip [MOVIE Fin]",
        [
            "Kidou Senshi Gundam SEED FREEDOM",
            "Mobile Suit Gundam SEED FREEDOM",
            "",
        ],
        false,
        &[
            interview,
            "SPs/[VCB-Studio] Mobile Suit Gundam Seed Freedom [Seed Special Digest][Ma10p_1080p][x265_flac].mkv",
            "[VCB-Studio] Mobile Suit Gundam Seed Freedom [Ma10p_1080p][x265_flac].mkv",
        ],
        "Freedom [Ma10p_1080p][x265_flac].mkv",
    )
    .await;
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(library_bodies(&fx), [FILM]);
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(import_mode(&fx).await, "partial");
    assert!(fx.source_dir.join(interview).exists());
}

/// Two cuts side by side (the AnimeTosho corpus, 689899): nothing says
/// which one is meant, so the film on disk stays.
#[tokio::test]
async fn two_films_side_by_side_replace_nothing() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[Beatrice-Raws] Mononoke Hime (Princess Mononoke) [DCPrip bt709 ver 1998x1080 HEVC TrueHD].mkv",
        "[Beatrice-Raws] Mononoke Hime (Princess Mononoke) [DCPrip bt2020 ver 1998x1080 HEVC TrueHD].mkv",
    ];
    let fx = film_grab(
        "filmtwice",
        "[Beatrice-Raws] Mononoke Hime (Princess Mononoke) [DCPrip 1998x1080 HEVC TrueHD]",
        ["Mononoke-hime", "Princess Mononoke", ""],
        false,
        &files,
        "none of them",
    )
    .await;
    write_library_episode(&fx, 1);

    post_processing::run_once(&fx.state).await;

    assert_eq!(library_bodies(&fx), [OLD_BODY]);
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
}

/// The same shape grabbed for a series: its one unnumbered video is no
/// episode anybody named.
#[tokio::test]
async fn a_series_takes_no_unnumbered_video_for_its_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = film_grab(
        "filmforseries",
        "[DmonHiro] Youjo Senki - The Movie (BD,720p)",
        YOUJO_SENKI_NAMES,
        true,
        YOUJO_SENKI,
        "Youjo Senki - The Movie.mkv",
    )
    .await;
    sqlx::query("UPDATE series SET format = 'TV', episodes = 12 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    write_library_episode(&fx, 1);

    post_processing::run_once(&fx.state).await;

    assert_eq!(library_bodies(&fx), [OLD_BODY]);
}

/// `[Orphan] Waza no Tabibito v2 (DVD)` (the AnimeTosho corpus, 698797).
const ORPHAN: &[&str] = &[
    "[Orphan] Waza no Tabibito Extra 01 - Characters (DVD) [78D75180].mkv",
    "[Orphan] Waza no Tabibito Extra 02 - Setting (DVD) [A26E271F].mkv",
    "[Orphan] Waza no Tabibito Extra 03 - Promos (DVD) [587E4C7A].mkv",
    "[Orphan] Waza no Tabibito v2 (DVD) [291117F7].mkv",
];
const ORPHAN_FILM: &str = "v2 (DVD) [291117F7].mkv";

/// The extras count themselves, and `01` is no episode of the film (698797
/// and 444489 of the AnimeTosho corpus). They stay in the download.
#[tokio::test]
async fn a_film_beside_numbered_extras_is_the_one_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let deep_sea: &[&str] = &[
        "PV/[DBD-Raws][深海][PV][01][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        "[DBD-Raws][深海][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        "menu/[DBD-Raws][深海][menu][1080P][BDRip][HEVC-10bit][AC3].mkv",
        "幕后纪录片/[DBD-Raws][深海][幕后纪录片][01][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        "幕后纪录片/[DBD-Raws][深海][幕后纪录片][02][1080P][BDRip][HEVC-10bit][FLAC].mkv",
    ];
    for (hash, title, names, files, film) in [
        (
            "orphan",
            "[Orphan] Waza no Tabibito v2 (DVD)",
            ["Waza no Tabibito", "", ""],
            ORPHAN,
            ORPHAN_FILM,
        ),
        (
            "deepsea",
            "[DBD-Raws][深海/Deep Sea][正片+幕后纪录][1080P][BDRip][HEVC-10bit][简繁外挂][FLAC][MKV]",
            ["Shenhai", "", "深海"],
            deep_sea,
            "[DBD-Raws][深海][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        ),
    ] {
        for is_batch in [false, true] {
            let fx = film_grab(
                &format!("{hash}{is_batch}"),
                title,
                names,
                is_batch,
                files,
                film,
            )
            .await;

            post_processing::run_once(&fx.state).await;

            assert_eq!(library_bodies(&fx), [FILM], "{hash} is_batch={is_batch}");
            assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
            assert_eq!(import_mode(&fx).await, "partial");
        }
    }
}

/// Move mode takes a download out of the client once it is imported whole.
#[tokio::test]
async fn moving_a_film_out_keeps_its_numbered_extras_in_the_client() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = film_grab(
        "orphanmove",
        "[Orphan] Waza no Tabibito v2 (DVD)",
        ["Waza no Tabibito", "", ""],
        false,
        ORPHAN,
        ORPHAN_FILM,
    )
    .await;
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    let client = sized_client(&fx, "orphanmove", ORPHAN, ORPHAN_FILM).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(library_bodies(&fx), [FILM]);
    assert_eq!(client.deleted(), Vec::<String>::new());
    assert!(fx.source_dir.join(ORPHAN[0]).exists());
}

/// The film is found by its name, and another work beside it has no number
/// to be left behind by (the AnimeTosho corpus, Asagao to Kase-san.).
#[tokio::test]
async fn moving_a_film_out_keeps_the_other_work_in_the_client() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[Airota&VCB-Studio] Asagao to Kase-san. [Ma10p_1080p]/[Airota&VCB-Studio] Asagao to Kase-san. [Ma10p_1080p][x265_flac].mkv",
        "[VCB-Studio] Kimi no Hikari ~Asagao to Kase-san.~ [Ma10p_1080p]/[VCB-Studio] Kimi no Hikari ~Asagao to Kase-san.~ [Ma10p_1080p][x265_flac].mkv",
    ];
    let fx = film_grab(
        "kasemove",
        "[Airota&VCB-Studio] Asagao to Kase-san. 10-bit 1080p HEVC BDRip [OVA Fin]",
        ["Asagao to Kase-san.", "Kase-san and Morning Glories", ""],
        false,
        &files,
        files[0],
    )
    .await;
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    let client = sized_client(&fx, "kasemove", &files, files[0]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(library_bodies(&fx), [FILM]);
    assert_eq!(client.deleted(), Vec::<String>::new());
    assert!(fx.source_dir.join(files[1]).exists());
}

/// `[Rurōni] Made in Abyss ։ Dawn of the Deep Soul` (the AnimeTosho corpus,
/// 392342).
const RURONI: &[&str] = &[
    "[Rurōni] Made in Abyss ։ Dawn of the Deep Soul (ITA BD 1080p - 5.1ch Dual Audio).mkv",
    "[Rurōni] Made in Abyss ։ Dawn of the Deep Soul - BD Menu.mkv",
    "[Rurōni] Marulk-chan no Nichijou - 1. Please.mkv",
    "[Rurōni] Marulk-chan no Nichijou - 2. Errand.mkv",
];
const RURONI_TITLE: &str =
    "[Rurōni] Made in Abyss ։ Dawn of the Deep Soul (ITA BD 1080p - 5.1ch Dual Audio)";
const RURONI_NAMES: [&str; 3] = [
    "Made in Abyss: Fukaki Tamashii no Reimei",
    "Made in Abyss: Dawn of the Deep Soul",
    "",
];

/// The `5.1ch` in the film's name is no episode 5, so the film is told by its
/// name and the numbered shorts beside it are left.
#[tokio::test]
async fn a_film_with_its_channels_in_its_name_is_imported_beside_its_shorts() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for is_batch in [false, true] {
        let hash = format!("channels{is_batch}");
        let film = "5.1ch Dual Audio).mkv";
        let fx = film_grab(&hash, RURONI_TITLE, RURONI_NAMES, is_batch, RURONI, film).await;
        write_library_episode(&fx, 1);

        post_processing::run_once(&fx.state).await;

        assert_eq!(library_bodies(&fx), [FILM], "is_batch={is_batch}");
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    }
}

/// The bigger video is not known to be the entry's (AniList has no English
/// title for it here). The file that reads as episode 1 is then no better: a
/// bonus short, one of a run or by itself, or the first episode of the series
/// (nyaa 1399092).
#[tokio::test]
async fn a_number_beside_a_bigger_video_replaces_no_film() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, title, names, files, film) in [
        (
            "shorts",
            RURONI_TITLE,
            [RURONI_NAMES[0], "", ""],
            RURONI,
            "5.1ch Dual Audio).mkv",
        ),
        (
            "oneshort",
            RURONI_TITLE,
            [RURONI_NAMES[0], "", ""],
            &RURONI[..3],
            "5.1ch Dual Audio).mkv",
        ),
        (
            "seasonandfilm",
            "[Anime Time] Demon Slayer (Season 1 + Movie) [BD][Dual Audio][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch]",
            [
                "Kimetsu no Yaiba: Mugen Ressha-hen",
                "Demon Slayer -Kimetsu no Yaiba- The Movie: Mugen Train",
                "",
            ],
            &[
                "Movie/[Anime Time] Kimetsu no Yaiba - Demon Slayer - Mugen Train - Infinity Train - Ressha-Hen (2020) [Dual Audio][1080p][BD][HEVC 10bit x265][Opus][Multi Sub].mkv",
                "Demon Slayer - 01.mkv",
                "Demon Slayer - 02.mkv",
            ][..],
            "[Opus][Multi Sub].mkv",
        ),
    ] {
        for is_batch in [false, true] {
            let fx = film_grab(
                &format!("{hash}{is_batch}"),
                title,
                names,
                is_batch,
                files,
                film,
            )
            .await;
            write_library_episode(&fx, 1);

            post_processing::run_once(&fx.state).await;

            assert_eq!(
                library_bodies(&fx),
                [OLD_BODY],
                "{hash} is_batch={is_batch}"
            );
            assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
        }
    }
}

/// One film ticked in a pack of a series and films (the AnimeTosho corpus,
/// 325602). Its number counts the films and is no episode 2.
#[tokio::test]
async fn a_numbered_film_ticked_alone_is_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "Pokemon Movie 02/Pokemon Movie 02 - Revelation Lugia.mkv",
        "Pokemon Mystery Dungeon/Mystery Dungeon 1 - Red and Blue.mkv",
        "Pokemon Episode 061/061 - Hanada Gym! Underwater Battle!.mkv",
    ];
    for bigger in [files[0], files[1]] {
        let hash = if bigger == files[0] {
            "tickedbig"
        } else {
            "tickedsmall"
        };
        let fx = film_grab(
            hash,
            "[SOSSubs] Pocket Monsters (Pokemon) - Orange League",
            [
                "Pocket Monsters: Maboroshi no Pokemon Lugia Bakutan",
                "Pokémon the Movie 2000",
                "",
            ],
            false,
            &files,
            bigger,
        )
        .await;
        std::fs::write(fx.source_dir.join(files[0]), FILM).unwrap();
        let sized = files.map(|name| (name, if name == bigger { 4_000 } else { 100 }));
        let client = ScriptedClient::new(vec![seeding(hash, &fx.source_dir)])
            .with_sized_files(hash, &sized)
            .with_only_wanted(hash, &[0]);
        install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(library_bodies(&fx), [FILM], "{hash}");
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    }
}

/// A number is still the entry's when no other video is bigger, or when the
/// bigger one is the next of the same show (the AnimeTosho corpus, 459085).
#[tokio::test]
async fn a_numbered_file_is_still_the_one_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, title, names, files, biggest) in [
        (
            "numberedalone",
            "Show Title [BD]",
            ["Show Title", "", ""],
            ["Show Title - 01.mkv", "Show Title - Staff Talk.mkv"],
            "Show Title - 01.mkv",
        ),
        (
            "numberednext",
            "Attack on Titan - The Final Season - THE FINAL CHAPTERS",
            [
                "Shingeki no Kyojin: The Final Season - Kanketsu-hen Zenpen",
                "Attack on Titan Final Season THE FINAL CHAPTERS Special 1",
                "",
            ],
            [
                "Attack on Titan - The Final Season - S04P03 - THE FINAL CHAPTERS - Special 1.mkv",
                "Attack on Titan - The Final Season - S04P04 - THE FINAL CHAPTERS - Special 2.mkv",
            ],
            "Special 2.mkv",
        ),
    ] {
        let fx = film_grab(hash, title, names, false, &files, biggest).await;
        std::fs::write(fx.source_dir.join(files[0]), FILM).unwrap();

        post_processing::run_once(&fx.state).await;

        assert_eq!(library_bodies(&fx), [FILM], "{hash}");
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    }
}

/// With no details cached the entry's file is told by its number alone, and
/// nothing calls the video beside it an extra: a torrent keeps it. In a usenet folder every
/// job shares it is another job's, which this one does not wait for.
#[tokio::test]
async fn a_video_beside_the_one_numbered_episode_is_kept_unless_it_is_another_jobs() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["Show Title - 01.mkv", "Staff Talk.mkv"];
    for (hash, protocol) in [
        ("numberedmove", "torrent"),
        ("SABnzbd_nzo_numbered", "usenet"),
    ] {
        let names = ["Show Title", "", ""];
        let fx = film_grab(hash, "Show Title [BD]", names, false, &files, files[0]).await;
        sqlx::query("DELETE FROM series_metadata_cache")
            .execute(&fx.db)
            .await
            .unwrap();
        // A usenet folder is walked, so the sizes are the files' own.
        std::fs::write(fx.source_dir.join(files[1]), "talk").unwrap();
        sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
            .execute(&fx.db)
            .await
            .unwrap();
        let mut client = ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]);
        if protocol == "usenet" {
            client.protocol = "usenet";
        } else {
            client = client.with_sized_files(hash, &files.map(|name| (name, 100)));
        }
        let client = Arc::new(client);
        install_pool(
            &fx.state,
            vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
        )
        .await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(library_bodies(&fx), [FILM], "{protocol}");
        assert!(fx.source_dir.join(files[1]).exists(), "{protocol}");
        let removed = protocol == "usenet";
        let expected = if removed { "move" } else { "partial" };
        assert_eq!(import_mode(&fx).await, expected, "{protocol}");
        assert_eq!(!client.deleted().is_empty(), removed, "{protocol}");
    }
}

/// AniList counts the halves of a film in words, a release by number. The
/// second film's own file lands, and neither lands as the other.
#[tokio::test]
async fn a_half_of_a_film_beside_its_extras_is_told_by_its_number() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let first = [
        "Free!: the Final Stroke - Zenpen",
        "Free! the Final Stroke: The First Volume",
        "劇場版 Free!–the Final Stroke– 前編",
    ];
    let second = [
        "Free!: the Final Stroke - Kouhen",
        "Free! the Final Stroke: The Second Volume",
        "劇場版 Free!–the Final Stroke– 後編",
    ];
    for (hash, names, part, lands) in [
        ("halffirst1", first, 1, true),
        ("halffirst2", first, 2, false),
        ("halfsecond1", second, 1, false),
        ("halfsecond2", second, 2, true),
    ] {
        let title = format!("Free! The Final Stroke Part {part} [BD 1080p]");
        let film = format!("{title}.mkv");
        let files = [film.as_str(), "Extras/Menu.mkv"];
        let fx = film_grab(hash, &title, names, false, &files, &film).await;

        post_processing::run_once(&fx.state).await;

        let landed: &[&str] = if lands { &[FILM] } else { &[] };
        assert_eq!(library_bodies(&fx), landed, "{hash}");
        let state = if lands { "imported" } else { "pending" };
        assert_eq!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            state,
            "{hash}"
        );
    }
}
