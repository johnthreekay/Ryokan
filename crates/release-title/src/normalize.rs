//! Step one: turn a raw title into the text the lexer reads.
//!
//! Full-width forms become ASCII, CJK brackets become `[` / `]`, dashes and
//! wave dashes become `-` / `~`, a `★...★` decoration is dropped, and a
//! trailing video or subtitle extension is cut off (a video one marks the
//! title as naming a single file), and a bit depth written as two words is
//! joined into one. Case is kept: the uppercase-only rules (Roman numerals,
//! PROPER / REPACK) read it. HTML entities are not decoded here; every
//! ingress already decodes them once.

use std::borrow::Cow;

use super::rules::classify_word;
use super::vocab::Class;

/// Longest title read, cut on a char boundary. Matches the cap the file
/// parser uses (`media::MAX_RELEASE_TITLE_BYTES`).
const MAX_TITLE_BYTES: usize = 1024;

/// Video containers: a title ending in one names a single file.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "avi", "wmv", "flv", "webm", "m4v", "ts", "m2ts", "mov", "strm",
];

/// Side files whose extension is cut off but says nothing about the release.
const SIDE_EXTENSIONS: &[&str] = &["ass", "srt", "ssa", "sup", "idx", "sub", "nfo", "txt"];

pub(super) struct Normalized {
    pub text: String,
    pub single_file: bool,
}

pub(super) fn normalize(input: &str) -> Normalized {
    let mut end = input.len().min(MAX_TITLE_BYTES);
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut text = String::with_capacity(end);
    for c in input[..end].chars() {
        // `Clevatess Ⅱ`: a Roman-numeral character spelled out.
        match c {
            '\u{2160}'..='\u{216B}' => text.push_str(
                [
                    "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
                ][c as usize - 0x2160],
            ),
            _ => text.push(map_char(c)),
        }
    }
    let text = drop_star_decoration(&text);
    let (text, single_file) = cut_extension(text.trim());
    Normalized {
        text: join_bit_depth(&text).into_owned(),
        single_file,
    }
}

/// Lowercase, apostrophes deleted, diacritics folded.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\'' | '\u{2018}' | '\u{2019}' | '`' | '\u{02BC}' | '\u{00B4}' => {}
            _ => {
                for lower in c.to_lowercase() {
                    out.push(fold_char(lower));
                }
            }
        }
    }
    out
}

fn fold_char(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' => 'i',
        'ñ' | 'ń' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => 'u',
        'ý' | 'ÿ' => 'y',
        'ś' | 'š' => 's',
        'ź' | 'ż' | 'ž' => 'z',
        'ł' => 'l',
        'ř' => 'r',
        'ť' => 't',
        'ď' => 'd',
        // Full-width forms (`ＳＰＹ`) fold onto ASCII.
        '\u{FF10}'..='\u{FF19}' | '\u{FF41}'..='\u{FF5A}' => {
            char::from_u32(c as u32 - 0xFEE0).unwrap_or(c)
        }
        _ => c,
    }
}

