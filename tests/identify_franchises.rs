//! `services::identify` against real franchises.
//!
//! `tests/fixtures/franchises/<name>.json` holds a trimmed AniList graph
//! per franchise (entries with their titles, synonyms, format, counts and
//! years; relation edges; TVDB seasons from anibridge; curated offsets
//! from anime-relations), vendored by the ignored `fetch_franchise_fixtures`.
//! The table below is real release titles (the AnimeTosho corpus unless a
//! row says otherwise) and the verdict each should get; it is the
//! acceptance test for the rule.

use std::path::PathBuf;

use ryokan::services::identify::{self, FranchiseGraph, Tier, Verdict};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct Fixture {
    name: String,
    roots: Vec<i64>,
    #[serde(flatten)]
    graph: FranchiseGraph,
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/franchises")
}

fn load(name: &str) -> FranchiseGraph {
    let path = fixture_dir().join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let fixture: Fixture = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    fixture.graph
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Target,
    Rival(Tier, i64),
    /// An entry the franchise doesn't have, by the year in the title or
    /// the number its name ends in.
    AnotherShow,
    Spans,
    Ambiguous(i64),
    Neither,
}

fn matches(verdict: &Verdict, expect: Expect) -> bool {
    match (verdict, expect) {
        (Verdict::Target, Expect::Target)
        | (Verdict::Spans, Expect::Spans)
        | (Verdict::Neither, Expect::Neither) => true,
        (Verdict::Rival(r), Expect::Rival(tier, entry)) => r.tier == tier && r.entry == Some(entry),
        (Verdict::Rival(r), Expect::AnotherShow) => r.entry.is_none(),
        (Verdict::Ambiguous { entry, .. }, Expect::Ambiguous(e)) => *entry == e,
        _ => false,
    }
}

use Expect::{Ambiguous, AnotherShow, Neither, Rival, Spans, Target};
use Tier::{Marker, NamesFully, NamesMore, Structure};

