//! File-name mode: what one file's name holds, for every reader of a file
//! name (`services::media` re-exports this module).
//!
//! `parse_episode_span` is `ParsedTitle::file_span` (the release-title
//! rules plus file shape rules: a loose range keeps its first number or
//! names nothing, a run longer than [`MAX_FILE_SPAN`] is no file, only a
//! tag sets a season, a title-word `Special` is the name), then two
//! residual shapes the title rules leave open, then the special-marker
//! regexes. Extras are the title rules' own `extra`.

use std::sync::LazyLock;

use regex_lite::Regex;
use serde::Serialize;

/// Sonarr's shape: the episode number, then the marker (`- 01 OVA
/// [1080p]`, `05 Special`). The marker must end the segment, so an episode
/// title starting with the word (`- 01 - Special Training`) is not one.
pub(crate) static RE_NUM_THEN_SPECIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[\s._\-])\d{1,3}(?:v\d)?[\s._\-]+(?:ova|oad|sp|specials?)(?:\s*[\[\(]|\s*-\s|\.[a-z0-9]{2,4}$|$)",
    )
    .expect("RE_NUM_THEN_SPECIAL compiles")
});

/// A bare marker segment with no number (`Show - OVA (BD 1080p)`, `Show -
/// S01OVA`, `Show [OVA]`). Only past the first ` - ` or in brackets, so
/// `Special A - 01` keeps its name. `sp` counts only as a dash segment:
/// `[SP]` is a subtitle-track tag on plenty of ordinary episodes.
pub(crate) static RE_BARE_SPECIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:\s-\s(?:s\d{1,2})?(?:ova|oad|sp|specials?)|[\[\(](?:ova|oad|specials?))(?:\s*[\]\)\[\(]|\s*-\s|\.[a-z0-9]{2,4}$|$)",
    )
    .expect("RE_BARE_SPECIAL compiles")
});

pub(crate) static RE_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    // Glued to the episode digits (`05v2`) or a standalone token (`[v2]`,
    // `.V2.`). The left edge is a digit or a delimiter so `AV1` is no
    // version.
    Regex::new(r"(?:\d|^|[\s._\-\(\[])v(\d{1,2})(?:[\s._\-\)\]]|$)").expect("RE_VERSION compiles")
});

/// Scene revision words, matched case-sensitively on the original name on
/// purpose: releases write `PROPER` / `REPACK` / `RERIP` in capitals,
/// while a Title Case `Proper` is an episode-title word (`A Proper
/// Goodbye`) in Ryokan's own library names. Sonarr matches them
/// case-insensitively and lives with the false positive.
pub(crate) static RE_PROPER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bPROPER\b").expect("RE_PROPER compiles"));

pub(crate) static RE_REPACK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:REPACK|RERIP)\b").expect("RE_REPACK compiles"));

/// Parse the rightmost bare two- or three-digit dot-delimited token.
///
/// Rightmost is deliberate: numeric title tokens such as `86.Eighty.Six`
/// precede the episode token (`86.Eighty.Six.023...`). Years, resolutions,
/// one-digit audio channels and codec tokens are ineligible. A glued
/// revision (`023v2`) is accepted.
///
/// A digit token right after a codec marker (`H.264`, `x.265`, `MPEG.2`) is
/// skipped. The guard reads the last word of the preceding token, so
/// `Title 023 1080p H.264.mkv` is covered too.
pub(crate) fn parse_dot_delimited_episode(lower: &str) -> Option<i32> {
    let tokens: Vec<&str> = lower.split('.').collect();
    tokens.iter().enumerate().rev().find_map(|(i, token)| {
        let digits = token
            .split_once('v')
            .filter(|(_, version)| {
                !version.is_empty() && version.chars().all(|c| c.is_ascii_digit())
            })
            .map(|(digits, _)| digits)
            .unwrap_or(token);
        if !((2..=3).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit())) {
            return None;
        }
        let follows_codec_marker = i > 0
            && tokens[i - 1]
                .rsplit([' ', '-', '_', '(', '['])
                .next()
                .is_some_and(|word| matches!(word, "h" | "x" | "mpeg"));
        if follows_codec_marker {
            return None;
        }
        digits.parse().ok()
    })
}

/// The first episode of [`parse_episode_span`] and the season a tag
/// names. Extras, half episodes (`- 07.5`) and a bare special marker with
/// no number read as `None`.
pub fn parse_episode_number(lower: &str) -> Option<(Option<i32>, i32)> {
    parse_episode_span(lower).map(|span| (span.season, span.first))
}

/// The episodes a file name claims, `first..=last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct EpisodeSpan {
    pub season: Option<i32>,
    pub first: i32,
    pub last: i32,
    /// The name marks a special: `OVA 01`, `SP1`, `01 Special`, a bare
    /// `- OVA` segment, or season 0. For a TV entry the file is a special;
    /// for an OVA / special entry the marker is its name and the file an
    /// ordinary episode ([`is_tv_format`]).
    pub special: bool,
    /// The season named right before a number that is no tag's (`S2 - 15`).
    /// Read only where a download's numbers are placed
    /// (`Numbering::season_of`): the number may count within the season or
    /// be the entry's own.
    #[serde(skip)]
    pub marked_season: Option<i32>,
}

impl EpisodeSpan {
    pub fn single(season: Option<i32>, episode: i32) -> Self {
        Self {
            season,
            first: episode,
            last: episode,
            special: false,
            marked_season: None,
        }
    }

    pub fn is_multi(&self) -> bool {
        self.last > self.first
    }

    pub fn count(&self) -> i32 {
        self.last - self.first + 1
    }

    /// Every episode number in the span, first to last.
    pub fn episodes(&self) -> std::ops::RangeInclusive<i32> {
        self.first..=self.last
    }

    /// `E05` or `E05-E06`, for log lines and labels.
    pub fn label(&self) -> String {
        if self.is_multi() {
            format!("E{:02}-E{:02}", self.first, self.last)
        } else {
            format!("E{:02}", self.first)
        }
    }
}

/// Longest span one file name may claim. Real multi-episode files hold two
/// to four. Six bounds what a misread range can mark as present. A longer
/// tail is not a range: the name reads as its first episode.
pub const MAX_FILE_SPAN: i32 = 6;

/// What a file name claims: `S01E05`, `- 05v2`, `E05`, `Episode 05`,
/// `OVA 01`, `[05]`, a bare number after the title (`[EA]Title_05_`), a
/// dash episode before episode-title words, a dot-delimited scene name.
pub fn parse_episode_span(lower: &str) -> Option<EpisodeSpan> {
    marked_reading(&super::parse(lower), lower)
}

/// [`parse_episode_span`], and whether it rests on a number that may be
/// the show's (`One Piece 151 - 100 Million Man!`), so that the series'
/// names settle it: for the library scan, which knows no series.
pub fn parse_library_name(lower: &str) -> Option<(EpisodeSpan, bool)> {
    let title = super::parse(lower);
    Some((marked_reading(&title, lower)?, title.names_settle_it()))
}

/// What a file already in the series' folder holds: the scan's own reading,
/// or the one with the series' names where they settle it
/// ([`parse_library_name`]). Not [`parse_episode_span_for`] for every file:
/// one whose only number is the name's keeps the scan's reading, because a
/// file that counts for no episode is downloaded again.
pub fn library_span(lower: &str, anchors: &super::SeriesAnchors) -> Option<EpisodeSpan> {
    let (plain, names_settle_it) = parse_library_name(lower)?;
    if names_settle_it {
        parse_episode_span_for(lower, anchors).or(Some(plain))
    } else {
        Some(plain)
    }
}

/// [`file_reading`] with the special markers' flag.
fn marked_reading(title: &super::ParsedTitle, lower: &str) -> Option<EpisodeSpan> {
    let mut span = file_reading(title, lower)?;
    if !span.special && (span.season == Some(0) || has_special_marker(lower)) {
        span.special = true;
    }
    Some(span)
}