/// `BDRip.10.bits.DD`, `HEVC 10 bit`: joined into the word the vocabulary
/// knows (`10bits`), so that no rule reads the number as an episode.
/// `10 Bit by Bit` is an episode and its title: words that go on as a
/// title keep the number, unless metadata comes right before it.
pub(super) fn join_bit_depth(text: &str) -> Cow<'_, str> {
    const GAP: [char; 3] = [' ', '.', '_'];
    let mut out = String::new();
    let mut copied = 0;
    for (at, _) in text.match_indices(['b', 'B']) {
        let word = text[at..].split(|c: char| !c.is_alphanumeric()).next();
        let Some(word) =
            word.filter(|w| w.eq_ignore_ascii_case("bit") || w.eq_ignore_ascii_case("bits"))
        else {
            continue;
        };
        let before = text[..at].trim_end_matches(GAP);
        let name = before.trim_end_matches(|c: char| c.is_ascii_digit());
        if before.len() == at
            || !matches!(&before[name.len()..], "8" | "10" | "12")
            || name.ends_with(char::is_alphanumeric)
        {
            continue;
        }
        let after = &text[at + word.len()..];
        let next = after
            .strip_prefix('-')
            .unwrap_or(after)
            .trim_start_matches(GAP);
        let goes_on = next.starts_with(char::is_alphanumeric);
        let not_in_word = |c: char| !(c.is_alphanumeric() || c == '-');
        let next = next.split(not_in_word).next().unwrap_or_default();
        let previous = name
            .trim_end_matches(GAP)
            .rsplit(not_in_word)
            .next()
            .unwrap_or_default()
            .trim_end_matches('-');
        if goes_on
            && !is_metadata(next)
            && !next.split('-').next().is_some_and(is_metadata)
            && !is_metadata(previous)
            && !previous.rsplit('-').next().is_some_and(is_metadata)
        {
            continue;
        }
        out.push_str(&text[copied..before.len()]);
        copied = at;
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

pub(super) fn is_metadata(word: &str) -> bool {
    matches!(
        classify_word(&word.to_lowercase()),
        Class::Meta | Class::Resolution(_)
    )
}

fn map_char(c: char) -> char {
    match c {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
        '\u{3000}' => ' ',
        '【' | '〔' | '〖' => '[',
        '】' | '〕' | '〗' => ']',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{301C}' | '\u{223C}' => '~',
        // Armenian full stop and modifier colon stand in for `:` in a
        // few titles (`Mob Psycho 100։`, `86꞉ Eighty Six`).
        '\u{0589}' | '\u{A789}' => ':',
        c if c.is_control() => ' ',
        c => c,
    }
}

/// Drops `★10月新番★`-style decoration: a short CJK note between a pair
/// of stars, or after one star up to the next bracket when it is a season
/// note (`★01月新番[Title][01]`). Stars in a title (`夜露死駆★少女`,
/// `KERORO☆ ... Gunsou☆`) stay.
fn drop_star_decoration(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(['★', '☆']) {
        let after = &rest[open + '★'.len_utf8()..];
        let upto = after
            .find(['[', '【', '(', '★', '☆'])
            .unwrap_or(after.len());
        let season_note = &after[..upto];
        if season_note.contains("新番") && season_note.trim().chars().count() <= 12 {
            out.push_str(&rest[..open]);
            out.push(' ');
            rest = after[upto..].trim_start_matches(['★', '☆']);
            continue;
        }
        let Some(close) = after.find(['★', '☆']) else {
            break;
        };
        let note = &after[..close];
        if note.chars().count() <= 12 && !note.is_ascii() && !note.contains(' ') {
            out.push_str(&rest[..open]);
            out.push(' ');
            rest = &after[close + '★'.len_utf8()..];
        } else {
            out.push_str(&rest[..open + '★'.len_utf8()]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Cuts a known extension off the end. Also handles a trailing note after
/// the extension (`[3F752475].mkv (KanColle the Movie)`), which a few
/// uploaders append.
fn cut_extension(text: &str) -> (String, bool) {
    let (body, note) = match text.strip_suffix(')') {
        Some(inner) => match inner.rfind(" (") {
            Some(at) => (&text[..at], &text[at..]),
            None => (text, ""),
        },
        None => (text, ""),
    };
    if let Some(dot) = body.rfind('.') {
        let ext = body[dot + 1..].to_ascii_lowercase();
        let video = VIDEO_EXTENSIONS.contains(&ext.as_str());
        if video || SIDE_EXTENSIONS.contains(&ext.as_str()) {
            let mut out = body[..dot].to_string();
            out.push_str(note);
            return (out, video);
        }
    }
    (text.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_width_and_cjk_brackets_become_ascii() {
        let n = normalize(
            "【喵萌奶茶屋】★10月新番★[賽博浪客 / 電馭叛客：邊緣行者 / Cyberpunk Edgerunners 2][03][1080p][繁日雙語]",
        );
        assert_eq!(
            n.text,
            "[喵萌奶茶屋] [賽博浪客 / 電馭叛客:邊緣行者 / Cyberpunk Edgerunners 2][03][1080p][繁日雙語]"
        );
        assert!(!n.single_file);
    }

    #[test]
    fn a_video_extension_marks_a_single_file() {
        let n = normalize("[SubsPlease] Sora wa Akai Kawa no Hotori - 17 (1080p) [0113A1E2].mkv");
        assert_eq!(
            n.text,
            "[SubsPlease] Sora wa Akai Kawa no Hotori - 17 (1080p) [0113A1E2]"
        );
        assert!(n.single_file);
        let n = normalize(
            "[o7] Gekijouban Kantai Collection (KanColle) (BD 1080p x264 10-bit FLAC) [3F752475].mkv (KanColle the Movie)",
        );
        assert_eq!(
            n.text,
            "[o7] Gekijouban Kantai Collection (KanColle) (BD 1080p x264 10-bit FLAC) [3F752475] (KanColle the Movie)"
        );
        assert!(n.single_file);
        assert!(!normalize("Show.S01.1080p.WEB").single_file);
    }

    #[test]
    fn a_bit_depth_in_two_words_becomes_one() {
        for (text, joined) in [
            ("BDRip.10.bits.DD.x265", "BDRip.10bits.DD.x265"),
            ("[1080p HEVC  10 bits DDP]", "[1080p HEVC  10bits DDP]"),
            ("[HEVC][10 bit][Opus]", "[HEVC][10bit][Opus]"),
            ("x265_8_Bit", "x265_8Bit"),
            ("x265.10.bit-GROUP", "x265.10bit-GROUP"),
            ("Blu-ray 10 bits GROUP", "Blu-ray 10bits GROUP"),
            ("Show 12 bit Blu-ray", "Show 12bit Blu-ray"),
            ("x265 10 bit / x264 8 bit", "x265 10bit / x264 8bit"),
        ] {
            assert_eq!(join_bit_depth(text), joined);
        }
        for text in [
            "Show - 10 Bit by Bit",
            "Show - 10 Bit-by-Bit",
            "16 Bit Show - 05",
            "Show S01E10 Bits",
            "Show - 10 Bitter End [1080p]",
            "Show - 10 [10bit]",
            "Show - 108 bits",
            "HEVC 10-bit",
            "Show - 10 - Bits",
            "8 bité",
        ] {
            assert_eq!(join_bit_depth(text), text);
        }
    }

    #[test]
    fn an_unpaired_star_season_note_is_dropped() {
        let n = normalize("【动漫国字幕组】★01月新番[Anime Series Title～！][01][1080P]");
        assert!(!n.text.contains("新番"), "{}", n.text);
    }

    #[test]
    fn stars_in_a_title_stay() {
        assert_eq!(normalize("夜露死駆★少女").text, "夜露死駆★少女");
        assert_eq!(
            normalize("[AnoZu] KERORO☆ 2026 S01E04 1080p CR WEB-DL AAC 2.0 H.264 | Keroro Gunsou☆")
                .text,
            "[AnoZu] KERORO☆ 2026 S01E04 1080p CR WEB-DL AAC 2.0 H.264 | Keroro Gunsou☆"
        );
    }

    #[test]
    fn dashes_and_wave_dashes_unify() {
        assert_eq!(
            normalize("Rayearth OVA - 01–03").text,
            "Rayearth OVA - 01-03"
        );
        assert_eq!(normalize("～A〜B～").text, "~A~B~");
    }
}