/// `(franchise, target AniList id, title, expected)`. Titles are from
/// the AnimeTosho corpus unless the row's comment says otherwise.
const CASES: &[(&str, i64, &str, Expect)] = &[
    // The franchise title alone is the 2012 series' name. (Constructed.)
    (
        "jojo",
        210482,
        "[Group] JoJo no Kimyou na Bouken - 01-03 [1080p]",
        Rival(NamesFully, 14719),
    ),
    // TVDB's season 6 and the TVDB show's first year are Steel Ball Run's.
    (
        "jojo",
        210482,
        "JoJos Bizarre Adventure (2012) S06E04 1080p NF WEB-DL MULTi AAC2.0 AV1 (Multi-Audio / Dual-Audio, Multi-Subs) (JoJo no Kimyou na Bouken: Steel Ball Run) (Weekly) [Trix]",
        Target,
    ),
    (
        "jojo",
        210482,
        "JoJos Bizarre Adventure S06E03 The Desert-Born Outlaws 1080p NF WEB-DL DUAL AAC2.0 H.264-VARYG (JoJo no Kimyou na Bouken Part 5: Ougon no Kaze, Dual-Audio, Multi-Subs)",
        Target,
    ),
    // The sequel's subtitle names more than the first season's name.
    (
        "jujutsu-kaisen",
        113415,
        "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 08 [1080p CR WEB-DL AVC AAC][MultiSub][96DFDC37]",
        Rival(NamesMore, 172463),
    ),
    (
        "jujutsu-kaisen",
        113415,
        "JUJUTSU KAISEN S03E08 Tokyo Colony No 1-Part 2 1080p CR WEB-DL AAC2.0 H 264-VARYG (Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen, Multi-Subs)",
        Rival(Structure, 172463),
    ),
    // The second cour named in a note after the first cour's whole name:
    // the note's words are the only ones that tell the two apart. (Nyaa.)
    (
        "jojo",
        20474,
        "[AnimeSkulls] Jojo's Bizarre Adventure Stardust Crusaders (Battle In Egypt) Episode 01 [1080p] [Dual.Audio] [x265] [RD]",
        Rival(NamesFully, 20799),
    ),
    (
        "jojo",
        20799,
        "[AnimeSkulls] Jojo's Bizarre Adventure Stardust Crusaders (Battle In Egypt) Episode 01 [1080p] [Dual.Audio] [x265] [RD]",
        Target,
    ),
    // The second cour's weekly goes by the show's name, under the season
    // both cours share: only the number says which. (Nyaa.)
    (
        "chitose",
        198727,
        "Chitose Is in the Ramune Bottle S01E16 1080p CR WEB-DL AAC2.0 H.264-VARYG (Chitose-kun wa Ramune Bin no Naka, Multi-Subs)",
        Target,
    ),
    (
        "chitose",
        180082,
        "Chitose Is in the Ramune Bottle S01E16 1080p CR WEB-DL AAC2.0 H.264-VARYG (Chitose-kun wa Ramune Bin no Naka, Multi-Subs)",
        Rival(Structure, 198727),
    ),
    // Sibling-overlap cases. (Constructed.)
    (
        "jujutsu-kaisen",
        113415,
        "[Group] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 06 [1080p CR WEBRip HEVC AAC].mkv",
        Rival(NamesMore, 172463),
    ),
    (
        "jujutsu-kaisen",
        113415,
        "[Group] Jujutsu Kaisen - 06 [1080p].mkv",
        Target,
    ),
    (
        "jujutsu-kaisen",
        172463,
        "[Group] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 06 [1080p].mkv",
        Target,
    ),
    // 24 + 23 episodes before it: 56 is the third season's ninth.
    (
        "jujutsu-kaisen",
        172463,
        "[SubsPlease] Jujutsu Kaisen - 56 (1080p) [0F106B43].mkv",
        Target,
    ),
    // A `Part 2` in the episode's own title is no claim about the show
    // (the third season's English name says Part 1). (Constructed.)
    (
        "jujutsu-kaisen",
        172463,
        "[Group] Jujutsu Kaisen - 51 - Tokyo Colony Part 2 (1080p)",
        Target,
    ),
    // The third Kizumonogatari film, numbered as a part.
    (
        "monogatari",
        9260,
        "(HI10)_Kizumonogatari_-_03_(BD_1080p)_(ReinForce-Tactical).mkv",
        Rival(Structure, 21400),
    ),
    (
        "monogatari",
        21400,
        "(HI10)_Kizumonogatari_-_03_(BD_1080p)_(ReinForce-Tactical).mkv",
        Target,
    ),
    // The Final Chapters' first special, in absolute numbering.
    (
        "shingeki-no-kyojin",
        146984,
        "[Anime Chap] Shingeki no Kyojin (Attack on Titan) The Final Season - Part 3 - Episode 88 [WEB 1080p] OP Lyrics (S04E88)",
        Target,
    ),
    // The year is the remake's.
    (
        "fruits-basket",
        120,
        "[Leopard-Raws] Fruits Basket (2019) - 25 END (TX 1280x720 x264 AAC).mp4",
        Rival(Structure, 105334),
    ),
    // The remake's third season, two sequels away from the entry the 2001
    // series is related to. (https://nyaa.si/view/1401133)
    (
        "fruits-basket",
        120,
        "[Erai-raws] Fruits Basket the Final - 12 [1080p].mkv",
        Rival(NamesMore, 124194),
    ),
    (
        "fruits-basket",
        124194,
        "[Erai-raws] Fruits Basket the Final - 12 [1080p].mkv",
        Target,
    ),
    // The same on a pack of the remake's three seasons, which spans the
    // remake's entries and none of the 2001 series'.
    (
        "fruits-basket",
        120,
        "[sekkusu&ok] Fruits Basket (2019) S1 & S2 & S3 (The Final) - [Multi-Subs + VOSTFR] [1080p WEB-DL]",
        Rival(Structure, 105334),
    ),
    (
        "fruits-basket",
        105334,
        "[sekkusu&ok] Fruits Basket (2019) S1 & S2 & S3 (The Final) - [Multi-Subs + VOSTFR] [1080p WEB-DL]",
        Spans,
    ),
    // A pack dated by the first season it holds.
    (
        "shingeki-no-kyojin",
        16498,
        "[EMBER] Shingeki no Kyojin (2013-2021) (Season 1+2+3+4 {Part 1}) [BDRip] [1080p Dual Audio HEVC 10 bits] (Attack on Titan)",
        Spans,
    ),
    // The year is the film's, listed behind the seasons.
    (
        "kimetsu-no-yaiba",
        101922,
        "[Xspitfire911] Kimetsu No Yaiba S01 > S04 + FILM Mugenjou Hen 2025 BDRIP 1080p X265 10bit VOSTFR",
        Spans,
    ),
    // Same words, both long enough, but the name is the 1999 series'
    // exactly (the 2011 one is `HUNTER×HUNTER (2011)`): Sonarr's reading.
    // An alternate title on the 2011 series restores the tie.
    (
        "hunter-x-hunter",
        11061,
        "[DP] Hunter x Hunter - 003 [Multi Subs][Tri Audio][BDRip][1080p][Hi10][FLAC/EAC3]",
        Rival(NamesFully, 136),
    ),
    (
        "hunter-x-hunter",
        136,
        "[DP] Hunter x Hunter - 003 [Multi Subs][Tri Audio][BDRip][1080p][Hi10][FLAC/EAC3]",
        Target,
    ),
    // The first two seasons' names differ by a question mark, and the
    // third's (`Kaguya-sama wa Kokurasetai: Ultra Romantic`) leaves the
    // fewest words unsaid, so it is the closest of the ties.
    // (Constructed.)
    (
        "kaguya-sama",
        112641,
        "[Group] Kaguya-sama wa Kokurasetai - 05 [1080p].mkv",
        Ambiguous(125367),
    ),
    (
        "kaguya-sama",
        101921,
        "[Group] Kaguya-sama wa Kokurasetai - 05 [1080p].mkv",
        Ambiguous(125367),
    ),
    // Part 2 is named only by its marker, which the title doesn't state.
    (
        "spy-x-family",
        142838,
        "[GJM-Kaleido] Spy x Family - 05 (WEB 1080p) [EFCDA5AA].mkv",
        Rival(Structure, 140960),
    ),
    // An episode 0 a pack brings along is outside every entry's count. The
    // rest is the season's, and an announced part's only as much as the same
    // pack from 1 is. (The first two: Nyaa.)
    (
        "one-punch-man",
        153800,
        "[SubsPlease] One-Punch Man S3 (00-12) (1080p) [Batch]",
        Target,
    ),
    (
        "one-punch-man",
        204747,
        "[SubsPlease] One-Punch Man S3 (00-12) (1080p) [Batch]",
        Ambiguous(153800),
    ),
    (
        "fate-zero",
        19603,
        "[UTW]_Fate_stay_night_Unlimited_Blade_Works_-_00-12_[BD][h264-1080p][FLAC]",
        Target,
    ),
    // A note names the pack's cour behind its season: the second cour's
    // pack is not the first's, whose name says no part. (Nyaa.)
    (
        "spy-x-family",
        140960,
        "[Judas] Spy x Family (Season 1 Part 2) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
        Rival(Structure, 142838),
    ),
    (
        "spy-x-family",
        142838,
        "[Judas] Spy x Family (Season 1 Part 2) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
        Target,
    ),
    (
        "spy-x-family",
        140960,
        "[Judas] Spy x Family (Season 1 Part 1) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
        Target,
    ),
    (
        "spy-x-family",
        142838,
        "[Judas] Spy x Family (Season 1 Part 1) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
        Rival(Marker, 140960),
    ),
    (
        "mushoku-tensei",
        108465,
        "[Anime Time] Mushoku Tensei - Jobless Reincarnation (Season 1 Part 2) [1080p][HEVC 10bit x265][AAC][Multi Sub] [Batch]",
        Rival(Structure, 127720),
    ),
    (
        "mushoku-tensei",
        108465,
        "[neoHEVC] Mushoku Tensei: Jobless Reincarnation [Season 1 Part 2 + Special] [BD 1080p x265 HEVC AAC] [Dual Audio] Mushoku Tensei: Isekai Ittara Honki Dasu",
        Rival(Structure, 127720),
    ),
    (
        "mushoku-tensei",
        108465,
        "[EMBER] Mushoku Tensei: Jobless Reincarnation (2021) (Season 1 | Part 02) [1080p] [Dual Audio HEVC WEBRip] (Batch)",
        Rival(Structure, 127720),
    ),
    // Both cours, and the season's own first cour. (Constructed.)
    (
        "mushoku-tensei",
        108465,
        "[neoHEVC] Mushoku Tensei: Jobless Reincarnation [Season 1 Part 1 + 2] [BD 1080p x265 HEVC AAC] [Dual Audio]",
        Target,
    ),
    (
        "mushoku-tensei",
        146065,
        "[Group] Mushoku Tensei: Jobless Reincarnation (Season 2 Part 2) [1080p] (Batch)",
        Rival(Structure, 166873),
    ),
    // Another show sharing a word.
    (
        "mushoku-tensei",
        108465,
        "[SubsPlease] Mushoku no Eiyuu - 01 (480p) [31FFF7DB].mkv",
        Neither,
    ),
    // Packs across seasons, written in CJK and Latin.
    (
        "kaguya-sama",
        101921,
        "[Furretar] 中台粤配 - 辉夜姬想让人告白 天才们的恋爱头脑战 (Kaguya-sama wa Kokurasetai) (Season 1-3) (Mandarin Chinese Mainland + Taiwanese + Cantonese Dub) (Matching Soft Subs) [國語][粵語][国语][CHS][簡字][中文配音][中配版] (輝夜姬想讓人告白～天才們的戀愛頭腦戰～) (Love is War)",
        Spans,
    ),
    (
        "spy-x-family",
        140960,
        "[Furretar] 中台粤配 - 间谍过家家 (Spy Family) (Season 1-2 + Movie) (Mainland + Taiwanese Mandarin + Cantonese Chinese Dub) (Matching Soft Subs) [國語][粵語][国语][中配版] (間諜家家酒)",
        Spans,
    ),
    // TVDB seasons name later entries.
    (
        "oshi-no-ko",
        182587,
        "OSHI NO KO S03E01 Down Bad 1080p CR WEB-DL DUAL AAC2.0 H 264-VARYG ([Oshi no Ko], Dual-Audio, Multi-Subs)",
        Target,
    ),
    (
        "oshi-no-ko",
        150672,
        "OSHI NO KO S03E01 Down Bad 1080p CR WEB-DL DUAL AAC2.0 H 264-VARYG ([Oshi no Ko], Dual-Audio, Multi-Subs)",
        Rival(Structure, 182587),
    ),
    (
        "dr-stone",
        172019,
        "[ASW] Dr. Stone S4 - 07 [1080p HEVC x265 10Bit][AAC]",
        Target,
    ),
    (
        "dr-stone",
        105333,
        "[ASW] Dr. Stone S4 - 07 [1080p HEVC x265 10Bit][AAC]",
        Rival(Structure, 172019),
    ),
    (
        "mushoku-tensei",
        178789,
        "Mushoku Tensei Jobless Reincarnation S03E03 MULTi AD 1080p CR WEB-DL AAC2.0 H.264-Tsundere-Raws",
        Target,
    ),
    (
        "mushoku-tensei",
        108465,
        "Mushoku Tensei Jobless Reincarnation S03E03 MULTi AD 1080p CR WEB-DL AAC2.0 H.264-Tsundere-Raws",
        Rival(Structure, 178789),
    ),
    (
        "kimetsu-no-yaiba",
        101922,
        "[Leopard-Raws] Kimetsu no Yaiba - 25 RAW (BS11 1280x720 x264 AAC).mp4",
        Target,
    ),
    (
        "kimetsu-no-yaiba",
        142329,
        "[Leopard-Raws] Kimetsu no Yaiba - 25 RAW (BS11 1280x720 x264 AAC).mp4",
        Rival(Structure, 101922),
    ),
    (
        "fate-zero",
        10087,
        "Fate/Zero.S02.1080p.Blu-Ray.10-Bit.Dual-Audio.LPCM.x265-iAHD",
        Rival(Structure, 11741),
    ),
    // A pack of several seasons is for the seasons it holds.
    (
        "mushoku-tensei",
        108465,
        "[Anime Time] Mushoku Tensei Jobless Reincarnation (Season 1 & 2) [BD] [Dual Audio][1080p][HEVC 10bit x265][OPUS][Eng Sub] [Batch]  Mushoku Tensei: Isekai Ittara Honki Dasu",
        Spans,
    ),
    (
        "mushoku-tensei",
        178789,
        "[Anime Time] Mushoku Tensei Jobless Reincarnation (Season 1 & 2) [BD] [Dual Audio][1080p][HEVC 10bit x265][OPUS][Eng Sub] [Batch]  Mushoku Tensei: Isekai Ittara Honki Dasu",
        Rival(Structure, 108465),
    ),
    (
        "kimetsu-no-yaiba",
        101922,
        "[Tenrai-Sensei] Demon Slayer - Kimetsu no Yaiba S4+S5 [BD][1080p][HEVC 10bit x265][Dual Audio]  Katanakaji no Sato-hen (Swordsmith Village Arc) | Hashira Geiko-hen (Hashira Training Arc)",
        Rival(Structure, 145139),
    ),
    // A first cour released as 00 to 12: 13 is the next cour's.
    (
        "mushoku-tensei",
        146065,
        "[SubsPlease] Mushoku Tensei S2 - 12 (1080p) [BAA0EBAD].mkv",
        Target,
    ),
    (
        "mushoku-tensei",
        146065,
        "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv",
        Rival(Structure, 166873),
    ),
    (
        "mushoku-tensei",
        166873,
        "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv",
        Target,
    ),
    (
        "fate-zero",
        19603,
        "[HorribleSubs] Fate Stay Night - Unlimited Blade Works - 13 [1080p].mkv",
        Rival(Structure, 20792),
    ),
    // Two cours TVDB files as seasons 3 and 4: `S03` is the first's.
    (
        "kusuriya-no-hitorigoto",
        200927,
        "[ToonsHub] The Apothecary Diaries S03E09 1080p CR WEB-DL MULTi AAC2.0 H.264 (Kusuriya no Hitorigoto, Multi-Audio, Multi-Subs)",
        Rival(Structure, 195516),
    ),
    (
        "kusuriya-no-hitorigoto",
        200927,
        "The Apothecary Diaries S03E09 Problems Accumulate 1080p NF WEB-DL AAC2.0 H.264-VARYG (Kusuriya no Hitorigoto 3rd Season, Multi-Subs)",
        Rival(Structure, 195516),
    ),
    (
        "kusuriya-no-hitorigoto",
        195516,
        "[DKB] Kusuriya no Hitorigoto - S03E12 [1080p][END][HEVC x265 10bit][Multi-Subs][weekly]",
        Target,
    ),
    (
        "kusuriya-no-hitorigoto",
        195516,
        "[Yameii] The Apothecary Diaries - S03E10 [English Dub] [CR WEB-DL 1080p H264 AAC] [FEFAD6E8] (Kusuriya no Hitorigoto Season 3 | S3)",
        Target,
    ),
    // No TVDB tag: the cour is not said.
    (
        "kusuriya-no-hitorigoto",
        195516,
        "[Group] Kusuriya no Hitorigoto 3rd Season - 10 (1080p) [ABCD1234].mkv",
        Target,
    ),
    (
        "kusuriya-no-hitorigoto",
        200927,
        "[Group] Kusuriya no Hitorigoto 3rd Season Part 2 - 10 (1080p) [ABCD1234].mkv",
        Target,
    ),
    // A year after the first season ended, and no entry named so in full.
    (
        "shingeki-no-kyojin",
        16498,
        "[CameEsp] Shingeki no Kyojin - The Final Season (2023) - 02 [1080p][ESP-ENG][mkv].mkv",
        AnotherShow,
    ),
    // A box of the final season's three parts, counted from 1. (Nyaa.)
    (
        "shingeki-no-kyojin",
        16498,
        "[DBD-Raws][进击的巨人 最终季/Shingeki no Kyojin: The Final Season/進撃の巨人 The Final Season][01-28TV全集+完结篇+特典映像][1080P][BDRip][HEVC-10bit][简繁日双语外挂][FLAC][MKV](Attack on Titan The Final Season)",
        Rival(Structure, 110277),
    ),
    (
        "shingeki-no-kyojin",
        20958,
        "[DBD-Raws][进击的巨人 最终季/Shingeki no Kyojin: The Final Season/進撃の巨人 The Final Season][01-28TV全集+完结篇+特典映像][1080P][BDRip][HEVC-10bit][简繁日双语外挂][FLAC][MKV](Attack on Titan The Final Season)",
        Rival(Structure, 110277),
    ),
    (
        "shingeki-no-kyojin",
        110277,
        "[DBD-Raws][进击的巨人 最终季/Shingeki no Kyojin: The Final Season/進撃の巨人 The Final Season][01-28TV全集+完结篇+特典映像][1080P][BDRip][HEVC-10bit][简繁日双语外挂][FLAC][MKV](Attack on Titan The Final Season)",
        Spans,
    ),
    (
        "shingeki-no-kyojin",
        131681,
        "[DBD-Raws][进击的巨人 最终季/Shingeki no Kyojin: The Final Season/進撃の巨人 The Final Season][01-28TV全集+完结篇+特典映像][1080P][BDRip][HEVC-10bit][简繁日双语外挂][FLAC][MKV](Attack on Titan The Final Season)",
        Spans,
    ),
    // The same box, its range right after the words. (Nyaa.)
    (
        "shingeki-no-kyojin",
        16498,
        "[Sunshine] Shingeki no Kyojin - The Final Season 1-28",
        Rival(Structure, 110277),
    ),
    (
        "shingeki-no-kyojin",
        110277,
        "[Sunshine] Shingeki no Kyojin - The Final Season 1-28",
        Target,
    ),
    (
        "shingeki-no-kyojin",
        146984,
        "[Sunshine] Shingeki no Kyojin - The Final Season 1-28",
        Rival(NamesFully, 110277),
    ),
    // The final season in brackets, beside the first season's name. (Nyaa.)
    (
        "shingeki-no-kyojin",
        16498,
        "[AnimeRG] Shingeki no Kyojin (The Final Season) - 08 [1080p 10bit Dual Audio] (Attack on Titan - 67).mkv",
        Rival(Structure, 110277),
    ),
    (
        "shingeki-no-kyojin",
        110277,
        "[AnimeRG] Shingeki no Kyojin (The Final Season) - 08 [1080p 10bit Dual Audio] (Attack on Titan - 67).mkv",
        Target,
    ),
    // Dated by the year it began, where AniList has the next. (Nyaa.)
    (
        "shingeki-no-kyojin",
        16498,
        "Attack on Titan/Shingeki no Kyojin The Final Season/Season 4/S04 - 2020 1080p WEBRip 10bits x265-Rapta",
        Rival(Structure, 110277),
    ),
    (
        "shingeki-no-kyojin",
        110277,
        "Attack on Titan/Shingeki no Kyojin The Final Season/Season 4/S04 - 2020 1080p WEBRip 10bits x265-Rapta",
        Target,
    ),
    // One part of it, the words in brackets and the part after them. (Nyaa.)
    (
        "shingeki-no-kyojin",
        131681,
        "[BlurayDesuYo] Shingeki no Kyojin (The Final Season) - Part 1 (BD 1920x1080 x265 10bit FLAC)",
        Rival(Structure, 110277),
    ),
    (
        "shingeki-no-kyojin",
        110277,
        "[BlurayDesuYo] Shingeki no Kyojin (The Final Season) - Part 1 (BD 1920x1080 x265 10bit FLAC)",
        Target,
    ),
    (
        "shingeki-no-kyojin",
        110277,
        "[Marchi&NB] Shingeki no Kyojin, The Final Season [Part Two] - Bluray (Arabic Subtitle)",
        Rival(Structure, 131681),
    ),
    (
        "shingeki-no-kyojin",
        131681,
        "[Marchi&NB] Shingeki no Kyojin, The Final Season [Part Two] - Bluray (Arabic Subtitle)",
        Target,
    ),
    // The part after the season's number. (Nyaa.)
    (
        "shingeki-no-kyojin",
        110277,
        "[Anime Time] Attack on Titan (Season 4) Part 2 [Dual Audio][BD][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch] Shingeki No Kyojin The Final Season",
        Rival(Structure, 131681),
    ),
    (
        "shingeki-no-kyojin",
        131681,
        "[Anime Time] Attack on Titan (Season 4) Part 2 [Dual Audio][BD][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch] Shingeki No Kyojin The Final Season",
        Target,
    ),
    // Its last special keeps the release that counts the specials. (Nyaa.)
    (
        "shingeki-no-kyojin",
        162314,
        "[SubsPlease] Shingeki no Kyojin - The Final Season Part 3 - 02 (1080p) [49B60365].mkv",
        Target,
    ),
    // The other special, its part in brackets and the show's tag. (Nyaa.)
    (
        "shingeki-no-kyojin",
        146984,
        "[Yacef] Shingeki no Kyojin (Attack on Titan): The Final Season Part 3 - SP2 (S04E30) (WEB - HEVC x265 10bit)",
        Rival(Structure, 162314),
    ),
    // Its second part, not season 2 and not its last special. (Nyaa.)
    (
        "shingeki-no-kyojin",
        20958,
        "[AnaF] Shingeki no Kyojin - The Final Season 2 - 01 [B7F41CBC].mkv",
        Rival(Structure, 131681),
    ),
    (
        "shingeki-no-kyojin",
        131681,
        "[AnaF] Shingeki no Kyojin - The Final Season 2 - 01 [B7F41CBC].mkv",
        Target,
    ),
    (
        "shingeki-no-kyojin",
        162314,
        "[AnaF] Shingeki no Kyojin - The Final Season 2 - 01 [B7F41CBC].mkv",
        Rival(Structure, 131681),
    ),
    // The show's first year, on its second season.
    (
        "shingeki-no-kyojin",
        20958,
        "[GapMoe] Attack on Titan S02 (2013) (1080p BluRay AV1 Dual-Audio Opus 2.0)",
        Target,
    ),
    // Two cours numbered as one season, on Nyaa: a number is the cour's
    // whose place in the season it is.
    (
        "jojo",
        20474,
        "[Commie] JoJo's Bizarre Adventure - Stardust Crusaders - 01 [15873C3D].mkv",
        Target,
    ),
    (
        "jojo",
        20474,
        "[Commie] JoJo's Bizarre Adventure - Stardust Crusaders - 27 [3E604C32].mkv",
        Rival(Structure, 20799),
    ),
    (
        "jojo",
        20799,
        "[Commie] JoJo's Bizarre Adventure - Stardust Crusaders - 27 [3E604C32].mkv",
        Target,
    ),
    (
        "jojo",
        20474,
        "[ToonamiAnon] JoJo's Bizarre Adventure Stardust Crusaders - 43 [AdultSwim 1080p AAC DUB CC]",
        Rival(Structure, 20799),
    ),
    (
        "spy-x-family",
        140960,
        "[nyadex] Spy x Family - S01 [01-12] (BD 1080p HEVC FLAC-AAC Multi-Audio)",
        Target,
    ),
    (
        "spy-x-family",
        140960,
        "[JAM_CLUB]_SPY_x_FAMILY_13_[1080p][RUS][DUB].mp4",
        Rival(Structure, 142838),
    ),
    // A third season's release, in a name neither cour has the `3` of.
    (
        "spy-x-family",
        140960,
        "[Naruto-Kun.Hu] Spy X Family 3 - 01 [BD][1080p].mkv",
        Rival(Structure, 177937),
    ),
    // The number a title's name ends in is the season, whatever AniList
    // calls the entry. (Nyaa, and constructed after it.)
    (
        "spy-x-family",
        177937,
        "[Naruto-Kun.Hu] Spy X Family 3 - 01 [BD][1080p].mkv",
        Target,
    ),
    (
        "jujutsu-kaisen",
        113415,
        "[Group] Jujutsu Kaisen 2 - 01 [1080p].mkv",
        Rival(Structure, 145064),
    ),
    (
        "jujutsu-kaisen",
        145064,
        "[Group] Jujutsu Kaisen 2 - 01 [1080p].mkv",
        Target,
    ),
    (
        "kusuriya-no-hitorigoto",
        161645,
        "[Group] Kusuriya no Hitorigoto 2 - 01 [1080p].mkv",
        Rival(Structure, 176301),
    ),
    (
        "kusuriya-no-hitorigoto",
        161645,
        "[Group] Kusuriya no Hitorigoto 2 - 01 ~ 24 [1080p] [BATCH]",
        Rival(Structure, 176301),
    ),
    // No season of that number yet.
    (
        "spy-x-family",
        140960,
        "[Group] Spy x Family 4 - 01 [1080p].mkv",
        AnotherShow,
    ),
    // The number is of the film's name, and the film's release.
    (
        "jujutsu-kaisen",
        113415,
        "[Group] Jujutsu Kaisen 0 [BD 1080p]",
        Rival(NamesMore, 131573),
    ),
    (
        "spy-x-family",
        142838,
        "[Cleo] Spy x Family [Dual Audio 10bit 1080p][HEVC-x265]",
        Rival(Marker, 140960),
    ),
    // Not from the corpus: the franchise's bare name counts every season,
    // and 27 is the first cour's first.
    (
        "jojo",
        20474,
        "[Group] JoJo's Bizarre Adventure - 27 [1080p]",
        Ambiguous(102883),
    ),
    (
        "durarara",
        20652,
        "[HorribleSubs] Durarara!! X2 - 12 [1080p].mkv",
        Target,
    ),
    (
        "durarara",
        20652,
        "[HorribleSubs] Durarara!! X2 - 13 [1080p].mkv",
        Rival(Structure, 20879),
    ),
    (
        "durarara",
        20652,
        "[HorribleSubs] Durarara!! X2 - 25 [1080p].mkv",
        Rival(Structure, 20880),
    ),
    (
        "durarara",
        20652,
        "[HorribleSubs] Durarara!! X2 - 36 [1080p].mkv",
        Rival(Structure, 20880),
    ),
    // AniList calls the specials "Durarara!! Episode 12.5" as well.
    (
        "durarara",
        6746,
        "[Exiled-Destiny]_Durarara!!_Ep12.5_(11A71044).mkv",
        Rival(NamesMore, 8408),
    ),
    (
        "durarara",
        8408,
        "[Exiled-Destiny]_Durarara!!_Ep12.5_(11A71044).mkv",
        Target,
    ),
    (
        "hataraku-maou-sama",
        130592,
        "[Chihiro] Hataraku Maou-sama!! 01 [1080p Hi10P AAC][B12BF4CC].mkv",
        Ambiguous(15809),
    ),
    (
        "hataraku-maou-sama",
        130592,
        "[Chihiro] Hataraku Maou-sama!! 15 [1080p Hi10P AAC][CFDFF3CD].mkv",
        Rival(Structure, 155168),
    ),
    (
        "hataraku-maou-sama",
        130592,
        "[Chihiro] Hataraku Maou-sama!! 22 [1080p Hi10P AAC][4ADF2D98].mkv",
        Rival(Structure, 155168),
    ),
    (
        "hataraku-maou-sama",
        155168,
        "[Chihiro] Hataraku Maou-sama!! 22 [1080p Hi10P AAC][4ADF2D98].mkv",
        Target,
    ),
    (
        "hataraku-maou-sama",
        130592,
        "[EMBER] Hataraku Maou-sama! S02E14 [1080p] [HEVC WEBRip] (Hataraku Maou-sama!! 2nd Season | The Devil is a Part-Timer! Season 2 (Sequel))",
        Rival(Structure, 155168),
    ),
    (
        "hataraku-maou-sama",
        130592,
        "[Yameii] The Devil is a Part-Timer! - S02E14 [English Dub] [CR WEB-DL 1080p] [178128CC] (Hataraku Maou-sama!! Season 2 | S2)",
        Rival(Structure, 155168),
    ),
    (
        "hataraku-maou-sama",
        130592,
        "[SubsPlease] Hataraku Maou-sama S2 - 14 (1080p) [6BCA86F4].mkv",
        Rival(Structure, 155168),
    ),
    (
        "dr-stone",
        172019,
        "[SubsPlease] Dr. Stone S4 - 23 (1080p) [CFD1F948].mkv",
        Rival(Structure, 189117),
    ),
    // The same for the later cour: its own first episode is `S4 - 12`.
    (
        "danmachi",
        155211,
        "[SubsPlease] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S4 - 01 (1080p) [1EFD929B].mkv",
        Rival(Structure, 129196),
    ),
    (
        "danmachi",
        129196,
        "[SubsPlease] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S4 - 01 (1080p) [1EFD929B].mkv",
        Target,
    ),
    (
        "danmachi",
        155211,
        "[Z4ST1N] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka IV (DanMachi S4) - 01 (Web 1080p Hi10P E-AC3)",
        Rival(Structure, 129196),
    ),
    (
        "danmachi",
        155211,
        "[EMBER] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka (DanMachi) S04E05 [1080p] [HEVC WEBRip] (Is It Wrong to Try to Pick Up Girls in a Dungeon? IV)",
        Rival(Structure, 129196),
    ),
    (
        "danmachi",
        155211,
        "[SubsPlease] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S4 - 12 (1080p) [8D8395C0].mkv",
        Target,
    ),
    (
        "danmachi",
        129196,
        "[SubsPlease] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S4 - 12 (1080p) [8D8395C0].mkv",
        Rival(Structure, 155211),
    ),
    (
        "danmachi",
        155211,
        "[SubsPlease] Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S4 - 16 (1080p) [000072E6].mkv",
        Target,
    ),
    (
        "danmachi",
        155211,
        "[EMBER] Is It Wrong to Try to Pick Up Girls in a Dungeon? (DanMachi) (2023) (Season 4 | Part 02 [EP: 12-22]) [BDRip] [1080p Dual Audio HEVC 10 bits] (Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka IV: Fuka Shou - Yakusai-hen) (Batch)",
        Target,
    ),
    // A first cour with an episode 0: AniList counts 13 episodes, numbered
    // 0 to 12, and 13 is the second cour's first.
    (
        "mushoku-tensei",
        146065,
        "[SubsPlease] Mushoku Tensei S2 - 00 (1080p) [9C362DC3].mkv",
        Target,
    ),
    (
        "mushoku-tensei",
        146065,
        "[SubsPlease] Mushoku Tensei S2 - 12 (1080p) [BAA0EBAD].mkv",
        Target,
    ),
    (
        "mushoku-tensei",
        166873,
        "[SubsPlease] Mushoku Tensei S2 - 12 (1080p) [BAA0EBAD].mkv",
        Rival(Structure, 146065),
    ),
    (
        "mushoku-tensei",
        146065,
        "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv",
        Rival(Structure, 166873),
    ),
    (
        "mushoku-tensei",
        166873,
        "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv",
        Target,
    ),
    (
        "mushoku-tensei",
        146065,
        "[SubsPlease] Mushoku Tensei S2 - 24 (1080p) [73010A7A].mkv",
        Rival(Structure, 166873),
    ),
    (
        "mushoku-tensei",
        166873,
        "[SubsPlease] Mushoku Tensei S2 - 24 (1080p) [73010A7A].mkv",
        Target,
    ),
    (
        "mushoku-tensei",
        146065,
        "[EMBER] Mushoku Tensei: Jobless Reincarnation S02E05 [1080p] [HEVC WEBRip] (Mushoku Tensei II: Isekai Ittara Honki Dasu)",
        Target,
    ),
    (
        "mushoku-tensei",
        166873,
        "[EMBER] Mushoku Tensei: Jobless Reincarnation S02E05 [1080p] [HEVC WEBRip] (Mushoku Tensei II: Isekai Ittara Honki Dasu)",
        Rival(Structure, 146065),
    ),
    (
        "mushoku-tensei",
        146065,
        "[Anime Time] Mushoku Tensei - Jobless Reincarnation II - 04 [1080p][HEVC 10bit x265][AAC][Multi Sub] [Weekly] (Mushoku Tensei: Isekai Ittara Honki Dasu Season 2)",
        Target,
    ),
    (
        "mushoku-tensei",
        166873,
        "[Anime Time] Mushoku Tensei - Jobless Reincarnation II - 04 [1080p][HEVC 10bit x265][AAC][Multi Sub] [Weekly] (Mushoku Tensei: Isekai Ittara Honki Dasu Season 2)",
        Rival(Structure, 146065),
    ),
    (
        "mushoku-tensei",
        146065,
        "[Anime Time] Mushoku Tensei - Jobless Reincarnation II - 13 [1080p][HEVC 10bit x265][AAC][Multi Sub] [Weekly] (Mushoku Tensei: Isekai Ittara Honki Dasu Season 2)",
        Rival(Structure, 166873),
    ),
    (
        "mushoku-tensei",
        166873,
        "[Anime Time] Mushoku Tensei - Jobless Reincarnation II - 13 [1080p][HEVC 10bit x265][AAC][Multi Sub] [Weekly] (Mushoku Tensei: Isekai Ittara Honki Dasu Season 2)",
        Target,
    ),
    (
        "fate-zero",
        19603,
        "[HorribleSubs] Fate Stay Night - Unlimited Blade Works - 00 [1080p].mkv",
        Target,
    ),
    (
        "fate-zero",
        19603,
        "[Commie] Fate⁄stay Night Unlimited Blade Works - 05 [AF51767D].mkv",
        Target,
    ),
    (
        "fate-zero",
        20792,
        "[Commie] Fate⁄stay Night Unlimited Blade Works - 05 [AF51767D].mkv",
        Rival(Structure, 19603),
    ),
    (
        "fate-zero",
        19603,
        "[Commie] Fate⁄stay Night Unlimited Blade Works - 13 [E19030CB].mkv",
        Rival(Structure, 20792),
    ),
    (
        "fate-zero",
        20792,
        "[Commie] Fate⁄stay Night Unlimited Blade Works - 13 [E19030CB].mkv",
        Target,
    ),
    (
        "fate-zero",
        19603,
        "[HorribleSubs] Fate Stay Night - Unlimited Blade Works - 13 [1080p].mkv",
        Rival(Structure, 20792),
    ),
    (
        "fate-zero",
        20792,
        "[HorribleSubs] Fate Stay Night - Unlimited Blade Works - 13 [1080p].mkv",
        Target,
    ),
    (
        "fate-zero",
        20792,
        "[AE] Fate⁄stay Night - Unlimited Blade Works (2015) - 05 [720p].mp4",
        Target,
    ),
    (
        "tales-of-zestiria",
        21221,
        "[HorribleSubs] Tales of Zestiria the X - 13 [1080p].mkv",
        Rival(Structure, 97645),
    ),
    (
        "tales-of-zestiria",
        97645,
        "[HorribleSubs] Tales of Zestiria the X - 13 [1080p].mkv",
        Target,
    ),
    // The first of two parts says no part itself. (Nyaa.)
    (
        "hataraku-maou-sama",
        130592,
        "[Erai-raws] Hataraku Maou-sama!! Part 2 - 05 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][FRE][ITA][RUS]",
        Rival(Structure, 155168),
    ),
    (
        "hataraku-maou-sama",
        155168,
        "[Erai-raws] Hataraku Maou-sama!! Part 2 - 05 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][FRE][ITA][RUS]",
        Target,
    ),
    (
        "hataraku-maou-sama",
        130592,
        "[Erai-raws] Hataraku Maou-sama!! - 05 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][FRE][RUS]",
        Ambiguous(15809),
    ),
    // Only the first season has the Chinese name, and the title says
    // which season it is. (Nyaa.)
    (
        "tantei-wa-mou",
        152677,
        "[LoliHouse] 侦探已经，死了。 第二季 / Tantei wa Mou, Shindeiru. S2 - 02 [WebRip 1080p HEVC-10bit AAC][简繁内封字幕]",
        Target,
    ),
    // A fraction one entry's name holds is that entry's. (Nyaa.)
    (
        "burn-the-witch",
        169362,
        "[SubsPlease] Burn the Witch - #0.8 (1080p) [6CE13449].mkv",
        Target,
    ),
    (
        "burn-the-witch",
        116673,
        "[SubsPlease] Burn the Witch - #0.8 (1080p) [6CE13449].mkv",
        Rival(NamesMore, 169362),
    ),
    (
        "burn-the-witch",
        169362,
        "[SubsPlease] Burn the Witch - 02 (1080p) [6CE13449].mkv",
        Rival(Structure, 116673),
    ),
    // One word to AniList, two to every group. (Nyaa.)
    (
        "aoashi",
        191788,
        "[SubsPlease] Ao Ashi S2 - 12 (480p) [166B9FF3].mkv",
        Target,
    ),
    (
        "aoashi",
        134732,
        "[SubsPlease] Ao Ashi S2 - 12 (480p) [166B9FF3].mkv",
        Rival(Structure, 191788),
    ),
    (
        "aoashi",
        191788,
        "[Group] Ao Ashi - 12 [1080p].mkv",
        Rival(Marker, 134732),
    ),
    // A padded number is a name's own or a pack's first episode, never a
    // season. (Nyaa, and constructed after it.)
    (
        "digimon-adventure",
        1313,
        "[Rodododgy] Digimon Adventure 02 - 28 (BD 720p) [Dual Audio] FIX",
        Target,
    ),
    (
        "digimon-adventure",
        552,
        "[Rodododgy] Digimon Adventure 02 - 28 (BD 720p) [Dual Audio] FIX",
        Rival(NamesMore, 1313),
    ),
    ("naruto", 20, "[Shippuden.co.il] Naruto 051 - 100", Target),
    (
        "jujutsu-kaisen",
        113415,
        "[Group] Jujutsu Kaisen 03 - 04 [BD 1080p]",
        Target,
    ),
    (
        "oshi-no-ko",
        150672,
        "[Group] Oshi no Ko 05 - 08 [BD 1080p]",
        Target,
    ),
    // Counted from 1, the episode 0 makes 13 the first cour's last.
    (
        "tales-of-zestiria",
        21221,
        "[Ohys-Raws] Tales of Zestiria - The Cross - 13 END (MX 1280x720 x264 AAC).mp4",
        Target,
    ),
    (
        "tales-of-zestiria",
        97645,
        "[Ohys-Raws] Tales of Zestiria - The Cross - 13 END (MX 1280x720 x264 AAC).mp4",
        Rival(NamesFully, 21221),
    ),
    // `S01` on a later entry's pack: Prowlarr's answers from Nyaa.
    (
        "jojo",
        14719,
        "[Moozzi2] JoJo no Kimyou na Bouken Stardust Crusaders S01 (BD 1920x1080 x265-10Bit DTS-HDMA) - TV + SP",
        Rival(NamesMore, 20474),
    ),
    (
        "jojo",
        14719,
        "[HorribleRips] JoJo's Bizarre Adventure S01  - Stardust Crusaders [1080p]",
        Rival(NamesMore, 20474),
    ),
    (
        "jojo",
        20474,
        "[Moozzi2] JoJo no Kimyou na Bouken Stardust Crusaders Egypt Hen S01 (BD 1920x1080 x265-10Bit 2Audio) - TV + SP",
        Rival(NamesMore, 20799),
    ),
    (
        "jojo",
        20474,
        "[HorribleSubs] JoJo's Bizarre Adventure S01 (2015) Stardust Crusaders Egypt Arc - Battle in Egypt - JoJo no Kimyou na Bouken ~ Batch 25-48 (1-24) [480p].mkv (Soft) ~ [WolfPack]",
        Rival(Structure, 20799),
    ),
    (
        "jojo",
        20474,
        "[HorribleSubs] JoJo's Bizarre Adventure S01 (2014) Stardust Crusaders - JoJo no Kimyou na Bouken ~ Batch 1-24 [480p].mkv (Soft) ~ [WolfPack]",
        Target,
    ),
    // A remake is released as `S01` too: the tag chooses neither, however
    // exactly the rest is the older series' name.
    (
        "fruits-basket",
        120,
        "Fruits.Basket.S01.v2.1080p.Blu-Ray.10-Bit.Dual-Audio.TrueHD.x265-iAHD",
        Ambiguous(105334),
    ),
    (
        "fruits-basket",
        105334,
        "Fruits.Basket.S01.v2.1080p.Blu-Ray.10-Bit.Dual-Audio.TrueHD.x265-iAHD",
        Ambiguous(120),
    ),
    (
        "hunter-x-hunter",
        136,
        "Hunter.X.Hunter.S01.1080p.Blu-Ray.10-Bit.Dual-Audio.DTS-HD.x265-iAHD",
        Ambiguous(11061),
    ),
    (
        "hunter-x-hunter",
        11061,
        "Hunter.X.Hunter.S01.1080p.Blu-Ray.10-Bit.Dual-Audio.DTS-HD.x265-iAHD",
        Ambiguous(136),
    ),
];