/// [`parse_episode_span`] for a file whose series is known: a number its
/// own name holds is never the episode (`Mob Psycho 100 (BD).mkv`), and a
/// bare reading is the number right after the name. The extras rule and
/// the special markers decide first. For a TV series a marker that ends
/// the show's name in the file (`Shingeki no Kyojin OAD - 08`) and not the
/// series' own is a special's, which the name alone can't say, and the
/// number of a disc's extra (`- Clean Closing 1`) is no episode.
pub fn parse_episode_span_for(lower: &str, anchors: &super::SeriesAnchors) -> Option<EpisodeSpan> {
    let title = super::parse(lower).read_for(anchors);
    span_beside_the_name(lower, &title, anchors)
        .filter(|span| span.special || !title.numbers_an_extra_of(anchors))
}

/// The number of a file its folder calls a special (`Specials/Mini Anime
/// 02.mkv`). There an extra's label says which special it is, where
/// [`parse_episode_span_for`] says it is no episode.
pub fn parse_special_span_for(lower: &str, anchors: &super::SeriesAnchors) -> Option<EpisodeSpan> {
    span_beside_the_name(lower, &super::parse(lower).read_for(anchors), anchors)
}

/// The number a file name gives beside the series' own name.
fn span_beside_the_name(
    lower: &str,
    title: &super::ParsedTitle,
    anchors: &super::SeriesAnchors,
) -> Option<EpisodeSpan> {
    let mut span = marked_reading(title, lower)?;
    span.special |= anchors.name_a_tv_series() && title.is_special_for(anchors);
    match title.name_reading(anchors, span.first) {
        None => Some(span),
        Some(None) => None,
        Some(Some(n)) => Some(EpisodeSpan {
            first: n,
            last: n,
            ..span
        }),
    }
}

/// Folder names that hold a pack's extras: a file under one is never an
/// episode, whatever it is called (`Extra/Preview/Ep. 1.mkv`). Only a
/// folder named exactly this counts, so `[Group] Show (BD) + Extras/` is
/// still the show's. `Specials/` is `media::path_names_specials`.
const EXTRAS_FOLDERS: &[&str] = &[
    "extra",
    "extras",
    "bonus",
    "bonuses",
    "menu",
    "menus",
    "nc",
    "ncop",
    "nced",
    "ncoped",
    "creditless",
    "nc op ed",
    "ncop ed",
    "pv",
    "pvs",
    "cm",
    "cms",
    "preview",
    "previews",
    "trailer",
    "trailers",
    "teaser",
    "teasers",
    "promo",
    "promos",
    "yokoku",
    "yokoku anime",
    "tokuten",
    "特典",
    "特典映像",
    "映像特典",
    // A BD's picture gallery (DBD-Raws: `图集/[...][图集][01].mkv`).
    "图集",
    "圖集",
    "scans",
    "fonts",
    "ost",
    "featurettes",
    "interviews",
    "behind the scenes",
    "deleted scenes",
    "making",
    "commentary",
];

/// Words a disc's extras folder may lead with (`Bluray Extras`, `BD
/// Menu`, `DVD Bonus`, `Disc 2 Extras`).
const MEDIUM_WORDS: &[&str] = &["bd", "bluray", "blu", "ray", "dvd", "disc", "disk", "bdmv"];

/// Whether a file sits under an extras folder ([`EXTRAS_FOLDERS`], after
/// any [`MEDIUM_WORDS`] and disc numbers). `path` uses `/` (a torrent's
/// file list) or the platform separator.
pub fn path_names_extras(path: &str) -> bool {
    let mut parts: Vec<&str> = path.split(['/', '\\']).collect();
    parts.pop();
    parts.iter().any(|dir| {
        let words: String = dir
            .to_lowercase()
            .chars()
            // `【特典映像】`, `（特典）`: CJK brackets and spaces separate too.
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        let words: Vec<&str> = words.split_whitespace().collect();
        let lead = words
            .iter()
            .take_while(|w| MEDIUM_WORDS.contains(w) || w.bytes().all(|b| b.is_ascii_digit()))
            .count();
        EXTRAS_FOLDERS.contains(&words[lead..].join(" ").as_str())
    })
}

/// Folders a disc pack keeps its shorts and specials in, beside the
/// `Specials/` that `media::path_names_specials` knows. Nothing says which
/// special a file in one is.
const SIDE_FOLDERS: &[&str] = &["sp", "sps", "special"];

/// Whether a file sits in a pack's folder of shorts and specials
/// ([`SIDE_FOLDERS`]). They have numbers of their own (`SP/Maomao no
/// Hitorigoto 07` beside `Kusuriya no Hitorigoto 07`), which are no
/// episodes of a TV series.
pub fn path_names_side_specials(path: &str) -> bool {
    let mut dirs = path.split(['/', '\\']);
    dirs.next_back();
    dirs.any(|dir| {
        SIDE_FOLDERS
            .iter()
            .any(|name| dir.trim().eq_ignore_ascii_case(name))
    })
}

/// Whether a file's name marks it as the commentary of its episode: after
/// the number comes a bracket that says only that (`- 02 (Audio Commentary)
/// [BD]`, `10 [Commentary]`), or the name ends on it (`S01E02 -
/// Commentary`). An episode can be titled that way, so like
/// `ParsedTitle::label_follows_number` this only tells two files of one
/// episode apart. A word before the number is the show's, and `[Dual Audio +
/// Commentary]` is the episode with one more track.
pub fn names_a_commentary(base: &str) -> bool {
    use super::lexer::{Kind, Tok, lex};
    let toks = lex(&super::normalize::normalize(base).text).toks;
    let Some(at) = toks.iter().rposition(|t| t.lower == "commentary") else {
        return false;
    };
    let is_numbered = |t: &Tok| t.text.contains(|c: char| c.is_ascii_digit());
    let (before, after) = (&toks[..at], &toks[at + 1..]);
    let opens = before.iter().rfind(|t| t.lower != "audio");
    // `Commentary Track`, and the second of two (`Audio Commentary_2`).
    let ends = after.iter().find(|t| {
        !matches!(t.lower.as_str(), "track" | "tracks") && !matches!(t.kind, Kind::Num { .. })
    });
    let stands_alone = if toks[at].depth > 0 {
        opens.is_some_and(|t| matches!(t.kind, Kind::Open(_)))
            && ends.is_none_or(|t| matches!(t.kind, Kind::Close(_)))
    } else {
        opens.is_some_and(|t| is_numbered(t) || matches!(t.kind, Kind::SegDash | Kind::Close(_)))
            && ends.is_none_or(|t| {
                matches!(t.kind, Kind::Open(_)) || super::normalize::is_metadata(&t.lower)
            })
    };
    stands_alone && before.iter().any(is_numbered)
}

/// [`parse_episode_span`] given a path: only the file's own name is read
/// (a folder's `01-12` is no file's), and a file under an extras folder
/// holds no episode unless its name marks a special.
pub fn parse_file_path(path: &str) -> Option<EpisodeSpan> {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    parse_episode_span(&base.to_lowercase()).filter(|s| s.special || !path_names_extras(path))
}

/// [`parse_episode_span_for`] given a path, as [`parse_file_path`]. For a TV
/// series a pack's folder of shorts ([`path_names_side_specials`]) holds no
/// episode either.
pub fn parse_file_path_for(path: &str, anchors: &super::SeriesAnchors) -> Option<EpisodeSpan> {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    parse_episode_span_for(&base.to_lowercase(), anchors).filter(|s| {
        s.special
            || !path_names_extras(path)
                && !(anchors.name_a_tv_series() && path_names_side_specials(path))
    })
}

/// True when the name carries a special marker in a shape that doesn't
/// supply the number: `01 OVA`, `05 Special`, a bare `- OVA` segment.
/// `OVA 01` / `SP1` are flagged by the episode parser itself, so an
/// episode title starting with the word (`- S01E05 - Special 2`) is not
/// one. Underscores read as spaces.
pub fn has_special_marker(lower: &str) -> bool {
    let normalized = if lower.contains('_') {
        Some(lower.replace('_', " "))
    } else {
        None
    };
    let lower = normalized.as_deref().unwrap_or(lower);
    RE_NUM_THEN_SPECIAL.is_match(lower) || RE_BARE_SPECIAL.is_match(lower)
}

/// True for a release title or file name that names a special rather than
/// an episode: the parsed span is flagged, or a bare marker segment has no
/// number.
pub fn is_special_release(title: &str) -> bool {
    let lower = title.to_lowercase();
    match parse_episode_span(&lower) {
        Some(span) => span.special,
        None => has_special_marker(&lower),
    }
}

