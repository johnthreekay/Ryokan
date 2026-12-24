//! Readings the previous parsers got wrong, one named test per reason,
//! each with a few titles. The corpus snapshot pins the rest.

use super::{disc_seasons, named_season, parse};

fn episodes(title: &str) -> Vec<i32> {
    let mut eps: Vec<i32> = parse(title).release_episodes().into_iter().collect();
    eps.sort_unstable();
    eps
}

/// The number of a volume before the range of episodes in it is no
/// episode. One inside the range is, as is one before a single episode.
#[test]
fn a_volume_holds_the_episodes_named_after_it() {
    let volume = "[Ryuichi] Naruto (2002) - 06 - Arco de los Cinco del Sonido - Episodios 101-135,5 [JySzE 480p x264][FLAC JAP - HE-AAC EURSPA - FLAC ENG][SUBS CAT + EURSPA + ENG]";
    assert_eq!(episodes(volume), (101..=135).collect::<Vec<_>>());
    assert!(parse(volume).is_batch());
    let volume = "[Ryuichi] Naruto (2002) - 13 - Relleno, parte 7 - Episodios 208 a 220 [JySzE 480p x264][FLAC JAP - HE-AAC EURSPA - FLAC ENG][SUBS CAT + EURSPA + ENG]";
    assert_eq!(episodes(volume), (208..=220).collect::<Vec<_>>());
    assert_eq!(episodes("[Group] Show - 12 (Episodes 1-12) [1080p]"), [12]);
    assert_eq!(episodes("[Group] Show - 05 - Episode 3 [1080p]"), [5]);
}

#[test]
fn a_pack_of_films_alone_is_told_from_a_series_with_its_films() {
    for title in [
        "[uP] Naruto - Movies (BDRip 1080p x264 AC3 Multi)",
        "[Cleo] Hunter x Hunter (2011) Movies [Dual Audio 10bit BD1080p][HEVC-x265]",
        "[RUBaDUB] City Hunter (Movies & TV Specials) (1080p) (Dual Audio)",
        "[Anipakku] BLEACH: Movies 1-4 [USBD 1080p x265 OPUS][DUAL][DUAL][PT-BR] (Filmes |Dublado)",
        "[RUELL-Sub] Evangelion Movie 1~3 (BD 720p UTW-THORA)",
        "[Anime Time] Naruto Movie Collection (Naruto + Naruto Shippuden) [BD] [Dual Audio] [1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch]",
    ] {
        assert!(parse(title).only_films, "{title}");
    }
    for title in [
        "[Group] Initial D S01 + Movies [BD 1080p]",
        "Initial D Complete All Seasons OVAs and Movies [BD] [1080p] [AV1]",
        "City Hunter 1-3 and 91 and films dvdrip (JPN audio ENG sub)",
        "[A-E] and [uNF] and [ALF] Slam Dunk 1-101 + 4 Movies COMPLETE",
        "[WBDP] Kiniro Mosaic (Complete) (S1, S2, Movies) [BD][1080p-FLAC][HEVC]",
        "Full Metal Alchemist Complete (Movies+Both Series)(Bluray Remux TrueHD 5.1 Dual Audio)",
        "[Koten_Gars] Hell Teacher {Jigoku Sensei Nube | TV, Movies, & OVAs} [BD][Hi10][1080p][FLAC] (English Subbed)",
        "Dragon Quest - The Adventure of Dai Blu-ray (Episodes 43-46, Short Films 1-3 Plus Extras)",
        // One film, posted as a batch.
        "[Anime Time] Kaguya-Sama wa Kokurasetai - First Kiss wa Owaranai (Movie) [BD] [1080p][HEVC 10bit x265][AAC][Multi Sub] [Batch]",
    ] {
        assert!(!parse(title).only_films, "{title}");
    }
}