/// Titles that state a season the target is not, and ones that only seem to.
#[test]
fn a_stated_season_the_target_is_not_is_another_seasons() {
    let cases: &[(&str, i64, &str, bool)] = &[
        // (Constructed: no entry of the franchise is a fourth season.)
        (
            "spy-x-family",
            140960,
            "[Group] SPY x FAMILY (Season 4) [1080p] (Batch)",
            true,
        ),
        (
            "spy-x-family",
            158927,
            "[Group] SPY x FAMILY (Season 4) [1080p] (Batch)",
            true,
        ),
        (
            "spy-x-family",
            140960,
            "[Group] SPY x FAMILY (Season 1) [1080p] (Batch)",
            false,
        ),
        (
            "spy-x-family",
            158927,
            "[Group] SPY x FAMILY (Season 2) [1080p] (Batch)",
            false,
        ),
        // The season is among the pack's.
        (
            "spy-x-family",
            158927,
            "[neoDESU] SPY x FAMILY [Season 1-3 + Movie] [BD 1080p HEVC AV1 OPUS AAC] [Dual Audio]",
            false,
        ),
        // TVDB's season of an entry its names give none.
        (
            "jujutsu-kaisen",
            172463,
            "[Group] Jujutsu Kaisen (Season 3) [1080p] (Batch)",
            false,
        ),
        // A part is no season.
        (
            "spy-x-family",
            142838,
            "[Group] SPY x FAMILY Part 2 [1080p] (Batch)",
            false,
        ),
        // The subtitle says which season it is, whatever number a group
        // gives it (TVDB's third).
        (
            "kimetsu-no-yaiba",
            142329,
            "[Group] Kimetsu no Yaiba - Yuukaku-hen (Season 2) [1080p] (Batch)",
            false,
        ),
        // A film is no season.
        (
            "spy-x-family",
            158928,
            "[Group] SPY x FAMILY (Season 4) [1080p] (Batch)",
            false,
        ),
    ];
    for &(name, target, title, expect) in cases {
        let franchise = load(name)
            .around(target)
            .and_then(|graph| graph.build(target, &[]))
            .unwrap_or_else(|| panic!("{name}: {target} is no entry"));
        let parsed = ryokan::services::release_title::parse(title);
        assert_eq!(
            identify::names_another_season(&franchise, &parsed),
            expect,
            "{name} {target}: {title}"
        );
    }
}