/// [`is_special_release`] for a release of a known series. For a TV
/// series that includes a marker the name alone reads as the end of the
/// show's name: a pack of specials (`OAD - 01 ~ 08`, `Specials (01-05)`).
pub fn is_special_release_for(title: &str, anchors: &super::SeriesAnchors) -> bool {
    is_special_release(title)
        || (!anchors.specials_are_episodes() && super::parse(title).is_special_for(anchors))
}

/// A dash episode with no range after it (`- 39 Fanart Corner`), for
/// [`file_reading`]'s residual pass.
static RE_DASH_SINGLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r" - (\d{1,4})(?:v\d)?(?:\s|\.|\[|\(|$)").expect("RE_DASH_SINGLE compiles")
});

/// Whether `before` ends inside a bracket, on a word of metadata: a dash
/// there goes on with the metadata (`(BD 1080p - 5.1ch)`, `(1080p HEVC - 10
/// AAC)`) and its number is a channel count or a bit depth.
fn goes_on_with_metadata(before: &str) -> bool {
    before
        .rfind(['(', '[', ')', ']'])
        .filter(|&at| before[at..].starts_with(['(', '[']))
        .and_then(|at| before[at + 1..].split_whitespace().last())
        .is_some_and(super::normalize::is_metadata)
}

/// The release-title reading of a file name (`ParsedTitle::file_span`).
/// Only when it neither finds an episode nor says the name holds none (a
/// refused claim, an extra, a half episode, a special, a season or volume
/// pack) come the two shapes the title rules leave open: a dash episode
/// before episode-title words (`- 39 Fanart Corner`) and a dot-delimited
/// scene name (`Series.103.hdtv-lol`).
fn file_reading(title: &super::ParsedTitle, lower: &str) -> Option<EpisodeSpan> {
    // The two shapes read the raw name, where `10.bits` is still a number.
    let lower = &*super::normalize::join_bit_depth(lower);
    if let Some(span) = title.file_span() {
        return Some(span);
    }
    // A season marker or a title-word special (`Show S2 - 05 The
    // Beginning`, `Attack on Titan OAD - 01 The Title`) says nothing
    // about the episode.
    if title.episodes.is_some()
        || title.extra
        || title.half_episode
        || title.file_special()
        || title.volume_range
    {
        return None;
    }
    let normalized = lower.replace('_', " ");
    let dash = RE_DASH_SINGLE
        .captures_iter(&normalized)
        .filter(|caps| {
            caps.get(0)
                .is_some_and(|m| !goes_on_with_metadata(&normalized[..m.start()]))
        })
        .find_map(|caps| caps.get(1)?.as_str().parse::<i32>().ok());
    // A dotted name with a season marker is a season's folder
    // (`Series.Season.04.HDTV`), not one episode.
    dash.or_else(|| {
        title
            .seasons
            .numbers
            .is_empty()
            .then(|| parse_dot_delimited_episode(lower))
            .flatten()
            // `Film.2019.720.BDRip`: the height, already read as one.
            .filter(|&n| title.resolution != u32::try_from(n).ok())
    })
    .map(|n| EpisodeSpan {
        season: None,
        first: n,
        last: n,
        special: false,
        marked_season: None,
    })
}

/// Release version in a file name (`05v2`, `[v2]`, `.V2.` are 2). `None`
/// when absent, which callers treat as v1.
///
/// Leftmost match: a `vN` in a group tag (`[Group v2] Show - 05v3`) wins
/// over the real one. Both files of a colliding pair share that prefix, so
/// they tie and the batch preflight fails closed rather than pick wrongly.
pub fn parse_release_version(lower: &str) -> Option<u32> {
    RE_VERSION
        .captures(lower)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

/// A release's revision, Sonarr's `Revision` without the `REAL` counter
/// (unused in anime). `version` is 1 plain, the `vN` number, or 2 for a
/// `PROPER` / `REPACK` / `RERIP` with no number. `repack` tells a scene
/// re-release from a fansub `v2`; both rank the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseRevision {
    pub version: u32,
    pub repack: bool,
}

impl Default for ReleaseRevision {
    fn default() -> Self {
        Self {
            version: 1,
            repack: false,
        }
    }
}

impl ReleaseRevision {
    /// Only the version number orders revisions: a REPACK is a v2 and a
    /// `v3` beats it.
    pub fn is_newer_than(self, other: ReleaseRevision) -> bool {
        self.version > other.version
    }
}

/// Parse the revision off a release title or file name, given in its
/// original case: the scene words count only in capitals (`RE_PROPER`).
pub fn parse_release_revision(name: &str) -> ReleaseRevision {
    let repack = RE_REPACK.is_match(name);
    let proper = repack || RE_PROPER.is_match(name);
    let explicit = parse_release_version(&name.to_lowercase());
    let version = match explicit {
        Some(v) => v.max(1),
        None if proper => 2,
        None => 1,
    };
    ReleaseRevision { version, repack }
}

#[cfg(test)]
mod tests {
    use super::{
        parse_episode_span, parse_episode_span_for, parse_file_path_for, parse_special_span_for,
    };
    use crate::SeriesAnchors;

    fn first(name: &str, aliases: &[&str]) -> Option<i32> {
        parse_episode_span_for(&name.to_lowercase(), &SeriesAnchors::new(aliases)).map(|s| s.first)
    }

    #[test]
    fn a_name_that_marks_the_commentary_of_its_episode() {
        for name in [
            "10 [Commentary].mkv",
            "01 [1080p BluRay] [Commentary].mkv",
            "Princess Principal - 02 (Audio Commentary) [BD].mkv",
            "[G] Show - 04 (Commentary) [BD].mkv",
            "Show - S01E04 - A Title [commentary].mkv",
            "Show - S01E04 - Commentary.mkv",
            "Show - S01E04 - A Title - Audio Commentary.mkv",
            "Show - S01E04 Commentary Track (BD 1080p).mkv",
            "Show.S01E04.Audio.Commentary.1080p.BluRay.x264-GRP.mkv",
            "[Beatrice-Raws] Darling in the Franxx 19 [BDRip 1920x1080 x264 FLAC].Audio Commentary.mp4",
            "[Beatrice-Raws] Darling in the Franxx 19 [BDRip 1920x1080 x264 FLAC].Audio Commentary_2.mp4",
            "The Ancient Magus` Bride Episode 08 Commentary.mkv",
        ] {
            assert!(super::names_a_commentary(name), "{name}");
        }
        for name in [
            "10.mkv",
            "10 [Tsundere-Raws].mkv",
            // The show's name.
            "[scub22] Oreimo Animated Commentary - 01 (BD 1080p x264 Hi10P FLAC).mkv",
            "[Oreimo Animated Commentary][01][BD 1080p].mkv",
            "Commentary - 01.mkv",
            // The episode, with one more track.
            "Cherry Magic! Thirty Years of Virginity Can Make You a Wizard?! (2024) S01E01 \
             [1080p JPBD Remux] [Dual Audio + Commentary] [Multiple Subtitles].mkv",
            "Owarimonogatari S2 - 01 [with Audio Commentary + Translation] [10bit].mkv",
            // The episode's title.
            "Show - S01E04 - Color Commentary.mkv",
            "Show - 04 - Commentary on a Case [1080p].mkv",
        ] {
            assert!(!super::names_a_commentary(name), "{name}");
        }
    }

    #[test]
    fn a_number_the_series_name_holds_is_never_the_file_episode() {
        let mob = ["Mob Psycho 100"];
        assert_eq!(
            parse_episode_span("[g] mob psycho 100 (bd 1080p).mkv").map(|s| s.first),
            Some(100)
        );
        assert_eq!(first("[G] Mob Psycho 100 (BD 1080p).mkv", &mob), None);
        assert_eq!(
            first("[G] Mob Psycho 100 - 05 (BD 1080p).mkv", &mob),
            Some(5)
        );
        // A dash episode equal to the title's number is still the episode.
        assert_eq!(
            first("[Group] Kaiju No. 8 - 08 (1080p).mkv", &["Kaiju No. 8"]),
            Some(8)
        );
    }