/// An airing span with no episode claim is a whole-run pack.
#[test]
fn airing_span_pack() {
    assert!(parse(r###"[1983-1985] Dallos_ダロス_OVA (世界初のOVA)"###).is_batch());
    assert!(parse(r###"[1983-1984] Albegas_光速電神(光速電神アルベガス)_TV"###).is_batch());
    assert!(parse(r###"[1973-2011] Enma_咚隆隆炎魔君(ドロロンえん魔くん)_TV.OVA"###).is_batch());
}

/// [BD] alone is not a batch keyword; single BD episodes carry it too.
#[test]
fn bd_not_batch() {
    assert!(
        !parse(r###"[BD_SUBS] [BD][1080p][PT-BR] Mahou Shoujo Lyrical Nanoha A's"###).is_batch()
    );
    assert!(
        !parse(r###"[BakeSubs] Bakusou Kyoudai Let's & Go!! - 34 [BD][1080p][5026029B].mkv"###)
            .is_batch()
    );
}

/// A codec number (H.264 / x.265) is not an episode.
#[test]
fn codec_number() {
    assert!(episodes(r###"[T3KASHi] Tomb Raider King S01 MULTi 1080p CR WEBRiP AAC 2.0 x.265 (Dogulwang, VF, VOSTFR)"###).is_empty());
    assert!(episodes(r###"[T3KASHi] The Drops of God S01 MULTi 1080p CR WEBRiP AAC 2.0 x.265 (Kami no Shizuku, VF, VOSTFR)"###).is_empty());
}

/// A bit depth written as two words (`10 bit`) is not the number after the
/// series' name.
#[test]
fn split_bit_depth() {
    let read = |title: &str, name: &str| {
        let mut eps: Vec<i32> = parse(title)
            .for_series(&super::SeriesAnchors::new(&[name]))
            .episodes
            .into_iter()
            .collect();
        eps.sort_unstable();
        eps
    };
    assert_eq!(
        read("Show Title 10 bit 1080p x265 Opus", "Show Title"),
        Vec::<i32>::new()
    );
    assert_eq!(
        read("Show Title 10 (10 bit 1080p x265)", "Show Title"),
        [10]
    );
    // A name that says it.
    assert_eq!(
        read("[Group] 8 Bit Show Title - 05 (1080p)", "8 Bit Show Title"),
        [5]
    );
    assert_eq!(
        parse("[Group] 8 Bit Show Title - 05 (1080p)")
            .series_title
            .as_deref(),
        Some("8 Bit Show Title")
    );
}

/// Episode shapes: CJK bracket, #N, 第N話, EPnn, N of M, a bracketed or bare range.
#[test]
fn episode_missed() {
    assert_eq!(
        episodes(r###"Sailor Moon German Restoration Ep 005"###),
        [5]
    );
    assert_eq!(
        episodes(r###"Sailor Moon German Restoration Ep 006"###),
        [6]
    );
    assert_eq!(
        episodes(r###"[AI-Raws] .hack//Roots #01 BDRip 1080p MKV"###),
        [1]
    );
}

/// Group shapes: a trailing scene group, a 【】 group, a round-bracket group, a last-bracket group.
#[test]
fn group_missed() {
    assert_eq!(
        parse(r###"Psyren.S01E04.VOSTFR.1080p.WEBRiP.x265-KAF"###)
            .group
            .unwrap_or_default(),
        "KAF"
    );
    assert_eq!(
        parse(r###"Ao.Ashi.S02E04.VOSTFR.1080p.WEBRiP.x265-KAF"###)
            .group
            .unwrap_or_default(),
        "KAF"
    );
    assert_eq!(
        parse(r###"Psyren.S01E01.MULTi.AD.1080p.WEBRiP.x265-KAF"###)
            .group
            .unwrap_or_default(),
        "KAF"
    );
}

/// A year, resolution, language, platform or season bracket is not the group.
#[test]
fn group_not_a_group() {
    assert_eq!(
        parse(r###"[1973] Chargeman_チャージマン研!_TV"###)
            .group
            .unwrap_or_default(),
        ""
    );
    assert_eq!(
        parse(r###"[1983-1985] Dallos_ダロス_OVA (世界初のOVA)"###)
            .group
            .unwrap_or_default(),
        ""
    );
    assert_eq!(
        parse(r###"[BDMV] Gals Can't be Kind to Otaku!?"###)
            .group
            .unwrap_or_default(),
        ""
    );
}

/// A title, metadata or year bracket is not the group.
#[test]
fn group_wrong_bracket() {
    assert_eq!(
        parse(r###"(shiteater) Dr. Slump & Arale-chan 191 [FB507024]"###)
            .group
            .unwrap_or_default(),
        "shiteater"
    );
    assert_eq!(
        parse(r###"Your Letter (2025) [1080p CR WEB-DL DDP 2.0] [Chika]"###)
            .group
            .unwrap_or_default(),
        "Chika"
    );
    assert_eq!(parse(r###"【喵萌奶茶屋】★10月新番★[你好，我是受心上人所托来做恋爱药的魔女。 / Horemajo][04][1080p][简日双语]"###).group.unwrap_or_default(), "喵萌奶茶屋");
}

/// A multi-season pack names no single season.
#[test]
fn multi_season_no_hint() {
    assert_eq!(
        parse(r###"[Xspitfire911] Kingdom S01 > S06 BDRIP 1080p X265 10bit VOSTFR"###)
            .season_hint(),
        None
    );
    assert_eq!(parse(r###"[LuRenDian] Fabulous Beasts (You Shou Yan) S01-S06 (EP01-72) 1080p WEB-DL HEVC AAC [subs in 7 languages]"###).season_hint(), None);
}

/// The title names a pack: an episode range, a season with no episode, or a pack keyword.
#[test]
fn pack_missed() {
    assert!(parse(r###"[Sosuke] Kaleido Star S1 [1080p] [Esp LA]"###).is_batch());
    assert!(parse(r###"Dragon Ball Z [TV] [01-240] Rus (rus, eng. sub.)"###).is_batch());
    assert!(parse(r###"[Salieri] Spy x Family - S3 - BD (1080p) (HDR) [Dual Audio]"###).is_batch());
}

/// A range names every episode in it.
#[test]
fn range_expanded() {
    assert_eq!(
        episodes(r###"[WZF]Mawaru_Penguindrum_-_01~24[BDRip][X264-AAC][1280x720][Sub_Esp][MP4]"###),
        (1..=24).collect::<Vec<i32>>()
    );
    assert_eq!(
        episodes(
            r###"[WZF]Demashitaa!_Powerpuff_Girls_Z_-_Capitulo_01~15[X264-AAC][784x576][Sub_Esp]"###
        ),
        (1..=15).collect::<Vec<i32>>()
    );
    assert_eq!(
        episodes(
            r###"[fig] Soul Eater S01 E01-E26 (BluRay 1080p HEVC Opus) [Dual-Audio] |  (Season 1)"###
        ),
        (1..=26).collect::<Vec<i32>>()
    );
}

/// Resolutions beyond the common four: WxH, 540p, 576, 900p and 4K.
#[test]
fn resolution_forms() {
    assert_eq!(
        parse(r###"Aikatsu! Encore - 001 (TVer 1920x1080 AVC AAC)"###).resolution,
        Some(1080)
    );
    assert_eq!(
        parse(r###"Aikatsu! Encore - 002 (TVer 1920x1080 AVC AAC)"###).resolution,
        Some(1080)
    );
}

/// Season markers: 第N季, a bracketed Season NN, ТВ-N, Stagione, Temporada, Season One.
#[test]
fn season_marker_missed() {
    assert_eq!(
        parse(r###"Mairimashota! Iruma-kun Season One OP-ED Lyrics.txt"###).season_hint(),
        Some(1)
    );
    assert_eq!(
        parse(
            r###"[ANi]  黑化吧！聖女大人 第二季 - 04 [1080P][Baha][WEB-DL][AAC AVC][CHT][MP4]"###
        )
        .season_hint(),
        Some(2)
    );
    assert_eq!(parse(r###"[ANi]  重生者的魔法一定要特別 第二季 - 15 [1080P][Baha][WEB-DL][AAC AVC][CHT][MP4]"###).season_hint(), Some(2));
}

/// A sequel number in the title is not an episode.
#[test]
fn sequel_number_not_episode() {
    assert!(episodes(r###"The Legend of Hei 2 (2025) SUBFRENCH 720p ADN WEB-DL AAC2.0 x264-Tsundere-Raws (VOSTFR, Multi Subs, Luo Xiaohei Zhanji 2, The Legend of Hei II)"###).is_empty());
    assert!(episodes(r###"[H-Enc] 关于邻家的天使大人不知不觉把我惯成了废人这档子事 第二季 / Otonari no Tenshi-sama ni Itsunomanika Dame Ningen ni Sareteita Ken 2 (BDRip 1080p HEVC FLAC) | The Angel Next Door Spoils Me Rotten 2"###).is_empty());
}

/// The bracketed episode wins over the title's sequel number.
#[test]
fn sequel_over_bracket() {
    assert_eq!(
        episodes(
            r###"[綠茶字幕組] 賽博朋克：邊緣行者 2 / Cyberpunk - Edgerunners 2 [01][WebRip][1080p][繁日內嵌]"###
        ),
        [1]
    );
    assert_eq!(
        episodes(
            r###"[绿茶字幕组] 赛博朋克：边缘行者 2 / Cyberpunk - Edgerunners 2 [01][WebRip][1080p][简日内嵌]"###
        ),
        [1]
    );
}

/// The title names one episode: a title, season or year number is not a range.
#[test]
fn single_episode() {
    assert!(
        !parse(r###"[綠茶字幕組] 青之箱 第二季 / Ao no Hako S2 [03][WebRip][1080p][繁日內嵌]"###)
            .is_batch()
    );
    assert!(
        !parse(r###"[绿茶字幕组] 青之箱 第二季 / Ao no Hako S2 [03][WebRip][1080p][简日内嵌]"###)
            .is_batch()
    );
    assert!(
        !parse(r###"[绿茶字幕组] 青之箱 第二季 / Ao no Hako S2 [02][WebRip][1080p][简繁日内封]"###)
            .is_batch()
    );
}

/// A title, season or part number is not added to the episode (`Part 2 - 03`, `Season 2 - 04`, `Ranma 1-2`).
#[test]
fn title_number_added() {
    assert_eq!(
        episodes(
            r###"[ANi]  冰劍的魔術師將要統一世界 2 - 03 [1080P][Baha][WEB-DL][AAC AVC][CHT][MP4]"###
        ),
        [3]
    );
    assert_eq!(
        episodes(
            r###"[Erai-raws] Ao Ashi Season 2 - 04 [480p CR WEB-DL AVC AAC][MultiSub][7849AABF]"###
        ),
        [4]
    );
}

/// A volume number or range is not an episode.
#[test]
fn volume_not_episode() {
    assert!(
        episodes(r###"[Spartanoah] Steins;Gate S1 - Vol 1-9 [BDMV 1080p AVC PCM]"###).is_empty()
    );
    assert!(episodes(r###"[ReinForce] Otonari no Tenshi-sama ni Itsunomanika Dame Ningen ni Sareteita Ken 2 Vol 4 (BDRip 1920x1080 x264 FLAC)"###).is_empty());
}

/// A year (or a `99 year abbreviation) is not an episode.
#[test]
fn year_not_episode() {
    assert!(episodes(r###"Master Mosquiton `99 (1999, eng softsubs)"###).is_empty());
    assert_eq!(
        episodes(r###"[FSP] Douluo Dalu II - Soul Land 2 - 176 [1080p]"###),
        [176]
    );
}

/// A thousands separator keeps the number in the show's name (`Saving
/// 80,000 Gold`), which the search gate's extra-words check compares.
#[test]
fn thousands_in_title() {
    assert_eq!(
        parse(r###"[sandoe41] Saving 80,000 Gold in Another World for My Retirement [Season 01v2][1080P][BDRip][HEVC-10bit][FLAC]"###)
            .series_title
            .as_deref(),
        Some("Saving 80,000 Gold in Another World for My Retirement")
    );
    // A list of episodes is not a number.
    assert_eq!(
        parse(r###"Show 101,102 [1080p]"###).series_title.as_deref(),
        Some("Show")
    );
    assert_eq!(
        parse(r###"[ARR] Magnerobo Ga-Keen 13,15-26,28-39 [640p DVD AC3 x264]"###)
            .series_title
            .as_deref(),
        Some("Magnerobo Ga-Keen")
    );
}

/// Two range shapes AnimeTosho's file lists showed are packs: a tag range
/// that writes the season again, and `to` after an episode marker.
#[test]
fn tag_and_to_ranges() {
    let t = parse("Ninjala S01E138-S01E198 (WEBDL 1080p x264 AAC) [S1PH3R] + EP110");
    assert!(t.is_batch());
    assert_eq!(
        t.episodes.as_ref().map(|c| (c.first, c.last)),
        Some((138, 198))
    );
    let t = parse("Qin's Moon S1 ep. 1 to 11 (Remastered)");
    assert!(t.is_batch());
    assert_eq!(
        episodes("Show Episode 1 to 12 [BD]"),
        (1..=12).collect::<Vec<_>>()
    );
    // A different season written after the dash is not this tag's range.
    assert_eq!(episodes("Show S01E12-S02E01 [1080p]"), vec![12]);
}

/// A title that names the show and nothing of what it holds is an
/// unnumbered pack: the interactive batch list offers it. Anything that
/// names an episode, a season, a movie, an extra, a special or one file
/// is not one.
#[test]
fn unnumbered_packs() {
    use super::SeriesAnchors;
    let pack = |title: &str, alias: &str| {
        parse(title).is_unnumbered_pack_for(&SeriesAnchors::new(&[alias]))
    };
    assert!(pack(
        "[UTW] Angel Beats! [BD][h264-720p AC3]",
        "Angel Beats!"
    ));
    // The series' own number is no episode.
    assert!(pack("[Group] Mob Psycho 100 (BD 1080p)", "Mob Psycho 100"));
    // A bare number after the name is the episode once the name is known.
    assert!(!pack(
        "[EA]Dark_Gathering_24_[1920x1080][HEVC]",
        "Dark Gathering"
    ));
    // Any other bare number is something the title names: `Mob Psycho
    // 100 3 [BD]` is the third season's pack.
    assert!(!pack("[Ñ] Mob Psycho 100 3 [BD 1080p]", "Mob Psycho 100"));
    assert!(!pack("[Group] Chihayafuru 2 [BD]", "Chihayafuru"));
    assert!(pack("[Group] Chihayafuru 2 [BD]", "Chihayafuru 2"));
    assert!(!pack("[Group] Show - 05 [1080p]", "Show"));
    assert!(!pack("[Group] Show Season 2 [BD]", "Show"));
    assert!(!pack("[Group] Show (01-12) [BD]", "Show"));
    assert!(!pack("[Group] Show The Movie [BD 1080p]", "Show"));
    assert!(!pack("[Group] Show NCOP [BD 1080p]", "Show"));
    assert!(!pack("[Group] Show OVA [BD 1080p]", "Show"));
    assert!(!pack("[Group] Show [BD 1080p].mkv", "Show"));
}

/// A film's place among its show's is read beside the movie word, and is no
/// episode. What else can follow the word is no place: a year, a bit depth,
/// a channel layout, a pack's extra film.
#[test]
fn a_films_number_is_its_place_in_the_set() {
    for (title, film) in [
        (
            "[A&C] One Piece - Movie 9 - (BD 1080p HEVC) [Multi-Subs]",
            Some(9),
        ),
        (
            "[A&C] One Piece - S00E04 - Movie 02 (BD 1080p HEVC) [Multi-Subs] [v2]",
            Some(2),
        ),
        (
            "[Erai-raws] One Piece - Stampede (Movie 14) [1080p].mkv",
            Some(14),
        ),
        (
            "[deanzel] Cardcaptor Sakura Movie II (BD 1280x720 Dual Audio FLAC-AC3)[e54538a8]",
            Some(2),
        ),
        ("Space Battleship Yamato (Movies 2 3 4 5)", Some(2)),
        ("[Group] Show The Movie #3 [BD 1080p]", Some(3)),
        ("[Group] Show Movie No. 3 [BD 1080p]", Some(3)),
        ("[Group] Show Movie (3) [BD 1080p]", Some(3)),
        ("[Group] Show 3rd Movie [BD 1080p]", Some(3)),
        ("[Group] Show The Movie 2nd [BD 1080p]", Some(2)),
        ("[Group] Show The Movie [BD 1080p]", None),
        ("[Group] Show The Movie 2000 [BD 1080p]", None),
        ("[Group] Show Movie 10 bit 1080p", None),
        ("[Group] Show Movie 10bit 1080p", None),
        ("[Group] Show Movie 60 FPS 1080p", None),
        ("[Group] Show Movie 60FPS 1080p", None),
        ("[Group] Show Movie 5.1 1080p", None),
        ("[Group] Show Movie 3D [BD 1080p]", None),
        ("[Group] Show Movie 4K HEVC", None),
        ("[Group] Show 01-12 + Movie 2 [BD 1080p]", None),
        ("[Group] Show 01-12 + 2nd Movie [BD 1080p]", None),
        ("[Group] Show 2nd Season Movie [BD 1080p]", None),
        ("[Group] Show Movie (BD 1080p)", None),
        ("[Group] Show 2 - 05 [1080p]", None),
    ] {
        assert_eq!(parse(title).film, film, "{title}");
    }
}

/// A title written only in brackets: a number that ends the show's name
/// is the name's when the episode has a bracket of its own (`[Mob Psycho
/// 100][07]`).
#[test]
fn a_bracketed_name_keeps_the_number_it_ends_in() {
    let series = |title: &str| parse(title).series_title.unwrap_or_default();
    for (title, name, episode) in [
        ("[Group][Mob Psycho 100][07]", "Mob Psycho 100", 7),
        ("[Group][Mob Psycho 100][07][1080p]", "Mob Psycho 100", 7),
        ("[Group][Chihayafuru 2][S02E07][1080p]", "Chihayafuru 2", 7),
        (
            "[Group][Sousou no Frieren][05][1080p]",
            "Sousou no Frieren",
            5,
        ),
    ] {
        assert_eq!(series(title), name, "{title}");
        assert_eq!(episodes(title), [episode], "{title}");
    }
    // With no other bracket for the episode the number may be it, and the
    // name is read without it, as everywhere else.
    assert_eq!(
        series("[Group][Dark Gathering 24][1080p]"),
        "Dark Gathering"
    );
    assert_eq!(series("[Group] Mob Psycho 100 (BD)"), "Mob Psycho");
}

/// A bracket that opens with a number and goes on in Chinese or Japanese
/// is a marked episode (`[12 完]`) only after the show's name, not when it
/// opens the title (the 86 disc set).
#[test]
fn a_bracketed_name_that_opens_with_its_number_is_no_episode() {
    let set = "[BDMV][2021][86 不存在的战区][86 -Eighty Six-][86―エイティシックス―][1080P][Vol.1-8 Fin][H264][外挂结构简中字幕][JP]";
    let parsed = parse(set);
    assert!(episodes(set).is_empty(), "{:?}", parsed.episodes);
    assert!(parsed.is_batch());
    assert_eq!(parsed.series_title.as_deref(), Some("86 Eighty Six"));
    // A weekly of the same show is the episode its own bracket gives.
    assert_eq!(episodes("[Group][86 不存在的战区][07][1080p]"), [7]);
    // After a name the marked number is the episode.
    assert_eq!(episodes("[Group][葬送的芙莉莲][12 完][1080p]"), [12]);
    assert_eq!(episodes("[Group] Sousou no Frieren [12 完][1080p]"), [12]);
}

/// An audio layout written `5.1x2` (two 5.1 tracks, as sxales and MICO XD
/// name every BD) was read as the `1x2` tag, season 1 episode 2, which beat
/// the episode the name gives: every file of a pack read as episode 2, and
/// importing episode 2 retired the whole series' files.
#[test]
fn an_audio_layout_count_is_no_tag() {
    use crate::file_mode as media;
    // Real files of https://nyaa.si/view/1227493 (sxales, Gundam 0083 BD pack).
    for (name, ep) in [
        (
            "Mobile Suit Gundam 0083 Stardust Memory - 01 (BDRip 1440x1080p x265 HEVC TrueHD, AC3, FLACx2 5.1x2+2.0x2)(Dual Audio)[sxales](v2).mkv",
            1,
        ),
        (
            "Mobile Suit Gundam 0083 Stardust Memory - 05 (BDRip 1440x1080p x265 HEVC TrueHD, AC3, FLACx2 5.1x2+2.0x2)(Dual Audio)[sxales](v2).mkv",
            5,
        ),
        (
            "Mobile Suit Gundam 0083 Stardust Memory - 13 END (BDRip 1440x1080p x265 HEVC TrueHD, AC3, FLAC 5.1x2+2.0)(Dual Audio)[sxales](v2).mkv",
            13,
        ),
        // https://nyaa.si/view/1392334 (sxales, Tenchi Muyo! Ryo-Ohki S1-S5), Season 3 folder.
        (
            "Tenchi Muyo! Ryo-Ohki 3 - 04v2 (BDRip 1440x1080p x265 HEVC FLACx2, AC3 5.1x2+2.0)(Dual Audio)[sxales].mkv",
            4,
        ),
    ] {
        let span = media::parse_episode_span(&name.to_lowercase());
        assert_eq!(
            span.map(|s| (s.season, s.first, s.last)),
            Some((None, ep, ep)),
            "{name}"
        );
        let anchors = super::SeriesAnchors::new(&[
            "Mobile Suit Gundam 0083: Stardust Memory",
            "Kidou Senshi Gundam 0083: Stardust Memory",
            "Tenchi Muyo! Ryo-Ohki",
        ]);
        let named = media::parse_episode_span_for(&name.to_lowercase(), &anchors);
        assert_eq!(
            named.map(|s| (s.first, s.last)),
            Some((ep, ep)),
            "named: {name}"
        );
    }
    // The 19.2 GiB whole-series pack itself reads as episode 2, no batch.
    let pack = parse(
        "Mobile Suit Gundam 0083 Stardust Memory +  The Mayfly of Space 1 & 2 (BDRip 1440x1080p x265 HEVC TrueHD, AC3, FLACx2 5.1x2+2.0x2)(Dual Audio)[sxales](v2)",
    );
    assert_ne!(
        pack.release_episodes().into_iter().collect::<Vec<_>>(),
        vec![2]
    );
    // Films (https://nyaa.si/view/2118370, /view/2118431) name no episode 2.
    for film in [
        "given - The Movie (2020) (BDRip 1920x1080p x265 HEVC OPUS 5.1x2)(Dual Audio)[MICO XD]",
        "GANTZ - O (2016) (BDRip 1920x1036p x265 HEVC AAC 5.1x2)(Dual Audio)[MICO XD]",
        "Given - The Movie (2020) (BDRip 1920x1080p x265 HEVC OPUS 5.1x2)(Dual Audio)[MICO XD].mkv",
    ] {
        assert!(episodes(film).is_empty(), "{film}: {:?}", episodes(film));
        assert_ne!(
            media::parse_episode_span(&film.to_lowercase()).map(|s| (s.season, s.first)),
            Some((Some(1), 2)),
            "{film}"
        );
    }
    // A tag after a dot is still a tag, the name's own number before it
    // included.
    for (title, ep) in [
        ("Series.Title.1x05.720p.HDTV-GRP", 5),
        ("Series.Title.8.1x05.720p.HDTV-GRP", 5),
        ("Series Title 1x1", 1),
    ] {
        assert_eq!(
            parse(title).episodes.map(|c| (c.season, c.first)),
            Some((Some(1), ep)),
            "{title}"
        );
    }
}

/// `S01E13 5 Recap` is `S01E13.5` with its dot written as a space
/// (https://nyaa.si/view/2170618). A number that opens the episode's own
/// title, or a recap of a whole episode, leaves the tag's episode alone.
#[test]
fn a_tag_a_lone_digit_and_recap_is_a_half_episode() {
    for title in [
        "Chitose Is in the Ramune Bottle S01E13 5 Recap 1080p CR WEB-DL AAC2.0 H.264-VARYG (Chitose-kun wa Ramune Bin no Naka, Multi-Subs)",
        "[VARYG] Chitose Is in the Ramune Bottle S01E13 5 Recap 1080p CR WEB-DL AAC2.0 H.264 (Chitose-kun wa Ramune Bin no Naka Part 2, Multi-Subs)",
    ] {
        let parsed = parse(title);
        assert!(parsed.half_episode, "{title}");
        assert!(episodes(title).is_empty(), "{title}");
        assert_eq!(parsed.season_hint(), Some(1), "{title}");
        assert_eq!(
            parsed.series_title.as_deref(),
            Some("Chitose Is in the Ramune Bottle"),
            "{title}"
        );
    }
    for (title, ep) in [
        ("Series Title S01E06 3 Beers For Batali DVDRip XviD", 6),
        ("Series Title S01E13 Recap 1080p WEB-DL", 13),
        ("Series Title S01E13 5 1080p WEB-DL", 13),
        ("Series Title S01E13 - 5 Recap 1080p WEB-DL", 13),
        (
            "Agents of the Four Seasons Dance of Spring S01E13 Recapture 1080p CR WEB-DL DUAL AAC2.0 H 264-VARYG",
            13,
        ),
    ] {
        assert!(!parse(title).half_episode, "{title}");
        assert_eq!(episodes(title), vec![ep], "{title}");
    }
}

/// A numeral before a volume's or disc's number is the season; one after
/// `Vol` or `Disc` is the volume's.
#[test]
fn roman_season_beside_a_volume() {
    for name in [
        "Mob Psycho 100 II Vol.1.iso",
        "Mob Psycho 100 II Vol. 1-6 [BDMV]",
        "Mob Psycho 100 II Volume 1",
        "Mob Psycho 100 II Disc 1",
        "Mob Psycho 100 II Disc2",
        "Mob Psycho 100 II BD1",
        "MOB_PSYCHO_100_II_VOL1",
        "MOB_PSYCHO_100_II_D1",
        "[BDMV][Mob Psycho 100 II][Vol.1-Vol.6 Fin]",
        "Blue Box II [BDMV]",
    ] {
        assert_eq!(named_season(name), Some(2), "{name}");
    }
    for name in [
        "Volume II",
        "Mob Psycho 100 Vol.II",
        "Mob Psycho 100 Vol. II Disc 1",
        "Mob Psycho 100 Disc II [BDMV]",
        "Mob Psycho 100 BD-BOX II",
        "Mob Psycho 100 Blu-ray BOX II",
        "Mob Psycho 100 Vol.2.iso",
        "Mob Psycho 100 Disc 2",
        "[BDMV][Mob Psycho 100][Vol.2]",
        "[BDMV][Mob Psycho 100][Mob Psycho 100 II][Vol.2]",
        "Lupin III Vol.2",
    ] {
        assert_eq!(named_season(name), None, "{name}");
    }
    // As one that writes the season out.
    for name in ["Show II Vol.1 [BD 1080p]", "Show S2 Vol.1 [BD 1080p]"] {
        let parsed = parse(name);
        assert_eq!(parsed.season_hint(), Some(2), "{name}");
        assert_eq!(parsed.seasons.part, Some(1), "{name}");
        assert!(parsed.seasons.part_is_volume && parsed.is_batch(), "{name}");
        assert!(episodes(name).is_empty(), "{name}");
    }
}

/// A name that opens with the show's own title in brackets, as AniList
/// writes `[Oshi no Ko]` and Ryokan names its files: season words, a year
/// or a dash alone between the bracket and the tag leave nothing else to
/// be the show.
#[test]
fn bracketed_show_name_is_not_a_group() {
    for (name, title, season, ep) in [
        ("[Oshi No Ko] - S01E01.mkv", "Oshi No Ko", 1, 1),
        (
            "[Oshi No Ko] Season 2 - S01E01.mkv",
            "Oshi No Ko Season 2",
            1,
            1,
        ),
        (
            "[Oshi no Ko] 2nd Season - S01E13.mkv",
            "Oshi no Ko 2nd Season",
            1,
            13,
        ),
        (
            "[Oshi no Ko] Final Season - S01E01.mkv",
            "Oshi no Ko Final Season",
            1,
            1,
        ),
        (
            "[Oshi_No_Ko]_3rd_Season_-_S01E02.mkv",
            "Oshi No Ko 3rd Season",
            1,
            2,
        ),
        (
            "[Oshi No Ko] - S02E05 - Aqua [WEBDL-1080p].mkv",
            "Oshi No Ko",
            2,
            5,
        ),
        ("【OSHI NO KO】 - S02E05.mkv", "OSHI NO KO", 2, 5),
        ("【推しの子】第2期 - S01E01.mkv", "推しの子 第2期", 1, 1),
        // The year is in `name_year`, as for any other name.
        ("[Oshi No Ko] (2023) - S01E05.mkv", "Oshi No Ko", 1, 5),
    ] {
        let parsed = parse(name);
        assert_eq!(parsed.series_title.as_deref(), Some(title), "{name}");
        assert_eq!(parsed.group, None, "{name}");
        let bracket = parsed.bracketed_name.as_deref();
        assert!(bracket.is_some_and(|b| !b.contains("eason")), "{name}");
        assert_eq!(
            parsed.episodes.map(|c| (c.season, c.first)),
            Some((Some(season), ep)),
            "{name}"
        );
        assert!(parsed.single_file, "{name}");
    }
    // A group's own bracket stays one: a plain number is a release's
    // episode, a tag right after the bracket has no name in front of it,
    // and any other word is the show.
    for name in [
        "[Group] Oshi no Ko S2 - 05 (1080p).mkv",
        "[Group] Oshi no Ko - S02E05 (1080p).mkv",
        "[Group] S01E05.mkv",
        "[Group] S2 - 05.mkv",
        "[Group] - 05.mkv",
        "[Group] 05.mkv",
        "[Group] 86 - S01E05.mkv",
        "[Group] Second Season Blues - S01E05.mkv",
    ] {
        let parsed = parse(name);
        assert_eq!(parsed.group.as_deref(), Some("Group"), "{name}");
        assert_eq!(parsed.bracketed_name, None, "{name}");
    }
    // Metadata and checksums in front are no show's name.
    for (name, title) in [
        ("[1080p] - S01E05.mkv", None),
        ("[ABCDEF12] Season 2 - S01E05.mkv", Some("Season 2")),
    ] {
        assert_eq!(parse(name).series_title.as_deref(), title, "{name}");
    }
}

/// Season words alone never name a show.
#[test]
fn season_words_alone() {
    for text in [
        "Season 2",
        "season 02",
        "2nd Season",
        "Second Season",
        "Final Season",
        "The Final Season Part 2",
        "Season Two",
        "Season II",
        "S2",
        "Part 2",
        "2nd Cour",
        "第2期",
        "第三季",
    ] {
        assert!(super::is_season_words(text), "{text}");
    }
    for text in [
        "",
        "Season",
        "Final Fantasy",
        "The Four Seasons",
        "Oshi no Ko Season 2",
        "Season 2 Oshi no Ko",
        "86",
        "II",
        "One",
        "Specials",
    ] {
        assert!(!super::is_season_words(text), "{text}");
    }
}

/// Every season on a disc or in a box, for the delete of a series' files.
/// A release's reading stays as it was: one disc is no season pack.
#[test]
fn the_seasons_a_disc_or_box_holds() {
    for (name, seasons) in [
        ("Mob.Psycho.100.S02D01.COMPLETE.BLURAY", &[2][..]),
        ("Mob Psycho 100 S2D1.iso", &[2]),
        ("S02-D01", &[2]),
        ("S02D01-D04", &[2]),
        ("S2Disc1", &[2]),
        ("S01D01-S02D04", &[1, 2]),
        ("MOB_PSYCHO_100_S2_D1", &[2]),
        ("MOB_PSYCHO_100_II_D1", &[2]),
        ("Mob Psycho 100 S1+S2 [BDMV]", &[1, 2]),
        ("Mob Psycho 100 S01-S03 [BDMV]", &[1, 2, 3]),
        ("Season 1 & 2 [BDMV]", &[1, 2]),
        // Boxes as they are named on Nyaa.
        (
            "[Trix] Clannad (S01+02+OVAs+Movie) (COMPLETE) [Dual Audio] (BD 1080p AV1)",
            &[1, 2],
        ),
        (
            "CAT'S EYE: Season 1 + 2 (1983-1984) (Discotek Media, US)",
            &[1, 2],
        ),
        (
            "[hchcsen] Lagrange The Flower of Rin-ne Season 1 and 2 (BD 1080p)",
            &[1, 2],
        ),
        // The number counts the OVAs.
        (
            "[/a/nonymous] Strawberry Marshmallow (2005) S01+ 2 OVAs (480p DVD Remux 2.0 AC-3)",
            &[1],
        ),
        // A note in braces, which a release's title is not read from.
        ("[BDMV] El-Hazard {Season 1-2} (US, Nozomi Ent.)", &[1, 2]),
        (
            "[BDMV] Galaxy Angel {Z, A, AA, S, X, Season 1-4} (US, Nozomi Ent.)",
            &[1, 2, 3, 4],
        ),
        ("Mob.Psycho.100.S01D02.COMPLETE.BLURAY", &[1]),
        ("MOB_PSYCHO_100_D2", &[]),
        ("Mob Psycho 100 Disc 2", &[]),
        ("Mob Psycho 100 Vol.1 & 2 [BDMV]", &[]),
        ("Mob Psycho 100 Part 2", &[]),
        ("VTS_02_1.VOB", &[]),
    ] {
        let read: Vec<i32> = disc_seasons(name).into_iter().collect();
        assert_eq!(read, seasons, "{name}");
    }
    let disc = parse("Mob.Psycho.100.S02D01.1080p.BluRay");
    assert!(disc.seasons.numbers.is_empty() && !disc.is_batch());
}

/// `OVA 01 - 04`: the marker numbers a range across a spaced dash too. A
/// show whose name ends in a marker and a number keeps its episode.
#[test]
fn a_special_range_across_a_spaced_dash_is_no_episode() {
    let file = |name: &str| super::file_mode::parse_episode_span(&name.to_lowercase());
    for title in [
        "[Anime-Koi] Kami-sama Hajimemashita OVA 01 - 02 [h264-480p][0F53BE83].mkv",
        "[DarkLegends] Fullmetal Alchemist Brotherhood OVA 01 - 04 [720p]",
    ] {
        assert!(parse(title).special, "{title}");
        assert!(episodes(title).is_empty(), "{title}");
        assert_eq!(
            file(title).map(|s| (s.first, s.special)),
            Some((1, true)),
            "{title}"
        );
    }
    for title in [
        "[Group] Special 7 - 05 [1080p].mkv",
        "[Group] Special 7 - 10 [1080p].mkv",
    ] {
        assert!(!parse(title).special, "{title}");
        assert_eq!(
            file(title).map(|s| vec![s.first]),
            Some(episodes(title)),
            "{title}"
        );
    }
}

/// A letter, a hyphen and a number is the show's name (`R-15`), `S-01` its
/// season and `CRF-16` metadata, never an episode. A longer word glued to
/// its number still is one, when nothing else in the title is.
#[test]
fn a_hyphen_number_in_a_word_is_no_episode() {
    let file =
        |name: &str| super::file_mode::parse_episode_span(&name.to_lowercase()).map(|s| s.first);
    for (title, episode) in [
        ("[Doki] R-15 - 07 (1280x720 Hi10P BD AAC) [B1ABCC5D].mkv", 7),
        ("[INDEX] Aika R-16 - 01 [81B93FC2].mkv", 1),
        (
            "[JIGGYSUBS] Lupin III - Part 6 - ep08  PG-13 subs the way they were meant to be",
            8,
        ),
        ("Series_Title-05_[720p].mkv", 5),
        ("Series_D-05.mkv", 5),
        ("Series Title Episode-05.mkv", 5),
    ] {
        assert_eq!(episodes(title), [episode], "{title}");
        assert_eq!(file(title), Some(episode), "{title}");
    }
    for (title, season, batch) in [
        (
            "[Yousei-raws] R-15 [BDrip 1920x1080 x264 FLAC]",
            None,
            false,
        ),
        (
            "[sandoe41] Easygoing Territory Defense S-01 (BDRip 1080p x265 10bit-HEVC FLAC)",
            Some(1),
            true,
        ),
        (
            "My.Hero.Academia.S04.P2.CRF-16.1080p.Blu-Ray.10-Bit.Dual-Audio.TrueHD.x265-iAHD",
            Some(4),
            true,
        ),
    ] {
        let parsed = parse(title);
        assert!(episodes(title).is_empty(), "{title}");
        assert_eq!(parsed.ambiguous_number, None, "{title}");
        assert_eq!(parsed.season_hint(), season, "{title}");
        assert_eq!(parsed.is_batch(), batch, "{title}");
        assert_eq!(file(title), None, "{title}");
    }
}

/// An alternate name ending in `PV` and a `Custom ED` are notes about the
/// tagged episode. A label in its own bracket is still an extra.
#[test]
fn an_extras_word_in_a_release_note_leaves_the_tag_alone() {
    for (title, episode) in [
        (
            "Insomniacs After School S01E05 Canopus 1080p HIDI WEB-DL AAC2.0 H 264 DUAL-VARYG (Kimi wa Houkago Insomnia PV, Dual-Audio, Multi-Subs)",
            5,
        ),
        (
            "[anon] JoJo's Bizarre Adventure - S06E02 (1080p NF WEB-DL Dual Audio H.264 Custom ED AAC) [Custom Mux].mkv",
            2,
        ),
    ] {
        assert!(!parse(title).extra, "{title}");
        assert_eq!(episodes(title), [episode], "{title}");
    }
    for title in [
        "[Group] Series Title S01E05 (Special Preview) [1080p].mkv",
        "[Group] Series Title S01E05 (PV, 1080p).mkv",
        "[Group] Series Title S01E05 (Web Preview, 1080p).mkv",
        "[Group] Series Title S01 [Blu-ray&DVD CM 01].mkv",
        "[Group] Series Title (Kimi wa Houkago Insomnia PV, 1080p).mkv",
    ] {
        assert!(parse(title).extra, "{title}");
        assert!(episodes(title).is_empty(), "{title}");
    }
}

/// `10 cm` inside a name is a length. A disc's commercials are extras.
#[test]
fn a_length_in_the_name_is_no_commercial() {
    let file =
        |name: &str| super::file_mode::parse_episode_span(&name.to_lowercase()).map(|s| s.first);
    let title = "[HorribleSubs] Itsudatte Bokura no Koi wa 10 cm Datta. - 05 [1080p].mkv";
    let parsed = parse(title);
    assert!(!parsed.extra);
    assert_eq!(
        parsed.series_title.as_deref(),
        Some("Itsudatte Bokura no Koi wa 10 cm Datta")
    );
    assert_eq!(episodes(title), [5]);
    assert_eq!(file(title), Some(5));
    for name in [
        "[Group] Series Title Vol.1 CM [1080p].mkv",
        "[Group] Series Title 01 CM Collection.mkv",
        "[Group] Series Title - 05 CM.mkv",
        "[Group] Series Title CM 01 [1080p].mkv",
    ] {
        assert!(parse(name).extra, "{name}");
        assert_eq!(file(name), None, "{name}");
    }
}

/// A half episode in two parts (`16.5A`, `16.5B`) is not episode 16. A
/// decimal in the show's name leaves the episode after it alone.
#[test]
fn a_half_episode_with_a_letter_is_no_whole_episode() {
    let title =
        "[Cat66] Shingeki no Kyojin S01  - 16.5A OAD6 - Wall Sina, Goodbye (Part 1) (BD 1080p)";
    assert!(parse(title).half_episode);
    assert!(episodes(title).is_empty());
    assert_eq!(
        super::file_mode::parse_episode_span(&title.to_lowercase()),
        None
    );
    for (title, episode) in [
        ("[Group] Series 2.5A - 05 [1080p].mkv", 5),
        ("[Group] Series Title - 05 - 12.5a Title [1080p].mkv", 5),
    ] {
        assert!(!parse(title).half_episode, "{title}");
        assert_eq!(episodes(title), [episode], "{title}");
    }
}

/// An `E` or `Ep` glued to a half episode's number marks it as `Ep 12.5`
/// does. With a version or a part's letter behind the fraction the mark
/// read as the whole episode, a tag's too.
#[test]
fn a_mark_glued_to_a_half_episodes_number_is_no_whole_episode() {
    for (title, name) in [
        (
            "[Exiled-Destiny]_Durarara!!_Ep12.5_(11A71044).mkv",
            "Durarara!!",
        ),
        (
            "[Exiled-Destiny]_Durarara!!_X2_Shou_Ep04.5_(A53CA1DD).mkv",
            "Durarara!! X2 Shou",
        ),
        ("Show Title Ep02.5.mkv", "Show Title"),
        ("Show Title - E02.5 [BD].mkv", "Show Title"),
        (
            "Show.Title.E02.5.1080p.WEB-DL.AAC2.0.H.264.mkv",
            "Show Title",
        ),
        ("[Group] Show Title [E02.5 1080p].mkv", "Show Title"),
        ("[Group] Show Title Ep24.9 Recap [1080p].mkv", "Show Title"),
        ("[Group] Show Title - Ep02.5v2 [1080p].mkv", "Show Title"),
        ("[Group] Show Title [Ep02.5v2][1080p].mkv", "Show Title"),
        ("[Group] Show Title Ep16.5A [1080p].mkv", "Show Title"),
        ("[Group] Show Title - S01E02.5v2 [1080p].mkv", "Show Title"),
        ("Mob Psycho 100 Ep02.5 [BD].mkv", "Mob Psycho 100"),
        ("Mob Psycho 100 S01E02.5v2 [BD].mkv", "Mob Psycho 100"),
    ] {
        let parsed = parse(title);
        assert!(parsed.half_episode, "{title}");
        assert!(episodes(title).is_empty(), "{title}");
        let span = super::file_mode::parse_episode_span(&title.to_lowercase());
        assert_eq!(span, None, "{title}");
        assert_eq!(parsed.series_title.as_deref(), Some(name), "{title}");
    }
}

/// Behind the episode of a dotted name stand the audio's channels and the
/// episode's title as well.
#[test]
fn a_dotted_number_behind_an_episode_is_no_half_of_it() {
    for (title, half) in [
        ("Show.Title.S01E02.5.1.AAC.1080p.WEB-DL.H.264.mkv", false),
        ("Show.Title.S01E02.7.1.TrueHD.1080p.BluRay.x264.mkv", false),
        ("Show.Title.S01E02.3v3.1080p.WEB-DL.H.264.mkv", false),
        ("Show.Title.E02.3v3.1080p.WEB-DL.H.264.mkv", false),
        ("Show.Title.S01E02.5.1080p.WEB-DL.H.264.mkv", true),
        ("Show.Title.S01E02.9.1080p.WEB-DL.H.264.mkv", true),
        ("Show.Title.S01E02.5v2.1080p.WEB-DL.H.264.mkv", true),
    ] {
        assert_eq!(parse(title).half_episode, half, "{title}");
        let span = super::file_mode::parse_episode_span(&title.to_lowercase());
        let whole = (!half).then_some((2, 2));
        assert_eq!(span.map(|s| (s.first, s.last)), whole, "{title}");
    }
}

/// Such a mark says nothing of a release that names what it holds, and a
/// dotted name may only look like it holds one.
#[test]
fn a_half_episode_a_title_mentions_is_not_the_release() {
    for title in [
        "Show Title S01 + E05.5 [BD]",
        "Show Title S01-S02 (E05.5) [BD]",
        "Show Title S01 (E05.5 included) [BD]",
        "Show Title S01 (E05.5) [Batch]",
        "Show Title 01-12 (E05.5) [BD]",
    ] {
        let parsed = parse(title);
        assert!(!parsed.half_episode && parsed.is_batch(), "{title}");
    }
    for (title, episode) in [
        ("Show Title - 13 (E12.5) [BD].mkv", 13),
        ("Show Title - 05 - E04.5 Title [BD].mkv", 5),
        ("Show Title OVA 01 (Ep12.5) [BD].mkv", 1),
        (
            "That Time I Got Reincarnated as a Slime - S00E07 - (S1 Recap E24.9).mkv",
            7,
        ),
        ("Show.Title.E02.1080p.E-AC3.5.1.x264.mkv", 2),
        ("Show Title E02v2 [1080p E-AC3 5.1].mkv", 2),
        (
            "Rurouni.Kenshin.(2023).E24.11é.de.Meiji.14.de.Maig.WEBRip.CS.x264-H3AsO3",
            24,
        ),
    ] {
        assert!(!parse(title).half_episode, "{title}");
        let span = super::file_mode::parse_episode_span(&title.to_lowercase());
        assert_eq!(
            span.map(|s| (s.first, s.last)),
            Some((episode, episode)),
            "{title}"
        );
    }
    for title in [
        "Show.Title.E02.5.1Ch.BluRay.x264.mkv",
        "Show.Title.E06.3.Beers.For.Batali.1080p.WEB-DL.mkv",
        "[UQW] Honzuki no Gekokujou Season 1 - OVA (Ep14.5) [BDRip 1080p HEVC-YUV420P10 FLAC].mkv",
    ] {
        assert!(!parse(title).half_episode, "{title}");
    }
}

/// A height without its `p` between the year and the metadata is the
/// resolution. An episode of that number is written with one beside it, or
/// with no year before it.
#[test]
fn a_height_after_the_year_is_the_resolution() {
    let read = |title: &str| {
        let parsed = parse(title);
        let file = super::file_mode::parse_episode_span(&title.to_lowercase());
        (
            parsed.resolution,
            parsed.ambiguous_number,
            file.map(|s| s.first),
        )
    };
    for (title, resolution) in [
        (
            "Violet.Evergarden.Gaiden.2019.1080..Dual.Audio.BDRip.10.bits.DD.x265-EMBER.mkv",
            1080,
        ),
        ("Film.Title.2019.720.BDRip.x264.mkv", 720),
    ] {
        assert_eq!(read(title), (Some(resolution), None, None), "{title}");
    }
    for (title, resolution, episode) in [
        ("One.Piece.1999.1080.WEB.720p.mkv", 720, 1080),
        ("One.Piece.480.HDTV.x264.mkv", 480, 480),
    ] {
        assert_eq!(
            read(title),
            (Some(resolution), Some(episode), Some(episode)),
            "{title}"
        );
    }
}

/// `Part2` in one word and `P2` after a dash are the season's part, as
/// `Part 2` and `S3 P2` are.
#[test]
fn a_part_is_read_glued_and_across_a_dash() {
    for (title, season, episode) in [
        ("[OtakuSubs] Shingeki no Kyojin S3 - P2 E05", 3, 5),
        (
            "[NC-Raws] Re：从零开始的异世界生活 第二季 Part2 / Re Zero kara Hajimeru Isekai Seikatsu S02 - 10",
            2,
            10,
        ),
        ("[Group] Series Title S2 Part2 - 05 [1080p].mkv", 2, 5),
        ("[Group] Series Title S2 P2 - 05 [1080p].mkv", 2, 5),
    ] {
        let parsed = parse(title);
        assert_eq!(parsed.seasons.part, Some(2), "{title}");
        assert_eq!(parsed.season_hint(), Some(season), "{title}");
        assert_eq!(episodes(title), [episode], "{title}");
    }
    // No season before it: not a part.
    let title = "[Group] Series Title - 05 - P2 [1080p].mkv";
    assert_eq!(parse(title).seasons.part, None);
    assert_eq!(episodes(title), [5]);
}

/// A lone bracketed number does not beat what the title says it holds: a
/// range written before it, or a picture height that lost its `p`.
#[test]
fn a_lone_bracketed_number_is_not_the_episode_of_a_pack() {
    for (title, first, last, height) in [
        (
            "Fullmetal Alchemist Brotherhood 1-64 [Multi-Audio][7][Multi-Subs][22][BDrip HEVC 10bits]",
            1,
            64,
            None,
        ),
        (
            "[HorribleSubs] Parasyte - the maxim 1-24 [1080] (Unofficial Batch)",
            1,
            24,
            Some(1080),
        ),
        (
            "[AT] Back Arrow 01 ~ 24 [720] (Legendado)",
            1,
            24,
            Some(720),
        ),
    ] {
        let parsed = parse(title);
        assert!(parsed.is_batch(), "{title}");
        assert_eq!(
            episodes(title),
            (first..=last).collect::<Vec<_>>(),
            "{title}"
        );
        assert_eq!(parsed.resolution, height, "{title}");
    }
    for (title, height, batch) in [
        (
            "Kimi ni Todoke - From Me to You - S1-2 [1080][Dual-Audio][Multi-Subs][KiChiDo]",
            1080,
            true,
        ),
        (
            "[HorribleSubs] The IDOLM@STER Series [480] [Unofficial Batch]",
            480,
            true,
        ),
        (
            "[FreakCrSuBuS] Minami Kamakura Koukou Joshi Jitensha-bu [1080][Multisub]",
            1080,
            false,
        ),
        (
            "[denisplay] Detective Conan Movie 01 - The Timed Skyscraper (1997) (Remastered) [20th] [1080] [AV1].mkv",
            1080,
            false,
        ),
    ] {
        let parsed = parse(title);
        assert_eq!(parsed.is_batch(), batch, "{title}");
        assert!(episodes(title).is_empty(), "{title}");
        assert_eq!(parsed.resolution, Some(height), "{title}");
    }
}

/// The same numbers where they are the episode: the title states its
/// height elsewhere, writes everything in brackets, or has nothing beside
/// the number; and a range that is part of the show's name.
#[test]
fn a_lone_bracketed_number_stays_the_episode() {
    for (title, episode) in [
        ("[One Piece][1080][1080P][MP4]", 1080),
        ("[Group][One Piece][480][BIG5][RMVB]", 480),
        ("[Group] One Piece [1080]", 1080),
        ("[Group] One Piece [1080][1080p][HEVC]", 1080),
        ("[Group] Show Title [07][Multi-Subs]", 7),
        ("[Group] Tatsuki Fujimoto 17-26 [01][1080p]", 1),
    ] {
        assert_eq!(episodes(title), [episode], "{title}");
        assert!(!parse(title).is_batch(), "{title}");
    }
}

/// An episode named in a pack's note is not the release's: the season or
/// the range the title gives is what it holds.
#[test]
fn an_episode_in_a_packs_note_is_not_the_release() {
    for (title, seasons, held) in [
        (
            "Michiko and Hatchin S01 (hchcsen fixed E21) (BDRip 1080p x264 Hi10P FLAC) (Dual Audio) [Angelic]",
            vec![1],
            vec![],
        ),
        (
            "Dead Dead Demons Dededede Destruction (Series + Episode 0) [BD 1080p HEVC 10-bit AAC] (Dual Audio) [Multi Subs]",
            vec![],
            vec![],
        ),
        (
            "[Buddy Waters] Zaregoto 01 - The Beheading Cycle 01-08 END (Corrected ep 7)",
            vec![],
            (1..=8).collect(),
        ),
        (
            "[Group] Show Title [01-12] (fixed E07) [1080p]",
            vec![],
            (1..=12).collect(),
        ),
        (
            "[Anime Time] Jujutsu Kaisen (Season 1,2,3 & Fixed S03E05,S03E06 + Movie) [BD] [Dual Audio][1080p][HEVC 10bit x265][OPUS][Eng Sub] [Batch]",
            vec![1, 2, 3],
            vec![],
        ),
    ] {
        let parsed = parse(title);
        assert!(parsed.is_batch(), "{title}");
        assert_eq!(episodes(title), held, "{title}");
        assert_eq!(parsed.seasons.numbers, seasons, "{title}");
    }
    // One episode, mended or not, stays that episode.
    for (title, episode) in [
        ("HighScoreGirl II Ep1 fixed", 1),
        ("[Group] Show Title (fixed E07) [1080p]", 7),
        ("[Group] Show Title S01E21 (fixed E21) [1080p]", 21),
        ("[Group] Show Title S2 - 05 (fixed E05) [1080p]", 5),
        ("[Group] Show Title [07] (fixed E07) [1080p]", 7),
        // The other name's own number, in a bracket with no such word.
        ("[Group] Show Title S3 (Other Title Episode 43) [1080p]", 43),
    ] {
        assert_eq!(episodes(title), [episode], "{title}");
        assert!(!parse(title).is_batch(), "{title}");
    }
}

/// `01 - 12` is a range after whatever can end a name or a marker, and one
/// episode where the padded number is the marker's or the name's own.
#[test]
fn a_padded_number_opens_a_range_after_any_end_of_the_name() {
    for (title, first, last) in [
        (
            "[OTR] Kubikiri Cycle ~Aoiro Savant to Zaregoto Tsukai~ 01 - 08 (BDRip 1080p x265 10bit AAC)",
            1,
            8,
        ),
        ("[Group] Show Title (2019) 01 - 12 [1080p]", 1, 12),
        ("[Group] Show Title [BD] 01 - 12 [1080p]", 1, 12),
        ("[Group] Show Title!! 01 - 26 [1080p]", 1, 26),
        ("[Group] Show Title 2nd Season 01 - 12 [1080p]", 1, 12),
        ("[Group] Show Title Season 2 01 - 12 [1080p]", 1, 12),
        ("[Group] Show Title Part 2 01 - 12 [1080p]", 1, 12),
        ("[Group] Show Title 100 01 - 12 [1080p]", 1, 12),
    ] {
        assert!(parse(title).is_batch(), "{title}");
        assert_eq!(
            episodes(title),
            (first..=last).collect::<Vec<_>>(),
            "{title}"
        );
    }
    for (title, episode) in [
        ("[Group] Show Title Season 02 - 05 [1080p]", 5),
        ("[Group] Show Title Part 02 - 05 [1080p]", 5),
        ("[Group] Show Title 100 - 05 [1080p]", 5),
        ("[Group] Chihayafuru 2 - 05 [1080p]", 5),
    ] {
        assert!(!parse(title).is_batch(), "{title}");
        assert_eq!(episodes(title), [episode], "{title}");
    }
}

/// A title that lists what it holds, a tag for each episode or numbers
/// joined by `+`, `&` or a comma, holds all of them.
#[test]
fn listed_episodes_are_all_read() {
    for (title, held) in [
        (
            "Uma Musume Cinderella Gray S01 1080p BDRip DDP5.1 x264 (Vol 6 & Vol 7) (Multi-Subs) (Umamusume: Cinderella Gray) (S01E17 S01E18 S01E19 S01E20 S01E21 S01E22 S01E23)",
            (17..=23).collect::<Vec<_>>(),
        ),
        (
            "Uma Musume Cinderella Gray S01 1080p BDRip DDP5.1 x264 (Vol 5) (Multi-Subs) (Umamusume: Cinderella Gray) (S01E14 S01E15 S01E16)",
            vec![14, 15, 16],
        ),
        (
            "[qiko] One Piece - Loguetown (Ep. 0045 + 0048 - 0053) [R2J DVDrip x264 AC3]",
            vec![45, 48, 49, 50, 51, 52, 53],
        ),
        (
            "[Obscurerips] Slam Dunk Episode 1-14,16-20 (DVDrip) [Dual Audio (Geneon dub)]",
            (1..=14).chain(16..=20).collect(),
        ),
        ("[Okay-Subs] Ishuzoku Reviewers Episodes 1&2", vec![1, 2]),
    ] {
        assert!(parse(title).is_batch(), "{title}");
        assert_eq!(episodes(title), held, "{title}");
    }
}

/// A second tag that is no further episode, and a count of something else,
/// leave the release its one episode.
#[test]
fn a_stray_second_number_is_no_list() {
    for (title, episode) in [
        ("[Group] Show Title S02E05 (S01E17) [1080p]", 5),
        ("[Group] Show Title S01E17 (S01E05) [1080p]", 17),
        ("[Group] Show Title S01E17 (S02E05) [1080p]", 17),
        ("[Group] Show Title S01E05 (S01E17) [1080p]", 5),
        ("Show Title S01E05 S01E05v2 1080p", 5),
        ("[Group] Show Title Episode 5 + 7 OVAs [1080p]", 5),
        ("[Group] Show Title Ep 05 + 12 Specials [1080p]", 5),
    ] {
        assert_eq!(episodes(title), [episode], "{title}");
        assert!(!parse(title).is_batch(), "{title}");
    }
    // A file keeps its first episode.
    let file = crate::file_mode::parse_episode_span("show title s01e05 s01e06.mkv");
    assert_eq!(file.map(|s| (s.first, s.last)), Some((5, 5)));
}

/// A part written right behind its season in a bracket is the pack's.
#[test]
fn a_note_names_the_part_of_its_season() {
    for (title, part) in [
        (
            "[Judas] Spy x Family (Season 1 Part 2) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
            Some(2),
        ),
        (
            "[EMBER] 86 - Eighty Six (2021) (Season 1 Part 02) [1080p] [Dual Audio HEVC WEBRip DDP] (86 Part 2) (Batch)",
            Some(2),
        ),
        (
            "[EMBER] Sakamoto Days (2025) (Season 1 | Part 02) [1080p] [Dual Audio HEVC WEBRip DDP] (Sakamoto Days Part 2) (Batch)",
            Some(2),
        ),
        (
            "[neoHEVC] Mushoku Tensei - Jobless Reincarnation [Season 1 Part 2 + Special] [BD 1080p x265 HEVC AAC] [Dual Audio]",
            Some(2),
        ),
        // Both parts.
        (
            "[neoHEVC] 86 Eighty Six [Season 1 Part 1 + 2 + Specials] [BD 1080p x265 HEVC AAC] [Dual Audio]",
            None,
        ),
        (
            "[EMBER] Shingeki no Kyojin (2023) (Season 4 Part 03+04) [BDRip] [1080p Dual Audio HEVC 10 bits DDP] (Attack on Titan Season 4 Part 4 | Shingeki no Kyojin: The Final Season - Kanketsu-hen Kouhen) (Batch)",
            None,
        ),
        (
            "[Golumpa] Re:ZERO -Starting Life in Another World- S02 [English Dub] [CR WEB-DL 720p] - (The Complete Season 2 - Part 1 & Part 2) - Unofficial Batch",
            None,
        ),
        // The episode's own title, and a part of no season.
        (
            "JUJUTSU KAISEN S03E08 Tokyo Colony No 1-Part 2 1080p CR WEB-DL AAC2.0 H 264-VARYG (Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen, Multi-Subs)",
            None,
        ),
        (
            "[ToonsHub] Grotesqqque (2026) (Part 2: YOROSHIKU Girl) 1080p NF WEB-DL AAC2.0 H.264 (Japanese Sub)",
            None,
        ),
    ] {
        assert_eq!(parse(title).seasons.noted_part, part, "{title}");
    }
}