/// Packs of several seasons, and whether one comes before the target's.
#[test]
fn a_pack_of_several_seasons_holds_the_ones_before_a_later_season() {
    let jjk = "[Anime Time] Jujutsu Kaisen (Season 1,2,3 & Fixed S03E05,S03E06 + Movie) [BD] [Dual Audio][1080p][HEVC 10bit x265][OPUS][Eng Sub] [Batch]";
    let spy =
        "[neoDESU] SPY x FAMILY [Season 1-3 + Movie] [BD 1080p HEVC AV1 OPUS AAC] [Dual Audio]";
    let cases: &[(&str, i64, &str, bool)] = &[
        ("jujutsu-kaisen", 113415, jjk, false),
        ("jujutsu-kaisen", 145064, jjk, true),
        ("jujutsu-kaisen", 172463, jjk, true),
        ("jujutsu-kaisen", 131573, jjk, false),
        ("spy-x-family", 140960, spy, false),
        ("spy-x-family", 158927, spy, true),
        ("spy-x-family", 158928, spy, false),
        // One season, and seasons that begin with the target's.
        (
            "spy-x-family",
            158927,
            "[Group] SPY x FAMILY (Season 2) [1080p] (Batch)",
            false,
        ),
        (
            "spy-x-family",
            158927,
            "[Group] SPY x FAMILY (Season 2-3) [1080p] (Batch)",
            false,
        ),
    ];
    for &(name, target, title, expect) in cases {
        let franchise = load(name)
            .around(target)
            .and_then(|graph| graph.build(target, &[]))
            .unwrap_or_else(|| panic!("{name}: {target} is no entry"));
        let parsed = ryokan::services::release_title::parse(title);
        assert_eq!(
            identify::holds_an_earlier_season(&franchise, &parsed),
            expect,
            "{name} {target}: {title}"
        );
    }
}