    #[test]
    fn a_labels_number_says_which_special_a_special_is() {
        let special = |name: &str, aliases: &[&str]| {
            parse_special_span_for(&name.to_lowercase(), &SeriesAnchors::new(aliases))
                .map(|s| s.first)
        };
        for name in [
            "[Group] Show Name - Mini Anime 02.mkv",
            "[Group] Show Name - OVA 02.mkv",
            "[Group] Show Name - 02.mkv",
        ] {
            assert_eq!(special(name, &["Show Name"]), Some(2), "{name}");
        }
        // The name's own number still says nothing.
        assert_eq!(
            special("Mob Psycho 100 (BD).mkv", &["Mob Psycho 100"]),
            None
        );
    }

    #[test]
    fn a_disc_extras_number_is_no_episode_of_a_tv_series() {
        let read = |path: &str, anchors: &SeriesAnchors| {
            parse_file_path_for(path, anchors).map(|s| s.first)
        };
        let show = SeriesAnchors::new(&["Yandere Dark Elf"]);
        for path in [
            "[RUBaDUB][1080p] Yandere Dark Elf - Clean Closing 1 [BD x265].mkv",
            "[RUBaDUB][1080p] Yandere Dark Elf - Omake Short 01 [BD x265].mkv",
            "[RUBaDUB][1080p] Yandere Dark Elf - Actor Interview 01 [BD x265].mkv",
            "Pack/SP/[Group] Yandere Dark Elf 07 [BD x265].mkv",
            "Pack/Special/[Group] Yandere Dark Elf 07 [BD x265].mkv",
        ] {
            assert_eq!(read(path, &show), None, "{path}");
        }
        for (path, episode) in [
            (
                "[Group] Yandere Dark Elf - 05 - Interview 2 [BD x265].mkv",
                5,
            ),
            ("SP Collection/[Group] Yandere Dark Elf 07 [BD x265].mkv", 7),
            // A special keeps its number, for the Specials folder.
            ("Pack/SP/[Group] Yandere Dark Elf - OVA 02 [BD x265].mkv", 2),
        ] {
            assert_eq!(read(path, &show), Some(episode), "{path}");
        }
        // An entry of another format can be the extras themselves, and
        // without its names nothing says the label is not one of them.
        let ona = SeriesAnchors::new(&["Yandere Dark Elf"]).with_specials_as_episodes(true);
        for anchors in [&ona, &SeriesAnchors::default()] {
            for path in [
                "[Group] Yandere Dark Elf - Omake Short 01 [BD x265].mkv",
                "SP/[Group] Yandere Dark Elf 01 [BD x265].mkv",
            ] {
                assert_eq!(read(path, anchors), Some(1), "{path}");
            }
        }
    }

    #[test]
    fn an_episode_title_after_a_bare_number_leaves_it_the_episode() {
        // From the AnimeTosho corpus' file lists.
        let first = |name: &str| parse_episode_span(&name.to_lowercase()).map(|s| s.first);
        assert_eq!(first("Ep-04 Blood Line Fever.mkv"), Some(4));
        assert_eq!(
            first(
                "[FMA1394] Fullmetal Alchemist 23 'Heart of Steel' [Dual Audio] [US BD] [892C8762].mkv"
            ),
            Some(23)
        );
        assert_eq!(
            first("[TardS] Holo no Graffiti 095 Going Wild in a Shopping Mall  (WEB 1080p).mp4"),
            Some(95)
        );
        assert_eq!(
            first("[Samir755] Hunter X hunter 1999 -85- Jan × Ken × Rock.mkv"),
            Some(85)
        );
        // A name that is only an extras label and its number is an extra;
        // `[SP][01]` is a special.
        assert_eq!(first("Previews 01.mkv"), None);
        assert_eq!(first("[G] Opening 01 [1080p].mkv"), None);
        let sp = parse_episode_span(
            &"[DBD-Raws][Mobile Suit Gundam The 08th MS Team Miller`s Report][SP][01][1080P][BDRip][HEVC-10bit][FLAC].mkv".to_lowercase(),
        );
        assert!(sp.is_some_and(|s| s.special), "{sp:?}");
        // A title's own number stays the title's: four digits, unpadded,
        // or opening the name.
        assert_eq!(
            first("Mobile Suit Gundam 0083 Stardust Memory [BD].mkv"),
            None
        );
        assert_eq!(
            first("[CW] 009 Re-Cyborg (2012) [BD 1080p REMUX][TrueHD 5.1][Dual Audio][AVC]"),
            None
        );
        assert_eq!(first("Cyborg 009 Call of Justice [BD].mkv"), None);
        // An episode written with a mark leaves the title's `0` the title's.
        assert_eq!(
            first("[JacobSwaggedUp] Steins;Gate 0 - 23β (BD 1280x720).mp4"),
            None
        );
        assert_eq!(
            first("Mobile Suit Gundam 00 the Movie A wakening of the Trailblazer (2010).mkv"),
            None
        );
        // A movie's number is no episode before the movie's title; the
        // lone video takes the grab's episode instead.
        assert_eq!(
            first("Detective Conan Movie 02 The Fourteenth Target [BD 1080p].mkv"),
            None
        );
        assert_eq!(first("Show 99 Luftballons [1080p].mkv"), None);
    }

    #[test]
    fn a_decimal_after_a_claimed_episode_is_not_a_half_episode() {
        let read = |name: &str| {
            parse_episode_span(&name.to_lowercase()).map(|s| (s.season, s.first, s.special))
        };
        // Ryokan's own name for a show whose episode title has a decimal.
        assert_eq!(
            read("2.5 Dimensional Seduction - S01E24 - 2.5 Dimensional Ririsa.mkv"),
            Some((Some(1), 24, false))
        );
        // Before the tag too: a tag anywhere is the episode.
        assert_eq!(
            read("2.5-jigen no Ririsa - 2.5 Dimensional Seduction - S01E05.mkv"),
            Some((Some(1), 5, false))
        );
        assert_eq!(
            read(
                "Stigmata (2010) - S00E17 - Portrait of the Empress Episode 10.5 [Bluray-1080p].mkv"
            ),
            Some((Some(0), 17, true))
        );
        // A quality score in the metadata.
        assert_eq!(
            read(
                "[Delta] That Time I Got Reincarnated as a Slime S04E23 [1080p CR-WEB-MINI AAC-192 HEVC VMAF-93.5].mkv"
            ),
            Some((Some(4), 23, false))
        );
        assert_eq!(
            read("[Group] Show - 23 [1080p CR-WEB-MINI AAC-192 HEVC VMAF-93.5].mkv"),
            Some((None, 23, false))
        );
        // A half episode is still one, after a dash number that is the
        // name's (`- 100 Years Quest`) too.
        assert_eq!(read("[Group] Show - 07.5 [1080p].mkv"), None);
        assert_eq!(read("[Group] Show Episode 7.5 [1080p].mkv"), None);
        assert_eq!(
            read("[SubsPlease] Fairy Tail - 100 Years Quest - 13.5 (1080p) [CDB92274].mkv"),
            None
        );
        // An episode titled with an extras word alone, after a tag.
        assert_eq!(
            read("Show - S01E05 - Preview.mkv"),
            Some((Some(1), 5, false))
        );
        assert_eq!(read("[Group] Show - 05 - Preview [1080p].mkv"), None);
        assert_eq!(read("Show - S01E05 - NCOP.mkv"), None);
    }

    #[test]
    fn a_number_before_final_is_the_episode() {
        let plain = |name: &str| parse_episode_span(&name.to_lowercase()).map(|s| s.first);
        // A pack's last file ends on `_25_Final_`.
        assert_eq!(
            plain("[EA]Dark_Gathering_25_Final_[1920x1080][BDRIP][HEVC][5C730C8C].mkv"),
            Some(25)
        );
        assert_eq!(plain("Kuromukuro 26 END [720p].mkv"), Some(26));
        // `Final` opening an episode title leaves the number the episode.
        assert_eq!(plain("Show 05 Final Battle [1080p].mkv"), Some(5));
        assert_eq!(plain("Show 07 Final Exam.mkv"), Some(7));
        assert_eq!(
            plain("[Group] Show - 05 - The Final Battle [1080p].mkv"),
            Some(5)
        );
        // After a season already named, the number is the episode.
        assert_eq!(
            plain("[Group] Shingeki no Kyojin The Final Season 05 [1080p].mkv"),
            Some(5)
        );
        // A title's own number before `Final` is vetoed by the series' name,
        // as `Mob Psycho 100 (BD)` is.
        assert_eq!(
            first("Mob Psycho 100 Final [BD].mkv", &["Mob Psycho 100"]),
            None
        );
    }