/// Packs numbered past the target's last episode, and whether they are a
/// season AniList has as two entries, the target the first.
#[test]
fn a_pack_of_one_season_in_two_entries_is_the_firsts() {
    let mushoku = "[SubsPlease] Mushoku Tensei S2 (01-24) (1080p) [Batch]";
    let jojo =
        "[NoobSubs] JoJo's Bizarre Adventure Stardust Crusaders 01-48 (1080p Blu-ray 8bit AAC MP4)";
    let drrr = "[HorribleSubs] Durarara!! X2 (01-36) [1080p] (Batch)";
    let cases: &[(&str, i64, &str, bool)] = &[
        // By the season it states. The season's second entry has no `01`,
        // and the import would file it as that entry's episode 1.
        ("mushoku-tensei", 146065, mushoku, true),
        ("mushoku-tensei", 166873, mushoku, false),
        ("mushoku-tensei", 178789, mushoku, false),
        // By its name.
        ("jojo", 20474, jojo, true),
        ("jojo", 20799, jojo, false),
        // Three entries, which the import can't tell apart.
        ("durarara", 20652, drrr, false),
        ("durarara", 20879, drrr, false),
        // The rest of the titles are constructed. An earlier season's name
        // or season.
        (
            "jojo",
            20474,
            "[Group] JoJo's Bizarre Adventure (01-48) [Batch]",
            false,
        ),
        (
            "mushoku-tensei",
            146065,
            "[Group] Mushoku Tensei S1 (01-24) [Batch]",
            false,
        ),
        (
            "mushoku-tensei",
            146065,
            "[Group] Mushoku Tensei (01-24) [Batch]",
            false,
        ),
        (
            "spy-x-family",
            142838,
            "[Group] SPY x FAMILY S1 (01-25) [Batch]",
            false,
        ),
        // Neither the second part's end nor past it.
        (
            "mushoku-tensei",
            146065,
            "[Group] Mushoku Tensei S2 (01-25) [Batch]",
            false,
        ),
        (
            "mushoku-tensei",
            146065,
            "[Group] Mushoku Tensei S2 (01-13) [Batch]",
            false,
        ),
        // A season in one entry has nothing for the rest to be.
        (
            "jujutsu-kaisen",
            145064,
            "[Group] Jujutsu Kaisen S2 (01-47) [Batch]",
            false,
        ),
    ];
    for &(name, target, title, expect) in cases {
        let franchise = load(name)
            .around(target)
            .and_then(|graph| graph.build(target, &[]))
            .unwrap_or_else(|| panic!("{name}: {target} is no entry"));
        let parsed = ryokan::services::release_title::parse(title);
        let numbers = parsed.for_series(&Default::default()).episodes;
        assert!(numbers.len() > 12, "{title}: {numbers:?}");
        assert_eq!(
            identify::holds_the_target_and_the_next(&franchise, &parsed, &numbers),
            expect,
            "{name} {target}: {title}"
        );
    }
}