    #[test]
    fn a_file_under_an_extras_folder_holds_no_episode() {
        use super::{parse_file_path, path_names_extras};
        // The folder is the only sign these are extras.
        for path in [
            "Extras/Previews/Preview 01.mkv",
            "Extra/Preview/Ep. 1.mkv",
            "(Extras)/[MQS] Dragon Quest - Episodes 1 - 4 Recap [DVD Special].mkv",
            "特典映像/[DBD-Raws][Submarine Super 99][Tokuten][07][480P][BDRip][AVC][AC3].mkv",
            "Show\\Extras\\Preview 01.mkv",
            "Bluray Extras/Previews 01.mkv",
            "Disc 2 Extras/Clip 01.mkv",
        ] {
            assert!(path_names_extras(path), "{path}");
            assert_eq!(parse_file_path(path), None, "{path}");
        }
        assert!(path_names_extras("【特典映像】/Clip 01.mkv"));
        assert!(path_names_extras("（特典）/Clip 01.mkv"));
        assert!(path_names_extras(
            "图集/[DBD-Raws][终末的女武神][图集][01][1080P][BDRip][HEVC-10bit][FLAC].mkv"
        ));
        // A special stays a special there.
        assert!(parse_file_path("Extras/[G] Show - OVA 01.mkv").is_some_and(|s| s.special));
        // A show folder that mentions extras is still the show's.
        let main = "[Group] Show (BD) + Extras/[Group] Show - 05 [1080p].mkv";
        assert!(!path_names_extras(main));
        assert_eq!(parse_file_path(main).map(|s| s.first), Some(5));
        // Only the file's own name is read, never a folder's range.
        assert_eq!(
            parse_file_path(
                "[EA]Dark_Gathering_01-25_End_[BDRIP]/[EA]Dark_Gathering_05_[1920x1080][HEVC].mkv"
            )
            .map(|s| s.first),
            Some(5)
        );
    }

    #[test]
    fn a_number_written_again_past_the_name_is_the_episode() {
        assert_eq!(
            first(
                "[EA]Vinland_Saga_Season_2_02_[1080p].mkv",
                &["Vinland Saga Season 2"]
            ),
            Some(2)
        );
        assert_eq!(
            first(
                "[EA]Kaiju_No_8_Season_2_08_[1080p].mkv",
                &["Kaiju No. 8 Season 2"]
            ),
            Some(8)
        );
    }

    #[test]
    fn a_residual_reading_the_name_holds_is_no_episode() {
        assert_eq!(
            first("Mob.Psycho.100.Reigen.1080p.WEB.mkv", &["Mob Psycho 100"]),
            None
        );
        assert_eq!(first("Cyborg.009.Movie.BD.mkv", &["Cyborg 009"]), None);
    }

    #[test]
    fn a_found_name_with_nothing_readable_after_it_keeps_the_plain_reading() {
        assert_eq!(
            first(
                "[EA]Fruits_Basket_2019_05_[1080p].mkv",
                &["Fruits Basket (2019)"]
            ),
            Some(5)
        );
        assert_eq!(
            first(
                "Hunter.x.Hunter.2011.148.1080p.BluRay.x264.mkv",
                &["Hunter x Hunter (2011)"]
            ),
            Some(148)
        );
        assert_eq!(
            first("[Group] K Project 05 (BD 1080p).mkv", &["K"]),
            Some(5)
        );
        assert_eq!(
            first("[EA]Mushoku_Tensei_II_05_[1080p].mkv", &["Mushoku Tensei"]),
            Some(5)
        );
        assert_eq!(
            first(
                "[Group] Haibane Renmei 1 [BD 1080p].mkv",
                &["Haibane Renmei"]
            ),
            Some(1)
        );
        assert_eq!(first("[Group] Show - 5 Pilot.mkv", &["Show"]), Some(5));
    }

    #[test]
    fn where_the_name_is_found_the_episode_follows_it() {
        assert_eq!(
            first("[EA]Kaiju_No_8_08_[1080p].mkv", &["Kaiju No. 8"]),
            Some(8)
        );
        assert_eq!(first("[EA]Kaiju_No_8_[1080p].mkv", &["Kaiju No. 8"]), None);
        assert_eq!(
            first("[EA]Dark_Gathering_24_[1080p].mkv", &["Dark Gathering"]),
            Some(24)
        );
        // A name the series does not carry leaves the file's own reading.
        assert_eq!(
            first("[G] Other Show 05 (1080p).mkv", &["Dark Gathering"]),
            Some(5)
        );
    }

    /// A recap numbered `24.9` (Tensei Shitara Slime Datta Ken, every
    /// group's name for it) is no episode, as `24.5` is not. Read as 24 it
    /// replaced the season's real finale on disk.
    #[test]
    fn a_fraction_in_an_episode_slot_is_no_episode() {
        let span = |name: &str| parse_episode_span(&name.to_lowercase()).map(|s| s.first);
        assert_eq!(
            span("[SubsPlease] Tensei Shitara Slime Datta Ken - 24.5 (1080p) [68981671].mkv"),
            None
        );
        for name in [
            "[SubsPlease] Tensei Shitara Slime Datta Ken - 24.9 (1080p) [68981671].mkv",
            "[SSA] Tensei shitara Slime Datta Ken - 24.9 [1080p].mkv",
            "[LoliHouse] Tensei Shitara Slime Datta Ken - 24.9 [WebRip 1080p HEVC-10bit AAC SRTx3].mkv",
            "[Murraya-Subs] Tensei Shitara Slime Datta Ken - 24.9v2 [1080p].mkv",
            "[Group] Show - 13.25 (1080p).mkv",
            "[DeadFish] Shingeki no Kyojin - 13.5v2 [720p][AAC].mp4",
            "Chitose.Is.in.the.Ramune.Bottle.S01E13.5.Recap.1080p.CR.WEB-DL.AAC2.0.H.264-VARYG.mkv",
        ] {
            assert_eq!(span(name), None, "{name}");
        }
        // EMBER's tag form: the title reader claims episode 24 for it, so
        // the automatic search and the upgrade sweep take it for E24.
        let ember = "[EMBER] Tensei shitara Slime Datta Ken S01E24.9 [1080p] [HEVC WEBRip] (That Time I Got Reincarnated as a Slime)";
        let claimed: Vec<i32> = super::super::parse(ember)
            .release_episodes()
            .into_iter()
            .collect();
        assert!(claimed.is_empty(), "{ember} claims {claimed:?}");
        // Not a fraction: a clock time after a tag, a dotted run, `.0`.
        for (name, ep) in [
            ("Series.S01E04.2-45.PM.[HDTV-720p].mkv", 4),
            ("Series.S02E03.0.21.2160p.WEB-DL.mkv", 3),
            ("[Group] Show - 05.mkv", 5),
            ("[Group] Show - 05 (1080p).mkv", 5),
        ] {
            assert_eq!(span(name), Some(ep), "{name}");
        }
    }

    /// EMBER's film files, and other names that write the bit depth as two
    /// words: the film's name holds no episode.
    #[test]
    fn a_bit_depth_written_as_two_words_is_no_episode() {
        for name in [
            "Seishun.Buta.Yarou.wa.Randoseru.Girl.no.Yume.wo.Minai.1080p.BDRip.10.bits.DTS.x265-EMBER.mkv",
            "Natsu.e.no.Tunnel,Sayonara.no.Deguchi.1080p.BDRip.10.bits.DD.x265-EMBER.mkv",
            "The.Deer.King.1080p.Dual.Audio.BDRip.10.bits.DD+.x265-EMBER.mkv",
            "Rascal.Does.Not.Dream.of.a.Knapsack.Kid.1080p.Dual.Audio.BDRip.10.bits.DD+.x265-EMBER.mkv",
            "One.Piece.Film.Red.1080p.Dual.Audio.BDRip.10.bits.DD.x265-EMBER.mkv",
            "Dragon.Ball.Super.Super.Hero.1080p.Dual.Audio.BDRip.10.bits.DD.x265-EMBER.mkv",
            "Made.in.Abyss-Dawn.of.the.Deep.Soul.1080p.Dual-Audio.BDRip.10.bits.DD.x265-EMBER.mkv",
            "Suzume.2022.1080p.Dual.Audio.BDRip.10.bits.DD+.x265-EMBER.mkv",
            "SpyxFamily.Code-White.1080p.Dual.Audio.BDRip.10.bits.DD+.x265-EMBER.mkv",
            "The.Boy.and.the.Heron.1080p.Dual.Audio.BDRip.10.bits.DD.x265-EMBER.mkv",
            "Tiger.&.Bunny-The.Begining.1080p.Dual.Audio.BDRip.10.bits.DD.x265-EMBER.mkv",
            "Mahouka.Koukou.no.Rettousei-Hoshi.wo.Yobu.Shoujo.Movie1080p BDRip.10.bits.DD.x265-EMBER.mkv",
            "Made in Abyss - Dawn of the Deep Soul 1080p Dual Audio BDRip 10 bits x265-EMBER.mkv",
            "[EMBER] Demon Slayer the Movie - Mugen Train [BDRip] [1080p Dual Audio HEVC 10 bits x265].mkv",
            "[Pixel] Puella Magi Madoka Magica - Part III - Rebellion[1080p][BD][HEVC][10 bit][Dual Audio][Opus] v2.mkv",
            "Show.Title.1080p.x265.10.bit-GROUP.mkv",
            "Show.Title.1080p.x265.8.bit.mkv",
            "Show_Title_10_bit_1080p.mkv",
            "Show Title 1080p - 10 bits - x265.mkv",
            "Show Title - 12 Bit HEVC.mkv",
        ] {
            assert_eq!(parse_episode_span(&name.to_lowercase()), None, "{name}");
        }
        // The episode beside one is still read.
        let plain = |name: &str| parse_episode_span(&name.to_lowercase()).map(|s| s.first);
        for (name, episode) in [
            (
                "Grisaia Phantom Trigger The Animation - 02. Soul Speed 1080p BDRip 10 bits DD x265-EMBER.mkv",
                2,
            ),
            ("K-On! - 10v1 [x265 10 bit 1920x1080 AAC].mkv", 10),
            ("Violet Evergarden - 11 (720p 10 bit EAC-3).mkv", 11),
            ("Show.Title.10.1080p.BDRip.10.bits.x265-GROUP.mkv", 10),
            ("Show.Title.E10.1080p.BDRip.10.bits.x265-GROUP.mkv", 10),
            // An episode whose title opens with the word.
            ("Show Title - 10 Bit by Bit [1080p].mkv", 10),
            ("Show Title - 10 Bit-by-Bit [1080p].mkv", 10),
            ("Show Title - 10 - Bits [1080p].mkv", 10),
            ("Show.Title.10.Bit.by.Bit.1080p.mkv", 10),
        ] {
            assert_eq!(plain(name), Some(episode), "{name}");
        }
    }

    /// `Shingeki no Kyojin OAD - 08` is the eighth OAD, not the TV series'
    /// episode 8. Only the series' names tell that marker from the end of
    /// a show's own name.
    #[test]
    fn a_marker_ending_the_shows_name_is_a_tv_series_special() {
        let special = |name: &str, anchors: &SeriesAnchors| {
            parse_episode_span_for(&name.to_lowercase(), anchors).map(|s| (s.first, s.special))
        };
        for (name, alias, ep) in [
            (
                "[Erai-raws] Shingeki no Kyojin OAD - 01 [1080p][Multiple Subtitle][25D23AE2].mkv",
                "Shingeki no Kyojin",
                1,
            ),
            (
                "[Erai-raws] Shingeki no Kyojin OAD - 08 END [1080p][Multiple Subtitle].mkv",
                "Shingeki no Kyojin",
                8,
            ),
            (
                "[Erai-raws] Watashi no Shiawase na Kekkon Special - 03 [1080p NF WEB-DL AVC AAC][MultiSub][76A2716B].mkv",
                "Watashi no Shiawase na Kekkon",
                3,
            ),
            (
                "High School Fleet OVA - 02 (BD 1080p) [Anarchy].mkv",
                "High School Fleet",
                2,
            ),
            ("[Group] Show Title OAD - 01 The Title.mkv", "Show Title", 1),
        ] {
            let lower = name.to_lowercase();
            assert_eq!(
                parse_episode_span(&lower).map(|s| (s.first, s.special)),
                Some((ep, false)),
                "{name}"
            );
            let tv = SeriesAnchors::new(&[alias]);
            assert_eq!(special(name, &tv), Some((ep, true)), "{name}");
            // For an OVA entry it is the entry's own episode.
            let ova = SeriesAnchors::new(&[alias]).with_specials_as_episodes(true);
            assert_eq!(special(name, &ova), Some((ep, false)), "{name}");
        }
        for (name, alias, ep) in [
            (
                "[Group] A Returner's Magic Should Be Special - 05 [1080p].mkv",
                "A Returner's Magic Should Be Special",
                5,
            ),
            ("[Group] Show Title - 08 [1080p].mkv", "Show Title", 8),
            // The release's own word on its season.
            (
                "[Group] Show Title Special - S01E05 [1080p].mkv",
                "Show Title",
                5,
            ),
        ] {
            let tv = SeriesAnchors::new(&[alias]);
            assert_eq!(special(name, &tv), Some((ep, false)), "{name}");
        }
    }

    /// A dash inside the metadata's bracket: what follows is a channel count
    /// or a bit depth. The first two are real files (nyaa 1584041, and nyaa
    /// 1510600 without its tag).
    #[test]
    fn a_dash_between_two_pieces_of_metadata_numbers_no_episode() {
        for name in [
            "[Rurōni] Made in Abyss ։ Dawn of the Deep Soul (ITA BD 1080p - 5.1ch Dual Audio).mkv",
            "[naiyas] Shingeki no Kyojin (The Final Season Part 2) - (WEBDL 1080p HEVC - 10 AAC Multiple Subtitle).mkv",
            "[Group] Show Title The Movie (BD 1080p HEVC - 10 SDR).mkv",
            "[Group] Show Title The Movie [BD 1080p x265 - 8 FLAC].mkv",
        ] {
            assert_eq!(parse_episode_span(&name.to_lowercase()), None, "{name}");
        }
        for (name, episode) in [
            (
                "[Group] Show Title (BD 1080p HEVC - 10 AAC) - 39 Fanart Corner.mkv",
                39,
            ),
            (
                "[Group] Show Title - 39 Fanart Corner (BD 1080p HEVC - 10 AAC).mkv",
                39,
            ),
            ("[Group] Show Title [1080p] - 05.mkv", 5),
            ("[Group] Show Title 1080p - 10 AAC.mkv", 10),
            ("[Group Show Title - 07 [1080p].mkv", 7),
            ("[Group] Show Title (TV - 10 The Beginning).mkv", 10),
        ] {
            let read = parse_episode_span(&name.to_lowercase()).map(|s| s.first);
            assert_eq!(read, Some(episode), "{name}");
        }
    }