#[test]
fn real_titles_identify_against_real_franchises() {
    let mut failures = Vec::new();
    for &(name, target, title, expect) in CASES {
        // Each franchise as the loader walks it from the target.
        let franchise = load(name)
            .around(target)
            .and_then(|graph| graph.build(target, &[]))
            .unwrap_or_else(|| panic!("{name}: {target} is no entry"));
        let verdict = identify::identify(&franchise, title);
        if !matches(&verdict, expect) {
            failures.push(format!(
                "{name} {target}: {title}\n    expected {expect:?}\n    got      {verdict:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// The franchises and the AniList entries their walks start from.
const FRANCHISES: &[(&str, &[i64])] = &[
    ("jojo", &[14719]),
    ("kimetsu-no-yaiba", &[101922]),
    ("jujutsu-kaisen", &[113415]),
    ("monogatari", &[9260, 5081]),
    ("shingeki-no-kyojin", &[16498]),
    ("mushoku-tensei", &[108465]),
    ("kaguya-sama", &[101921]),
    ("dr-stone", &[105333]),
    ("fate-zero", &[10087]),
    ("spy-x-family", &[140960]),
    ("fruits-basket", &[120, 105334]),
    ("hunter-x-hunter", &[136, 11061]),
    ("oshi-no-ko", &[150672]),
    ("durarara", &[6746]),
    ("hataraku-maou-sama", &[15809]),
    ("danmachi", &[20920]),
    ("tales-of-zestiria", &[21221]),
    ("kusuriya-no-hitorigoto", &[161645]),
    ("chitose", &[180082]),
    ("zettai-karen-children", &[4038]),
    ("tantei-wa-mou", &[128712]),
    ("burn-the-witch", &[116673]),
    ("aoashi", &[134732]),
    ("digimon-adventure", &[552]),
    ("naruto", &[20]),
    ("one-punch-man", &[21087]),
    ("bungou-stray-dogs", &[21311]),
];

/// Fetches the fixtures from AniList and anibridge. One GraphQL request
/// per walk level (paced 2.5 s apart); the anibridge mappings are cached
/// under `ID_CACHE` (default `target/identify-cache`, never a RAM-backed
/// `/tmp`). `ID_ONLY=name` refetches one franchise. It runs for minutes,
/// past nextest's slow-test limit, so run it with `cargo test`:
/// `cargo test --features test-support --test identify_franchises -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "fixture tool: fetches AniList and anibridge; ID_CACHE, ID_ONLY"]
async fn fetch_franchise_fixtures() {
    let cache = std::env::var("ID_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/identify-cache")
        });
    std::fs::create_dir_all(&cache).expect("cache dir");
    // SAFETY: set before anything reads the environment on other threads.
    unsafe { std::env::set_var("RYOKAN_ANIBRIDGE_CACHE_DIR", &cache) };
    assert!(
        ryokan::services::anibridge::ensure_loaded().await,
        "anibridge mappings did not load"
    );
    let only = std::env::var("ID_ONLY").ok();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("client");
    std::fs::create_dir_all(fixture_dir()).expect("fixture dir");
    for (name, roots) in FRANCHISES {
        if only.as_deref().is_some_and(|o| o != *name) {
            continue;
        }
        let graph = fetch::walk(&client, roots).await;
        let fixture = Fixture {
            name: name.to_string(),
            roots: roots.to_vec(),
            graph,
        };
        let path = fixture_dir().join(format!("{name}.json"));
        let mut text = serde_json::to_string_pretty(&fixture).expect("serialize");
        text.push('\n');
        std::fs::write(&path, text).expect("write fixture");
        println!("{name}: {} entries", fixture.graph.nodes.len());
    }
}

#[path = "common/anilist_graph.rs"]
mod fetch;