    /// A special marker right before the episode mark numbers the special
    /// (`OVA Episode 02`), and a bonus clip is no episode: neither is the
    /// TV series' episode. The first three are real Nyaa titles (1224818,
    /// 1546657, 2088594).
    #[test]
    fn a_special_word_beside_the_episode_word_names_no_tv_episode() {
        use crate::parse;
        use std::collections::HashSet;
        let cases: &[(&str, &[&str])] = &[
            (
                "[Mushin] Arifureta Shokugyou de Sekai Saikyou OVA Episode 02 Hot Love Springs Eternal (Web720p x264 AAC).mkv",
                &[
                    "Arifureta Shokugyou de Sekai Saikyou",
                    "Arifureta: From Commonplace to World's Strongest",
                ],
            ),
            (
                "Attack on Titan OAD Episode 8 (Lost Girls Episode 3) English Dub 1080p",
                &["Shingeki no Kyojin", "Attack on Titan"],
            ),
            (
                "Toradora Episode 6 Bonus Clip (Ami's Impressions) [BD Remux]",
                &["Toradora!"],
            ),
            (
                "[Group] Show Title - OVA Episode 01 [1080p]",
                &["Show Title"],
            ),
            (
                "[Group] Show Title Special Episode 01 [1080p]",
                &["Show Title"],
            ),
            (
                "[Group] Show Title SP/OVA Episode 02 [1080p]",
                &["Show Title"],
            ),
            ("[Group] Show Title OVA Ep 01 [1080p]", &["Show Title"]),
            ("[Group] Show Title OVA E01 [1080p]", &["Show Title"]),
            (
                "[Group] Show Title OVAs Episode 1-2 [1080p]",
                &["Show Title"],
            ),
            ("[Group] Show Title Special #01 [1080p]", &["Show Title"]),
            ("[Group] Show Title E02 OVA [1080p]", &["Show Title"]),
        ];
        let mut wrong = Vec::new();
        for (title, aliases) in cases {
            let anchors = SeriesAnchors::new(aliases);
            let eps = parse(title).for_series(&anchors).episodes;
            if !eps.is_empty() {
                wrong.push(format!("title {title:?} -> TV episodes {eps:?}"));
            }
            let file = parse_episode_span_for(&title.to_lowercase(), &anchors);
            if file.is_some_and(|s| !s.special) {
                wrong.push(format!("file {title:?} -> {file:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));

        // An OVA entry's own release keeps its number.
        let ova = SeriesAnchors::new(&["Show Title OVA"]).with_specials_as_episodes(true);
        assert_eq!(
            parse("[Group] Show Title OVA Episode 02 [1080p]")
                .for_series(&ova)
                .episodes,
            HashSet::from([2])
        );
        // A tag naming a real season keeps its episode; the marker there
        // starts the episode's own title.
        let tagged =
            "Shadowverse S02E86 Special Episode 4 1080p CR WEB-DL AAC2.0 H 264-VARYG (Multi-Subs)";
        assert_eq!(
            parse(tagged)
                .for_series(&SeriesAnchors::new(&["Shadowverse"]))
                .episodes,
            HashSet::from([86])
        );
        assert_eq!(
            parse("[Group] Show Title - 06 [1080p]")
                .for_series(&SeriesAnchors::new(&["Show Title"]))
                .episodes,
            HashSet::from([6])
        );
    }

    /// A person's own library names a file by its episode and then its
    /// title, and the title holds a number of its own. The titles are real:
    /// JUJUTSU KAISEN 23 is "The Origin of Blind Obedience: 2" (a colon
    /// written ` - `), ONE PIECE 1075 "20 Years Worth of Prayers! ...".
    #[test]
    fn a_number_in_the_episode_title_is_not_the_episode() {
        let plain = |name: &str| parse_episode_span(&name.to_lowercase()).map(|s| s.first);
        let jjk = ["Jujutsu Kaisen"];
        let one_piece = ["ONE PIECE"];
        let jellyfish = ["Yoru no Kurage wa Oyogenai"];
        let mob = ["Mob Psycho 100 III"];
        let cases: &[(&str, &[&str], i32)] = &[
            // After an episode mark.
            (
                "Jujutsu Kaisen - Episode 23 - The Origin of Blind Obedience - 2.mkv",
                &jjk,
                23,
            ),
            (
                "Episode 23 - The Origin of Blind Obedience - 2.mkv",
                &jjk,
                23,
            ),
            (
                "Jujutsu Kaisen E23 - The Origin of Blind Obedience - 2.mkv",
                &jjk,
                23,
            ),
            (
                "Jujutsu Kaisen #23 - The Origin of Blind Obedience - 2.mkv",
                &jjk,
                23,
            ),
            (
                "Yoru no Kurage wa Oyogenai - E06 - 31 (Thirty-One).mkv",
                &jellyfish,
                6,
            ),
            (
                "Mob Psycho 100 III - Episode 03 - Getting Carried Away - 100%.mkv",
                &mob,
                3,
            ),
            // The episode number opens the name.
            ("23 - The Origin of Blind Obedience - 2.mkv", &jjk, 23),
            ("23. The Origin of Blind Obedience - 2.mkv", &jjk, 23),
            ("23_-_The_Origin_of_Blind_Obedience_-_2.mkv", &jjk, 23),
            (
                "1075 - 20 Years Worth of Prayers! Take Back the Land of Wano.mkv",
                &one_piece,
                1075,
            ),
            (
                "151 - 100 Million Man! World's Greatest Power and Pirate Black Beard!.mkv",
                &one_piece,
                151,
            ),
            (
                "160 - 10% Survival Rate! Satori, the Mantra Master!.mkv",
                &one_piece,
                160,
            ),
            (
                "203 - The Pirate Ship Disappears! Fortress Battle, Round #2!.mkv",
                &one_piece,
                203,
            ),
            (
                "207 - 12th Division's New Captain, Kisuke Urahara.mkv",
                &["BLEACH"],
                207,
            ),
            (
                "233 - 100,000,000 Yen Scramble! Giant Athletic Tournament.mkv",
                &["Gintama"],
                233,
            ),
            (
                "23 - Piccolo's Assault! The Missing #20 and the Future Gone Eschew.mkv",
                &["Dragon Ball Kai"],
                23,
            ),
            (
                "One Piece 160 - 10% Survival Rate! Satori, the Mantra Master!.mkv",
                &one_piece,
                160,
            ),
            ("12. Level 6 (Absolute Ability).mkv", &[], 12),
            ("08. Transmission 2 - Encountering the Unknown.mkv", &[], 8),
            (
                "1071. Luffy's Peak - Attained! Gear Five.mkv",
                &one_piece,
                1071,
            ),
            // From the AnimeTosho corpus: a title's comma and number.
            (
                "06 - One Room, 100 Square Feet, Demon Lord Included!.mkv",
                &["Endro!"],
                6,
            ),
        ];
        for (name, aliases, want) in cases {
            assert_eq!(plain(name), Some(*want), "{name}");
            assert_eq!(first(name, aliases), Some(*want), "{name} with its names");
        }
        // Read right before too: the mark is the dash's own number.
        assert_eq!(
            first(
                "Jujutsu Kaisen - 23 - The Origin of Blind Obedience - 2.mkv",
                &jjk
            ),
            Some(23)
        );
        // Nyaa 1512928: `PG-13` is glued to its word like `Title-01`.
        assert_eq!(
            plain(
                "[JIGGYSUBS] Lupin III - Part 6 - ep08  PG-13 subs the way they were meant to be"
            ),
            Some(8)
        );
    }

    /// Cyberpunk: Edgerunners 2's third episode is titled "0+2=1".
    #[test]
    fn a_sum_in_the_episode_title_is_not_the_episode() {
        let plain = |name: &str| parse_episode_span(&name.to_lowercase()).map(|s| s.first);
        let edgerunners = ["Cyberpunk: Edgerunners 2", "Cyberpunk Edgerunners 2"];
        for name in [
            "03 - 0+2=1.mkv",
            "03_-_0+2=1.mkv",
            "03. 0+2=1.mkv",
            "03 - 0+2=1 [1080p].mkv",
            "03. 0+2=1 [1080p].mkv",
            "[Group] 03 - 0+2=1 [1080p].mkv",
            "Cyberpunk Edgerunners 2 - 03 - 0+2=1.mkv",
            "Cyberpunk Edgerunners 2 03 - 0+2=1.mkv",
            "Cyberpunk Edgerunners 2 - S01E03 - 0+2=1.mkv",
            "Cyberpunk Edgerunners - S02E03 - 0+2=1 - (WEB 1080p DD+ YUV444P x265) [6F7AC3E7] [Mira].mkv",
        ] {
            assert_eq!(plain(name), Some(3), "{name}");
            assert_eq!(first(name, &edgerunners), Some(3), "{name} with its names");
        }
        // No number but the title's and the show's.
        for name in [
            "Cyberpunk Edgerunners 2 - 0+2=1.mkv",
            "Cyberpunk Edgerunners 2 - 0+2=1 [1080p].mkv",
        ] {
            assert_eq!(first(name, &edgerunners), None, "{name} with its names");
        }
        for name in ["0+2=1.mkv", "0+2=1 [1080p].mkv", "Show - 0+2=1 [1080p].mkv"] {
            assert_eq!(plain(name), None, "{name}");
        }
        // The show's own number is no more in doubt for the title's.
        assert!(
            !crate::parse("Cyberpunk Edgerunners 2 - S01E03 - 0+2=1.mkv")
                .may_be_another_episode(&SeriesAnchors::new(&edgerunners))
        );
        // A show called by a sum, "22/7: 8+3=?", is still found by it.
        assert_eq!(
            first("22_7 8+3=_ 01 [1080p].mkv", &["22/7: 8+3=?"]),
            Some(1)
        );
        // Without the equals sign the plus joins episodes (nyaa 2173042),
        // and a sign with no sum is a mistyped tag's.
        assert_eq!(
            plain("[NanakoRaws] Doraemon (1979) - 1661+1176 v2 (EX-CS2 TV 1080p HEVC AAC).mkv"),
            Some(1661)
        );
        assert_eq!(plain("Show - S02E=07 [1080p].mkv"), Some(7));
    }

    /// A mark in the show's own name: MARGINAL#4 (nyaa 1849835 is a batch
    /// of it) and `Monster #8`, a name of Kaiju No. 8. Past one, a number
    /// written like an episode is the episode, with the names or without.
    #[test]
    fn a_mark_in_the_show_s_name_is_not_every_episode() {
        let plain = |name: &str| parse_episode_span(&name.to_lowercase()).map(|s| s.first);
        let marginal = ["MARGINAL#4: KISS kara Tsukuru Big Bang"];
        for (name, aliases, want) in [
            (
                "[HorribleSubs] Marginal#4 - Kiss kara Tsukuru Big Bang - 05 [1080p].mkv",
                &marginal[..],
                5,
            ),
            (
                "[HorribleSubs] Marginal#4 - Kiss kara Tsukuru Big Bang - 12 [1080p].mkv",
                &marginal,
                12,
            ),
            ("[HorribleSubs] Marginal#4 - 05 [1080p].mkv", &marginal, 5),
            ("Monster #8 - 05.mkv", &["Kaiju No. 8", "Monster #8"], 5),
            ("E7 AO - 05.mkv", &["Eureka Seven AO", "E7 AO"], 5),
            // Same width: `#28` runs on into the name.
            (
                "Super Electric Robot Iron Man #28 FX - 12.mkv",
                &["Super Electric Robot Iron Man #28 FX"],
                12,
            ),
            // A title in front, the episode at the end.
            (
                "Dragon Ball Kai - #17 and #18 the Androids - 64.mkv",
                &["Dragon Ball Kai"],
                64,
            ),
        ] {
            assert_eq!(plain(name), Some(want), "{name}");
            assert_eq!(first(name, aliases), Some(want), "{name} with its names");
        }
    }

    /// `Show 151 - 100 Million Man!` and `Mob Psycho 100 - 12 Title` are one
    /// shape: only the series' names say whose the first number is.
    #[test]
    fn the_series_names_tell_its_number_from_the_episode_before_a_dash() {
        use super::{library_span, parse_library_name};
        let library = |name: &str, aliases: &[&str]| {
            library_span(&name.to_lowercase(), &SeriesAnchors::new(aliases)).map(|s| s.first)
        };
        let one_piece = ["ONE PIECE", "One Piece"];
        let mob = ["Mob Psycho 100", "Mob Psycho"];
        let eighty_six = ["86", "86 EIGHTY-SIX"];
        let cases: &[(&str, &[&str], i32)] = &[
            (
                "One Piece 151 - 100 Million Man! World's Greatest Power and Pirate Black Beard!.mkv",
                &one_piece,
                151,
            ),
            (
                "ONE PIECE 1075 - 20 Years Worth of Prayers! Take Back the Land of Wano.mkv",
                &one_piece,
                1075,
            ),
            (
                "Jujutsu Kaisen 23 - The Origin of Blind Obedience - 2.mkv",
                &["Jujutsu Kaisen"],
                23,
            ),
            ("Mob Psycho 100 - 12 Some Title.mkv", &mob, 12),
            ("Mob Psycho 100 - Some Title - 5.mkv", &mob, 5),
            // An episode mark in the show's own name.
            ("Monster #8 - 5.mkv", &["Kaiju No. 8", "Monster #8"], 5),
            (
                "Marginal#4 - Kiss kara Tsukuru Big Bang - 5.mkv",
                &["MARGINAL#4: KISS kara Tsukuru Big Bang"],
                5,
            ),
            ("E7 AO - 5.mkv", &["Eureka Seven AO", "E7 AO"], 5),
            (
                "Persona 4 - Episode 4 - Some Title - 2.mkv",
                &["Persona 4"],
                4,
            ),
            (
                "Marginal#4 - E07 - Some Title - 2.mkv",
                &["MARGINAL#4: KISS kara Tsukuru Big Bang"],
                7,
            ),
            ("Eyeshield 21 - 7 Some Title.mkv", &["Eyeshield 21"], 7),
            ("86 - Eighty Six - 5.mkv", &eighty_six, 5),
            // The show's name after the number: an index, not the episode.
            ("02 - Show Title - 5.mkv", &["Show Title"], 5),
        ];
        for (name, aliases, want) in cases {
            assert_eq!(library(name, aliases), Some(*want), "{name}");
            assert_eq!(first(name, aliases), Some(*want), "{name}");
            assert!(
                parse_library_name(&name.to_lowercase()).is_some_and(|(_, settle)| settle),
                "{name} is read again with the names"
            );
        }
        // Without a name found, the dash's number stands.
        assert_eq!(
            library("Mob Psycho 100 - 12 Some Title.mkv", &["Other Show"]),
            Some(12)
        );
        // The names have no say in these.
        for name in [
            "[Group] Show Title - 05 (1080p).mkv",
            "Show Title - S01E05 - 100 Years Later.mkv",
            "Show Title - 05 - 100 Years Later.mkv",
            "Mob Psycho 100 - 05 Some Title.mkv",
            "05 - Some Title.mkv",
            "Fruits Basket 2019 - 5 Some Title.mkv",
            // A number no wider than the later one may be a season's or a
            // sequel's.
            "2 - 5 Some Title.mkv",
            "Chihayafuru 2 - 5 Some Title.mkv",
        ] {
            let read = parse_library_name(&name.to_lowercase());
            assert_eq!(
                read.map(|(s, settle)| (s.first, settle)),
                Some((5, false)),
                "{name}"
            );
        }
        // A file whose only number is the name's keeps the scan's reading.
        assert_eq!(library("Mob Psycho 100 (BD).mkv", &mob), Some(100));
    }

    /// A later number written like an episode is one: zero-padded, or as
    /// wide as the first.
    #[test]
    fn a_number_that_opens_the_name_yields_to_one_written_as_an_episode() {
        let plain = |name: &str| parse_episode_span(&name.to_lowercase()).map(|s| s.first);
        for (name, want) in [
            ("86 - Eighty Six - 05.mkv", 5),
            ("86 - Eighty Six - 12.mkv", 12),
            ("86 - 05 Some Title.mkv", 5),
            ("86 - 12.mkv", 12),
            (
                "86 - Eighty-Six - S01E05 - MULTi 480p WEB x264 -NanDesuKa (CR).mkv",
                5,
            ),
            ("02 - Show Title - Episode 5.mkv", 5),
            ("[Group] 86 - Eighty Six - 5 [1080p].mkv", 5),
            ("91 Days - 5.mkv", 5),
            // A season, or a sequel named by its number.
            ("02 - 10 The Captive Digimon.mkv", 10),
            ("Digimon Adventure 02 - 13 His Master's Voice.mkv", 13),
            ("86 - 12 Some Title.mkv", 12),
        ] {
            assert_eq!(plain(name), Some(want), "{name}");
        }
        // A half episode, an extra and a special name none, whatever opens
        // the name.
        for name in [
            "86 - Eighty Six - 7.5.mkv",
            "01 - Preview 2.mkv",
            "01 - Some Title - OVA.mkv",
        ] {
            assert_eq!(plain(name), None, "{name}");
        }
    }
}
