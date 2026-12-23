//! Title normalization, alias collection, and the auto-search title gate.
//!
//! `matches_target` keeps the releases whose titles name the series. Which
//! entry of a franchise a title names is `services::identify`'s to judge,
//! through the franchise on the `GatePrecompute`.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use regex_lite::Regex;

use crate::services::anilist::{AnimeDetail, RelatedEntry};
use crate::services::identify::{self, Franchise, NumberedSeason};
use crate::services::media;
use crate::services::misgrab::verdict::content_tokens;
use crate::services::numbering::{Numbering, season_tag};
use crate::services::release_title::{self, BesideName, ParsedTitle, ReadingSource, SeriesAnchors};
use crate::services::rss;

use super::pack_detection::is_pack_candidate_relation;
use super::provenance::{AliasMatch, IdentityNote, MatchKind};
use super::{SearchTarget, episode_match, pack_episode_match};

pub fn normalize_title(input: &str) -> String {
    // A name that is wholly one bracket group (AniList's `[Oshi No Ko]`)
    // keeps its text: dropped with the brackets, "" matches every release.
    if let Some(inner) = sole_bracket_group(input) {
        return normalize_title(inner);
    }
    if let Some((name, season)) = bracketed_name(input) {
        return format!("{} {}", normalize_title(name), normalize_title(season));
    }
    let lower = input.to_lowercase();
    let mut cleaned = String::with_capacity(lower.len());
    let mut in_brackets = 0i32;
    let mut previous = ' ';

    for ch in lower.chars() {
        match ch {
            '[' | '(' | '{' => in_brackets += 1,
            ']' | ')' | '}' => {
                in_brackets = (in_brackets - 1).max(0);
                // A year parts what stands around it (`Kanata(2013)HDTV`), a
                // letter does not (`Gi(a)rlish Number`).
                if previous.is_ascii_digit() {
                    cleaned.push(' ');
                }
            }
            _ if in_brackets > 0 => {}
            _ if ch.is_alphanumeric() || ch.is_whitespace() => cleaned.push(ch),
            _ => cleaned.push(' '),
        }
        previous = ch;
    }

    let mut words = cleaned.split_whitespace().peekable();
    let mut kept = Vec::new();
    while let Some(word) = words.next() {
        // Release noise. Extensions survive as bare tokens (a `.` becomes a
        // space); dropping them keeps them out of the surplus budget of
        // `passes_content_surplus_check`.
        let noise = match word {
            "1080p" | "720p" | "2160p" | "webrip" | "web" | "bluray" | "aac" | "hevc" | "x265"
            | "x264" | "audio" | "multisub" | "mkv" | "mp4" | "mka" => true,
            // All that tells "Armitage III: Dual Matrix" from the film "Poly
            // Matrix" beside it.
            "dual" => !words
                .peek()
                .is_some_and(|next| release_title::dual_names(next)),
            _ => false,
        };
        if !noise {
            kept.push(word);
        }
    }
    kept.join(" ")
}

/// The text inside `input` when the whole (trimmed) input is a single
/// bracket group, depth counted the way `normalize_title` counts it.
/// `[Group][Show][01]` is several groups and answers `None`.
pub fn sole_bracket_group(input: &str) -> Option<&str> {
    let trimmed = input.trim();
    if !trimmed.starts_with(['[', '(', '{']) {
        return None;
    }
    let mut depth = 0i32;
    for (i, ch) in trimmed.char_indices() {
        match ch {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => {
                depth -= 1;
                if depth == 0 {
                    let end = i + ch.len_utf8();
                    return (end == trimmed.len()).then(|| &trimmed[1..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// A name in brackets with its season behind it, and the text from the season
/// on: `[Oshi no Ko] 2nd Season`, `[DB] [Oshi no Ko] 3rd Season [1080p]`. Only
/// bracket groups may come before it. The one group before `S2 - 05` is who
/// released it.
fn bracketed_name(input: &str) -> Option<(&str, &str)> {
    let mut rest = input.trim_start();
    let mut groups = 0;
    let mut name = "";
    while let Some(inside) = rest.strip_prefix('[') {
        let (group, after) = inside.split_once(']')?;
        name = group;
        groups += 1;
        rest = after.trim_start();
    }
    if groups == 0 || name.contains('[') {
        return None;
    }
    let text = rest.to_lowercase();
    let words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(5)
        .collect();
    let number = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
    let after = match words.as_slice() {
        ["final", "season", after @ ..] | ["the", "final", "season", after @ ..] => after,
        ["season", n, after @ ..] if number(n) => after,
        [nth, "season", after @ ..] if nth.starts_with(|c: char| c.is_ascii_digit()) => after,
        [tag, after @ ..] if tag.strip_prefix('s').is_some_and(number) => after,
        _ => return None,
    };
    let ends_there = matches!(after, [] | ["part" | "cour", _]);
    (groups > 1 || ends_there).then_some((name, rest))
}

/// The words [`normalize_title`] drops with their brackets, lowercased:
/// `movie` for "ONE PIECE (Movie)", whose normalized name is the show's.
pub fn bracketed_words(title: &str) -> Vec<String> {
    if sole_bracket_group(title).is_some() {
        return Vec::new();
    }
    let title = bracketed_name(title).map_or(title, |(_, season)| season);
    let mut depth = 0i32;
    let inside: String = title
        .to_lowercase()
        .chars()
        .map(|c| match c {
            '[' | '(' | '{' => {
                depth += 1;
                ' '
            }
            ']' | ')' | '}' => {
                depth = (depth - 1).max(0);
                ' '
            }
            _ if depth > 0 && c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect();
    inside.split_whitespace().map(str::to_string).collect()
}

/// Symbols that alone tell an entry's name from its show's: "Go-toubun no
/// Hanayome *" and "Go-toubun no Hanayome∽" are specials of `Go-toubun no
/// Hanayome`. [`normalize_title`] drops them like any other.
const NAME_MARKS: &[char] = &['*', '＊', '∽', '∬', '◎'];

/// The [`NAME_MARKS`] in `title`.
pub fn name_marks(title: &str) -> Vec<String> {
    title
        .chars()
        .filter(|c| NAME_MARKS.contains(c))
        .map(String::from)
        .collect()
}

pub fn token_set(value: &str) -> HashSet<String> {
    value
        .split_whitespace()
        // One-character tokens only when numeric: the "0" of "Jujutsu
        // Kaisen 0" is all that tells the film from the series.
        .filter(|token| token.len() > 1 || token.chars().all(|c| c.is_ascii_digit()))
        .map(|token| token.to_string())
        .collect()
}

pub fn token_overlap_ratio(a: &HashSet<String>, b: &HashSet<String>) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let common = a.intersection(b).count() as f32;
    common / b.len() as f32
}

/// Tokens so common in anime titles that they say nothing about which
/// title a release belongs to: English function words, romaji particles,
/// format nouns. The fuzzy overlap counts only the other tokens; otherwise
/// the alias `Risa THE ANIMATION` clears the 0.6 gate on `the` +
/// `animation` alone and matches every "The Animation" release. A new
/// generic token goes here with a regression test; don't lower thresholds.
const GENERIC_TITLE_TOKENS: &[&str] = &[
    // English function words.
    "the",
    "a",
    "an",
    "of",
    "and",
    "in",
    "on",
    "at",
    "to",
    "for",
    "with",
    "from",
    "by",
    "vs",
    "or",
    // Romaji particles.
    "no",
    "wa",
    "ga",
    "ni",
    "wo",
    "de",
    "mo",
    "ka",
    "ne",
    "yo",
    // Format / packaging nouns.
    "animation",
    "anime",
    "movie",
    "film",
    "series",
    "season",
    "seasons",
    "part",
    "ova",
    "oad",
    "ona",
    "tv",
    "special",
    "specials",
    "episode",
    "episodes",
];

pub fn is_generic_title_token(token: &str) -> bool {
    GENERIC_TITLE_TOKENS.contains(&token)
}

/// Share of the alias's distinctive tokens (not `GENERIC_TITLE_TOKENS`)
/// found in the title. An all-generic alias (`The Movie`) scores 0.0, so
/// only a verbatim match can take it.
pub fn distinctive_overlap_ratio(
    title_tokens: &HashSet<String>,
    alias_tokens: &HashSet<String>,
) -> f32 {
    let distinctive: HashSet<String> = alias_tokens
        .iter()
        .filter(|t| !is_generic_title_token(t))
        .cloned()
        .collect();
    if distinctive.is_empty() {
        return 0.0;
    }
    token_overlap_ratio(title_tokens, &distinctive)
}

/// Fold a series row's alternate titles into the detail's synonyms so
/// every alias builder (search gate, RSS, misgrab verdict) sees them.
pub fn with_alternate_titles(mut detail: AnimeDetail, raw: &str) -> AnimeDetail {
    for title in crate::models::series::parse_alternate_titles(raw) {
        if !detail
            .synonyms
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&title))
        {
            detail.synonyms.push(title);
        }
    }
    detail
}

pub fn collect_aliases(detail: &AnimeDetail) -> Vec<String> {
    dedupe_strings(vec![
        detail.title_romaji.clone(),
        detail.title_english.clone(),
        detail.title_native.clone(),
    ])
}

// Sequel / part variant aliases.
//
// Nyaa's search is AND-tokenized: the alias `Sono Bisque Doll wa Koi wo Suru
// 2nd Season` demands {2nd, season} and shuts out releases naming the cour
// `S2`; `Kizumonogatari II: Nekketsu-hen` misses `Kizumonogatari - 02`. So a
// sequel/part marker yields a base plus the shorthand forms groups use,
// fed both to the queries and to `matches_target`'s alias list. Every
// variant is another request per sweep, so the set stays small. The episode
// check still decides between parts (`Kizumonogatari - 01` is not Part 2).

// The season patterns allow text after the marker (`\b(.*)$`): AniList's
// COTE S4 is `... 4th Season 2-nensei-hen Ichi Gakki` while groups publish
// `... S4 - 06`. The `\b` keeps `Seasonal` from reading as `Season`.
static RE_ORDINAL_SEASON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.+?)\s+(\d+)(?:st|nd|rd|th)\s+Season\b(.*)$").unwrap());
static RE_WORD_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?)\s+(First|Second|Third|Fourth|Fifth|Sixth)\s+Season\b(.*)$").unwrap()
});
static RE_SEASON_N: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.+?)\s+Season\s+(\d+)\b(.*)$").unwrap());
static RE_S_N: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.+?)\s+S(\d{1,2})\b(.*)$").unwrap());
static RE_PART_N: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(.+?)\s+Part\s+(\d+)(?::\s+.+)?\s*$").unwrap());
static RE_PART_ROMAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?)\s+Part\s+(II|III|IV|V|VI|VII|VIII|IX|X)(?::\s+.+)?\s*$").unwrap()
});
// Roman numeral at the tail, optionally followed by `: subtitle`. Not a
// plain "I", which is too often an initial.
static RE_ROMAN_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?)\s+(II|III|IV|V|VI|VII|VIII|IX|X)(?::\s+.+)?\s*$").unwrap()
});

fn ordinal_word_to_n(word: &str) -> Option<u32> {
    match word.to_ascii_lowercase().as_str() {
        "first" => Some(1),
        "second" => Some(2),
        "third" => Some(3),
        "fourth" => Some(4),
        "fifth" => Some(5),
        "sixth" => Some(6),
        _ => None,
    }
}

fn n_to_roman(n: u32) -> Option<&'static str> {
    match n {
        1 => Some("I"),
        2 => Some("II"),
        3 => Some("III"),
        4 => Some("IV"),
        5 => Some("V"),
        6 => Some("VI"),
        7 => Some("VII"),
        8 => Some("VIII"),
        9 => Some("IX"),
        10 => Some("X"),
        _ => None,
    }
}

/// Words after a season marker that make the entry something other than
/// the season: its OVA, specials, a recap or a film.
const SEASON_SIDE_ENTRY_WORDS: &[&str] = &[
    "ova",
    "ovas",
    "oad",
    "oads",
    "ona",
    "special",
    "specials",
    "movie",
    "film",
    "recap",
    "summary",
    "soushuuhen",
];

/// Whether the text after a season marker makes the entry a side entry of
/// the season ("Golden Kamuy 2nd Season OVA"), whose name `Golden Kamuy S2 -
/// 01` does not give. For an entry that can be a season (`can_be_a_season`)
/// an arc name or a part after the marker still names it ("Season 3: The
/// Culling Game Part 1"). For any other, all that says more is its own name:
/// "3rd Season: Kanwa - Diablo Nikki" is one special of the third season.
fn names_a_side_entry(after_marker: &str, can_be_a_season: bool) -> bool {
    after_marker
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| SEASON_SIDE_ENTRY_WORDS.contains(&word))
        || !can_be_a_season && says_more(&normalize_title(after_marker))
}

/// Whether an entry can be a season of its show, by its AniList format and
/// episode count. A film, a one-episode entry, an OVA and a special come
/// beside the seasons, though their names may hold one's number. An ONA of
/// several episodes can be one.
pub fn can_be_a_season(format: &str, episodes: Option<i32>) -> bool {
    let format = format.trim().to_ascii_uppercase();
    !media::EntryShape::of(&format, episodes).is_single()
        && format != "OVA"
        && !format.contains("SPECIAL")
}

/// Whether `alias` names a side entry of the season its marker gives
/// ([`SequelBase::side_entry`]).
pub fn names_beside_its_season(alias: &str, can_be_a_season: bool) -> bool {
    extract_sequel_position(alias, can_be_a_season).is_some_and(|(_, _, side_entry)| side_entry)
}

/// The franchise base and position of the alias's sequel/part marker. Part
/// and Roman markers must end the alias (or precede a `: subtitle`). The flag
/// is `names_a_side_entry` for the text after a season marker.
fn extract_sequel_position(alias: &str, can_be_a_season: bool) -> Option<(String, u32, bool)> {
    // The unambiguous season forms first.
    let side_entry = |cap: &regex_lite::Captures<'_>| {
        cap.get(3)
            .is_some_and(|m| names_a_side_entry(m.as_str(), can_be_a_season))
    };
    if let Some(cap) = RE_ORDINAL_SEASON.captures(alias) {
        let base = cap.get(1)?.as_str().trim();
        let n: u32 = cap.get(2)?.as_str().parse().ok()?;
        if !base.is_empty() && (1..=20).contains(&n) {
            return Some((base.to_string(), n, side_entry(&cap)));
        }
    }
    if let Some(cap) = RE_WORD_SEASON.captures(alias) {
        let base = cap.get(1)?.as_str().trim();
        let n = ordinal_word_to_n(cap.get(2)?.as_str())?;
        if !base.is_empty() {
            return Some((base.to_string(), n, side_entry(&cap)));
        }
    }
    if let Some(cap) = RE_SEASON_N.captures(alias) {
        let base = cap.get(1)?.as_str().trim();
        let n: u32 = cap.get(2)?.as_str().parse().ok()?;
        if !base.is_empty() && (1..=20).contains(&n) {
            return Some((base.to_string(), n, side_entry(&cap)));
        }
    }
    if let Some(cap) = RE_S_N.captures(alias) {
        let base = cap.get(1)?.as_str().trim();
        let n: u32 = cap.get(2)?.as_str().parse().ok()?;
        if !base.is_empty() && (1..=20).contains(&n) {
            return Some((base.to_string(), n, side_entry(&cap)));
        }
    }
    if let Some(cap) = RE_PART_N.captures(alias) {
        let base = cap.get(1)?.as_str().trim();
        let n: u32 = cap.get(2)?.as_str().parse().ok()?;
        if !base.is_empty() && (1..=20).contains(&n) {
            return Some((base.to_string(), n, false));
        }
    }
    if let Some(cap) = RE_PART_ROMAN.captures(alias) {
        let base = cap.get(1)?.as_str().trim();
        let n = release_title::roman_value(cap.get(2)?.as_str())?;
        if !base.is_empty() {
            return Some((base.to_string(), n, false));
        }
    }
    numeral_position(alias).map(|(base, n)| (base, n, false))
}

/// The alias cut at the Roman numeral that ends it or its first part, and
/// the numeral's value.
fn numeral_position(alias: &str) -> Option<(String, u32)> {
    let cap = RE_ROMAN_TAIL.captures(alias)?;
    let base = cap.get(1)?.as_str().trim();
    let n = release_title::roman_value(cap.get(2)?.as_str())?;
    (!base.is_empty()).then(|| (base.to_string(), n))
}

/// Whether a sequel base is distinctive enough for variants. `Gundam S2`
/// would substring-match every unrelated Gundam entry.
pub(crate) fn is_distinctive_base(base: &str) -> bool {
    let normalized = normalize_title(base);
    let token_count = normalized.split_whitespace().count();
    if token_count >= 2 {
        return true;
    }
    // One token needs 7 characters: `Overlord`, `Danmachi` pass; `Gundam`,
    // `Naruto`, `Bleach` (franchises with many entries) don't.
    normalized.chars().count() >= 7
}

/// The alias cut at its season or part marker, and the position: "JUJUTSU
/// KAISEN" and 3 for "JUJUTSU KAISEN Season 3: The Culling Game Part 1". For a
/// caller that matches the season itself (RSS). `None` with no marker or a
/// base that isn't distinctive. `can_be_a_season` is the entry's
/// ([`can_be_a_season`]).
pub fn sequel_base(alias: &str, can_be_a_season: bool) -> Option<SequelBase> {
    extract_sequel_position(alias, can_be_a_season)
        .filter(|(base, _, _)| is_distinctive_base(base))
        .map(|(name, position, side_entry)| SequelBase {
            name,
            position,
            side_entry,
        })
}

/// A sequel's name cut at its season or part marker ([`sequel_base`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequelBase {
    pub name: String,
    /// The season or part the marker gives.
    pub position: u32,
    /// The entry is a side entry of the season ("Golden Kamuy 2nd Season
    /// OVA", a special called "3rd Season: Kanwa - Diablo Nikki"). A release
    /// naming the season names it only when it says it is a special itself
    /// (`One Punch Man S2 - OVA4`); no variants are built.
    pub side_entry: bool,
}

/// The shorthand forms groups give a sequel or part: `S{N}`, `S{NN}`,
/// `- {NN}` (film trilogies like Kizumonogatari) and `{base} {roman}`
/// (Overlord IV), the last only when the alias doesn't already end in it.
/// Each variant costs a request per sweep, so the set stays small. None for
/// an alias with no marker, a side entry, or a base that isn't distinctive.
/// `can_be_a_season` is the entry's ([`can_be_a_season`]).
pub fn sequel_variant_aliases(aliases: &[String], can_be_a_season: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for alias in aliases {
        let Some((base, pos, side_entry)) = extract_sequel_position(alias, can_be_a_season) else {
            continue;
        };
        if side_entry || !is_distinctive_base(&base) {
            continue;
        }
        let film = film_variant(&base, pos);
        let base = without_brackets(&base);
        out.push(format!("{} S{}", base, pos));
        out.push(format!("{} S{:02}", base, pos));
        out.push(film);
        if let Some(roman) = n_to_roman(pos) {
            let duplicate = alias
                .to_ascii_lowercase()
                .trim_end()
                .ends_with(&format!(" {}", roman.to_ascii_lowercase()));
            if !duplicate {
                out.push(format!("{} {}", base, roman));
            }
        }
    }
    dedupe_strings(out)
}

/// `- {NN}` behind a sequel's base.
fn film_variant(base: &str, position: u32) -> String {
    format!("{} - {:02}", without_brackets(base), position)
}

/// A name out of the brackets that hold all of it, which with a number behind
/// them would read as the release's group: "[Oshi no Ko]".
fn without_brackets(name: &str) -> &str {
    sole_bracket_group(name).unwrap_or(name)
}

/// [`sequel_variant_aliases`] of an entry's own names. A Roman numeral gives
/// `- {NN}` only to a film, whose place in its set it is. In any other
/// entry's name it is the season ("Mushoku Tensei II", its episode 0 too),
/// and `Mushoku Tensei - 02` is an episode of the first one.
pub fn sequel_variants_of(detail: &AnimeDetail, aliases: &[String]) -> Vec<String> {
    let can_be_a_season = can_be_a_season(&detail.format, detail.episodes);
    let mut variants = sequel_variant_aliases(aliases, can_be_a_season);
    if !detail.format.trim().eq_ignore_ascii_case("MOVIE") {
        let numbered: HashSet<String> = aliases
            .iter()
            .filter_map(|alias| numeral_position(alias))
            .map(|(base, n)| film_variant(&base, n))
            .collect();
        variants.retain(|variant| !numbered.contains(variant));
    }
    variants
}

/// The variants of [`sequel_variant_aliases`] that name a season, for the
/// names of a show's seasons: not `- {NN}`, which beside an episode number is
/// no season.
pub fn season_variant_aliases(aliases: &[String]) -> Vec<String> {
    aliases
        .iter()
        .flat_map(|alias| {
            let film =
                extract_sequel_position(alias, true).map(|(base, pos, _)| film_variant(&base, pos));
            sequel_variant_aliases(std::slice::from_ref(alias), true)
                .into_iter()
                .filter(move |variant| Some(variant) != film.as_ref())
        })
        .collect()
}

/// What groups call a series whose title gives its season with a bare number
/// at its end: `Show S2` and `Show S02` for "Show 2". None for a base that
/// isn't distinctive.
pub fn numbered_season_aliases(numbered: &NumberedSeason) -> Vec<String> {
    let season = numbered.season;
    let shows = numbered
        .shows
        .iter()
        .filter(|show| is_distinctive_base(show));
    let named = |show: &String| [format!("{show} S{season}"), format!("{show} S{season:02}")];
    dedupe_strings(shows.flat_map(named).collect())
}

/// Distinctive titles of this series' relatives (sequels, prequels, side
/// stories, alternatives, spin-offs, summaries). The misgrab verdict counts
/// a file naming one as related; the search gate judges relatives through
/// `services::identify` instead.
///
/// Only titles of two tokens or more that are not inside one of the
/// series' own aliases (a prequel named by the bare franchise tells nothing
/// apart). Returned raw, for the caller to normalize like a release title.
pub fn collect_sibling_aliases(detail: &AnimeDetail, own_aliases: &[String]) -> Vec<String> {
    if detail.id <= 0 || detail.relations.is_empty() {
        return Vec::new();
    }

    let normalized_own: Vec<String> = own_aliases
        .iter()
        .map(|a| normalize_title(a))
        .filter(|s| !s.is_empty())
        .collect();

    let mut out: Vec<String> = Vec::new();
    for rel in &detail.relations {
        if !rel.media_type.eq_ignore_ascii_case("ANIME") {
            continue;
        }
        if !is_pack_candidate_relation(&rel.relation_type) {
            continue;
        }
        for raw in [
            rel.title_english.as_str(),
            rel.title_romaji.as_str(),
            rel.title_native.as_str(),
        ] {
            if raw.is_empty() {
                continue;
            }
            let normalized = normalize_title(raw);
            if normalized.split_whitespace().count() < 2 {
                continue;
            }
            if normalized_own.iter().any(|own| own.contains(&normalized)) {
                continue;
            }
            out.push(raw.to_string());
        }
    }
    dedupe_strings(out)
}

/// What the title gate holds for one sweep: the series' names as
/// `release_title` reads them and its franchise. Built once per collector
/// pass.
#[derive(Debug, Clone, Default)]
pub struct GatePrecompute {
    /// For the episode check: a bare number right after the series' name is
    /// its episode, a number inside the name (`Mob Psycho 100`) never is.
    anchors: SeriesAnchors,
    /// The series' franchise. When set, `services::identify` decides
    /// whether another entry fits a release better.
    franchise: Option<Arc<Franchise>>,
    /// Franchise entries that are library series too. An automatic path
    /// rejects a release that ties with one, as Sonarr rejects a release two
    /// library series fit.
    tracked: Arc<HashSet<i64>>,
    /// For a film or one-episode entry searched as one release: what else
    /// can claim a title that names no episode.
    whole_entry: Option<Arc<rss::WholeEntry>>,
}

impl GatePrecompute {
    pub fn build(own_aliases: &[String]) -> Self {
        Self::build_with_anchors(own_aliases, &[])
    }

    /// `build`, plus names the episode check reads the series by that are
    /// not aliases (its `franchise_names`), so `Steel Ball Run - JoJo's
    /// Bizarre Adventure 02` keeps its episode.
    pub fn build_with_anchors(own_aliases: &[String], anchor_names: &[String]) -> Self {
        Self {
            anchors: SeriesAnchors::new(&[own_aliases, anchor_names].concat()),
            franchise: None,
            tracked: Arc::default(),
            whole_entry: None,
        }
    }

    /// The series' AniList format decides what a special is: for a TV
    /// entry `OVA 01` names no episode, for an OVA / ONA / special /
    /// movie entry it is episode 1. Without this call, TV.
    pub fn with_series_format(mut self, format: &str) -> Self {
        self.anchors = self
            .anchors
            .with_specials_as_episodes(!media::is_tv_format(format));
        self
    }

    /// Judge releases against the series' franchise (`identify`).
    pub fn with_franchise(mut self, franchise: Arc<Franchise>) -> Self {
        self.franchise = Some(franchise);
        self
    }

    pub fn franchise(&self) -> Option<&Arc<Franchise>> {
        self.franchise.as_ref()
    }

    /// The franchise entries that are library series too.
    pub fn with_tracked(mut self, tracked: Arc<HashSet<i64>>) -> Self {
        self.tracked = tracked;
        self
    }

    pub fn is_tracked(&self, entry: i64) -> bool {
        self.tracked.contains(&entry)
    }

    /// `identify::later_namesake` for a release posted in `year`.
    pub fn later_namesake(&self, title: &str, year: Option<i32>) -> Option<identify::Tie> {
        identify::later_namesake(self.franchise.as_ref()?, &release_title::parse(title), year)
    }

    /// `identify::named_by_marks_alone`.
    pub fn named_by_marks_alone(&self, title: &str) -> Option<String> {
        identify::named_by_marks_alone(self.franchise.as_ref()?, &release_title::parse(title))
    }

    /// `identify::is_the_next_part` of the series.
    pub fn is_the_next_part(&self, entry: i64) -> bool {
        let franchise = self.franchise.as_ref();
        franchise.is_some_and(|franchise| identify::is_the_next_part(franchise, entry))
    }

    /// `identify::names_past_a_tie` for a title that ties with `entry`.
    pub fn names_past_a_tie(&self, title: &str, entry: i64) -> bool {
        self.franchise.as_ref().is_some_and(|franchise| {
            identify::names_past_a_tie(franchise, entry, &release_title::parse(title))
        })
    }

    /// For an entry RSS has a rule of its own for (`rss::WholeEntry`): a film
    /// or one-episode entry searched as one release, and an OVA or special of
    /// several episodes. `None` for every other search, including a batch
    /// list's `Single` target over a series.
    pub fn with_whole_entry(mut self, whole_entry: Option<Arc<rss::WholeEntry>>) -> Self {
        self.whole_entry = whole_entry;
        self
    }

    /// What keeps `title` from being a film's or one-episode entry's one
    /// release. `None` with no such entry, and for an episode target of a
    /// one-episode entry. An OVA or special of several episodes is only
    /// refused a season of the show.
    ///
    /// - It is a season or a run of episodes, or an episode of the show the
    ///   entry shares a name with.
    /// - It is a later film of the show (`One Piece - Movie 9` for "ONE
    ///   PIECE (Movie)").
    /// - It names no episode, and a series of the same name can claim it
    ///   too, or it is a series with its OVA. A series' disc release names
    ///   no episode either (`[Asenshi] Little Witch Academia [BD 810p AAC]`
    ///   is the 25-episode series, not the 2013 film).
    /// - It counts past the entry (`Steel Ball Run - JoJo's Bizarre
    ///   Adventure 06` for the one-episode 1st STAGE): the next entry's
    ///   episode, whether or not that entry is known. Unless the title
    ///   says the entry's whole name and nothing else can claim it: a
    ///   resolution or a group's own count then reads as a number
    ///   (`Slayers Premium 2001 - 063`). A special's number is left alone,
    ///   it counts the show's specials.
    /// - It is another of the show's specials, by its title or by the number
    ///   TVDB gives it (`One Piece - S00E04 - Movie 02` for Movie 1).
    pub fn whole_entry_refusal(
        &self,
        title: &str,
        target: &SearchTarget,
    ) -> Option<rss::WholeEntryRefusal> {
        let whole_entry = self.whole_entry.as_ref()?;
        if whole_entry.is_one_episode() && !matches!(target, SearchTarget::Single) {
            return None;
        }
        let parsed = release_title::parse(title);
        let episodes = parsed.for_series(&self.anchors).episodes;
        if whole_entry.is_one_episode()
            && let Some(number) = self.names_anothers_special(title, &parsed, &episodes)
        {
            return Some(rss::WholeEntryRefusal::PastTheEntry(number));
        }
        if whole_entry.is_one_episode()
            && let (Some(&first), Some(&last)) = (episodes.iter().min(), episodes.iter().max())
            && let Some(franchise) = self.franchise.as_ref()
            && !parsed.is_special_for(&self.anchors)
            && identify::counts_past_the_target(franchise, first, last)
        {
            if !identify::names_the_target_all_the_same(franchise, &parsed, first) {
                return Some(rss::WholeEntryRefusal::PastTheEntry(first));
            }
            if let Some(claim) = whole_entry.claim_of_another(title) {
                return Some(claim);
            }
        }
        whole_entry.refusal(title, &episodes)
    }

    /// The number of a season 0 `title` that is another entry's
    /// (`identify::whose_specials`), as the import would find. Not a
    /// `S00E01`, which groups tag any film with.
    fn names_anothers_special(
        &self,
        title: &str,
        parsed: &release_title::ParsedTitle,
        episodes: &HashSet<i32>,
    ) -> Option<i32> {
        let number = episodes
            .iter()
            .copied()
            .find(|n| *n > 1 && episodes.len() == 1 && parsed.is_season_zero())?;
        let names = [title.to_string()];
        let whose = identify::whose_specials(self.franchise.as_ref()?, &names, number..=number);
        (whose == identify::Specials::Anothers).then_some(number)
    }

    /// Whether `release` is a special of the show and no episode of the
    /// series: any special for a TV series, and for the other formats one
    /// tagged season 0, unless the series is filed there itself
    /// (`identify::takes_season_zero`).
    pub fn is_a_special_beside(&self, release: &release_title::ParsedTitle) -> bool {
        if !self.anchors.specials_are_episodes() {
            return release.is_special_for(&self.anchors);
        }
        release.is_season_zero()
            && !self.franchise.as_deref().is_some_and(|f| {
                identify::takes_season_zero(&f.target().format, f.target().episodes, Some(f))
            })
    }

    /// The number of `title`, matched by `name`, when it is a later episode
    /// than the first, which a film or one-episode entry does not have.
    /// `None` for every other search, as [`Self::whole_entry_refusal`], and
    /// for a title that gives the entry's own title in full, which is no
    /// show's (`rss::WholeEntry::is_given_in_full`): `Shingeki no Kyojin: The
    /// Final Season - Kanketsu-hen Kouhen S04E30`.
    ///
    /// By one of the provider's titles, a number that is the entry's own
    /// passes (`identify::counts_past_the_target`). By an alternate title or
    /// a piece of a title that is not enough: Steel Ball Run is Part 7, and
    /// `Steel Ball Run - 07` the show's episode.
    ///
    /// Not every number is an episode's. A special's is its place among the
    /// franchise's (`S00E03`, `OVA 02`). A film's in its set is part of `name`
    /// (a synonym) or stands alone before it (`Kara no Kyoukai - 05 - Mujun
    /// Rasen`). And the second of two specials in a row is `02`
    /// (`identify::place_in_run`).
    pub fn names_a_later_episode(
        &self,
        title: &str,
        name: &str,
        target: &SearchTarget,
    ) -> Option<i32> {
        let whole_entry = self.whole_entry.as_ref().filter(|e| e.is_one_episode())?;
        if !matches!(target, SearchTarget::Single) || whole_entry.has_several_episodes() {
            return None;
        }
        let episodes_of = |text: &str| {
            release_title::parse(text)
                .for_series(&self.anchors)
                .episodes
        };
        let parsed = release_title::parse(title);
        let episodes = parsed.for_series(&self.anchors).episodes;
        let first = episodes.iter().copied().filter(|n| *n > 1).min()?;
        let is_its_own = || {
            whole_entry.is_titled(name)
                && self
                    .franchise
                    .as_deref()
                    .is_some_and(|f| !identify::counts_past_the_target(f, first, first))
        };
        if parsed.special || whole_entry.is_given_in_full(title) || is_its_own() {
            return None;
        }
        let place_in_run = self.franchise.as_deref().map(identify::place_in_run);
        let place_in_a_set = episodes == episodes_of(name)
            || episodes.len() == 1
                && season_tag(&parsed).is_none()
                && (place_in_run == Some(first)
                    || from_name_on(title, name).is_some_and(|rest| episodes_of(rest).is_empty()));
        (!place_in_a_set).then_some(first)
    }

    /// Whether `title` says no more of a film or one-episode entry than
    /// `name`, the end of one of its `names`, and no related entry can say
    /// whose name that is. "Unanswered//butterfly: Sword Art Online" ends on
    /// the show's name, "Kusuriya no Hitorigoto: Bouhi no Hihou" on the
    /// film's, and `Kusuriya no Hitorigoto Movie - Bouhi no Hihou` says both
    /// halves.
    pub fn says_only_the_end(
        &self,
        title: &str,
        name: &str,
        names: &[String],
        target: &SearchTarget,
    ) -> bool {
        if !matches!(target, SearchTarget::Single)
            || !self
                .whole_entry
                .as_ref()
                .is_some_and(|e| e.is_one_episode() && e.is_unrelated())
        {
            return false;
        }
        let end = normalize_title(name);
        let names: Vec<String> = names.iter().map(|n| normalize_title(n)).collect();
        if !names.iter().any(|n| n.ends_with(&format!(" {end}"))) {
            return false;
        }
        let said = gate_title(title);
        let said: HashSet<&str> = said.split_whitespace().collect();
        let end = distinctive_words(&end);
        !names
            .iter()
            .flat_map(|n| distinctive_words(n))
            .any(|word| !end.contains(word) && said.contains(word))
    }

    pub fn anchors(&self) -> &SeriesAnchors {
        &self.anchors
    }
}

/// Extended aliases: synonyms + decomposed sub-phrases from compound titles.
/// Only used as a fallback when primary aliases don't find results.
pub fn collect_extended_aliases(detail: &AnimeDetail) -> Vec<String> {
    let primary = collect_aliases(detail);
    let related = related_anime_titles(detail);
    let mut extra = Vec::new();

    // AniList synonyms, except one that is a related entry's title.
    extra.extend(
        detail
            .synonyms
            .iter()
            .filter(|s| !related.contains(&normalize_title(s)))
            .cloned(),
    );

    // Segments of every title: releases often use the subtitle alone
    // ("Steel Ball Run"). Franchise names are left out (`franchise_names`).
    let franchise = normalized_franchise_names(detail);
    let all_titles: Vec<String> = primary.iter().chain(extra.iter()).cloned().collect();
    let segments = own_name_segments(&all_titles, &related, &franchise);
    extra.extend(segments);

    let primary_lower: HashSet<String> = primary.iter().map(|s| s.to_lowercase()).collect();
    dedupe_strings(extra)
        .into_iter()
        .filter(|s| !primary_lower.contains(&s.to_lowercase()))
        .collect()
}

/// Names of the show for the episode check of the extended pass
/// ([`GatePrecompute::build_with_anchors`]): the franchise's, and the pieces
/// [`collect_extended_aliases_for_single`] leaves out. No release is matched
/// by those, but a number after one is an episode's: the 06 of `Steel Ball
/// Run - JoJo's Bizarre Adventure 06`.
pub fn names_before_a_number(detail: &AnimeDetail) -> Vec<String> {
    [franchise_names(detail), collect_extended_aliases(detail)].concat()
}

/// Whether `synonym` is no name of a film, an OVA or a special that follows
/// a series: a single word, with no number and no marker (`movie`), that the
/// entry's titles don't have for their own. AniList lists the show's short
/// name there ("Gochiusa", "HxH"), and the titles of an OVA's episodes:
/// "Monster", of "Golden Kamuy 2nd Season OVA", is another show's name.
fn names_the_show_or_an_episode(detail: &AnimeDetail, synonym: &str) -> bool {
    let follows_a_series = || {
        earlier_entries(detail)
            .any(|rel| !media::EntryShape::of(&rel.format, rel.episodes).is_single())
    };
    if can_be_a_season(&detail.format, detail.episodes) || !follows_a_series() {
        return false;
    }
    let name = normalize_title(synonym);
    let is_marked = name.contains(|c: char| c.is_ascii_digit())
        || name.split_whitespace().any(is_season_marker_token);
    // A title in a script without spaces is one word, however long.
    let is_one_word =
        distinctive_words(&name).len() < 2 && (name.is_ascii() || name.chars().count() < 7);
    let says = |title: &str| {
        let title = normalize_title(title);
        distinctive_words(&name)
            .iter()
            .any(|word| title.split_whitespace().any(|said| said == *word))
    };
    let is_its_own = || {
        collect_aliases(detail).iter().any(|title| says(title))
            && !related_anime(detail)
                .flat_map(titles_of)
                .any(|title| says(title))
    };
    is_one_word && !is_marked && !is_its_own()
}

/// [`collect_extended_aliases`] for an automatic search for an episode,
/// without a synonym that is not the entry's name
/// ([`names_the_show_or_an_episode`]).
pub fn collect_extended_aliases_for_episode(detail: &AnimeDetail) -> Vec<String> {
    let mut aliases = collect_extended_aliases(detail);
    aliases.retain(|alias| !names_the_show_or_an_episode(detail, alias));
    aliases
}

/// [`collect_extended_aliases_for_episode`] for a film or a one-episode
/// entry (`SearchTarget::Single`), without the pieces of a title that name
/// less than the entry either ([`EntryPieces::names_the_entry`]).
///
/// An episode target can use such a piece, because the release has to carry
/// the episode's number too. One release has none to check, so the piece
/// alone would decide: "Dragon Ball Z" out of "Dragon Ball Z: The Real 4-D
/// at Super Tenkaichi Budokai" takes any Dragon Ball Z release.
pub fn collect_extended_aliases_for_single(detail: &AnimeDetail) -> Vec<String> {
    let synonyms: HashSet<String> = detail.synonyms.iter().map(|s| normalize_title(s)).collect();
    let pieces = EntryPieces::of(detail);
    collect_extended_aliases_for_episode(detail)
        .into_iter()
        .filter(|alias| {
            let alias = normalize_title(alias);
            synonyms.contains(&alias) || pieces.names_the_entry(&alias)
        })
        .collect()
}

/// An entry's titles beside its related entries', to tell a piece that is
/// the entry's own name from one it shares. Each title is its
/// [`title_parts`], normalized.
struct EntryPieces {
    own: Vec<Vec<String>>,
    related: Vec<Vec<String>>,
    /// Those of the entries this one follows from.
    earlier: Vec<Vec<String>>,
}

impl EntryPieces {
    fn of(detail: &AnimeDetail) -> Self {
        let related = related_anime_titles(detail);
        Self {
            own: collect_aliases(detail)
                .iter()
                .chain(&detail.synonyms)
                .filter(|title| !related.contains(&normalize_title(title)))
                .map(|title| normalized_parts(title))
                .collect(),
            related: related_anime(detail)
                .flat_map(titles_of)
                .map(|title| normalized_parts(title))
                .collect(),
            earlier: earlier_entries(detail)
                .flat_map(titles_of)
                .map(|title| normalized_parts(title))
                .collect(),
        }
    }

    /// Whether `piece` (normalized) says which entry it is. It does when one
    /// of the entry's titles ends on it, or goes on with generic words only:
    /// "Space Travelers" of "Space Travelers: The Animation", not "Conan vs.
    /// Kid" of "Conan vs. Kid - Shikkoku no Sniper", nor "Space Battleship
    /// Yamato" of "Space Battleship Yamato - Final Chapter". One of a
    /// numbered set does as well ("Sinners of the System Case 1").
    ///
    /// Not when an earlier entry has the piece in the same place, alone or
    /// with a number: "Crown Handler" of "Crown Handler - Chapter 5" is
    /// chapter 4's too, and "Sound! Euphonium", which a film's synonym ends
    /// on, is the show of "Sound! Euphonium 3". Nor when it has fewer than
    /// two words of its own: "The Beginning" of the Tiger & Bunny film is in
    /// "B: The Beginning".
    fn names_the_entry(&self, piece: &str) -> bool {
        if distinctive_words(piece).len() < 2 {
            return false;
        }
        let only_numbered = |more: &str| {
            more.split_whitespace().all(|word| {
                is_season_marker_token(word) || word.chars().all(|c| c.is_ascii_digit())
            })
        };
        let earlier_ends_on_it = || {
            self.earlier.iter().any(|parts| {
                parts
                    .last()
                    .and_then(|last| last.strip_prefix(piece))
                    .is_some_and(|more| {
                        more.is_empty() || more.starts_with(' ') && only_numbered(more)
                    })
            })
        };
        let earlier_goes_on_from_it = || {
            self.earlier.iter().flatten().any(|part| {
                part.strip_prefix(piece)
                    .is_some_and(|more| more.is_empty() || more.starts_with(' '))
            })
        };
        self.own.iter().any(|parts| {
            let Some(at) = parts.iter().position(|part| part == piece) else {
                return false;
            };
            let rest = &parts[at + 1..];
            if rest.is_empty() {
                return !earlier_ends_on_it();
            }
            // Words a related entry has too still say more than the piece:
            // the film cut from "Uma Musume: Pretty Derby - ROAD TO THE TOP"
            // ends on the same subtitle, and "Pretty Derby" is the show.
            rest.iter().all(|part| {
                part.split_whitespace().all(is_generic_title_token) || self.is_a_shared_label(part)
            }) && !earlier_goes_on_from_it()
        }) || self.is_one_of_a_numbered_set(piece)
    }

    /// Whether a related entry has `part`, a numbered label, under another
    /// number: "1st STAGE" beside "2nd & 3rd STAGE". Groups leave the first
    /// one's out.
    fn is_a_shared_label(&self, part: &str) -> bool {
        numbered_label(part).is_some_and(|(label, number)| {
            self.related
                .iter()
                .flatten()
                .filter_map(|other| numbered_label(other))
                .any(|(other, n)| other == label && n != number)
        })
    }

    /// Whether a related entry's title holds `piece` under another number.
    fn is_one_of_a_numbered_set(&self, piece: &str) -> bool {
        fn numbered(part: &str) -> Option<(&str, u32)> {
            let (name, number) = part.rsplit_once(' ')?;
            Some((name, number.parse().ok()?))
        }
        numbered(piece).is_some_and(|(name, number)| {
            self.related
                .iter()
                .flatten()
                .filter_map(|part| numbered(part))
                .any(|(other, n)| other == name && n != number)
        })
    }
}

/// The words of a normalized name that can tell it from another: not
/// generic (`the`, `no`, `movie`), a season or part marker (`season`, `2nd`,
/// `ii`), a number or a single letter.
pub(crate) fn distinctive_words(name: &str) -> HashSet<&str> {
    name.split_whitespace()
        .filter(|word| {
            word.chars().count() > 1
                && !is_generic_title_token(word)
                && !is_season_marker_token(word)
                && !word.chars().all(|c| c.is_ascii_digit())
        })
        .collect()
}

/// Whether the rest of a title (normalized) says anything a piece before it
/// does not. A number does ("Movie 2").
fn says_more(part: &str) -> bool {
    part.split_whitespace()
        .any(|word| !is_generic_title_token(word) && !is_season_marker_token(word))
}

/// The raw `title` from where it first says `name`.
fn from_name_on<'t>(title: &'t str, name: &str) -> Option<&'t str> {
    let name = format!("{} ", normalize_title(name));
    title
        .char_indices()
        .filter(|(at, c)| {
            c.is_alphanumeric() && !title[..*at].ends_with(|before: char| before.is_alphanumeric())
        })
        .map(|(at, _)| &title[at..])
        .find(|rest| format!("{} ", normalize_title(rest)).starts_with(&name))
}

/// A title part's words and its numbers apart: `stage` and `2nd 3rd` for
/// "2nd & 3rd STAGE". `None` with no number, or with only a marker beside
/// it ("Chapter 1").
fn numbered_label(part: &str) -> Option<(String, String)> {
    let (numbers, label): (Vec<&str>, Vec<&str>) = part
        .split_whitespace()
        .partition(|word| word.starts_with(|c: char| c.is_ascii_digit()));
    let label = label.join(" ");
    (!numbers.is_empty() && says_more(&label)).then(|| (label, numbers.join(" ")))
}

/// The entry's own names inside its compound primary titles (never the
/// synonyms), minus its franchise names: "Steel Ball Run" and "2nd & 3rd
/// STAGE" for "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE".
/// The caller decides which are distinctive enough to count.
pub fn entry_name_segments(detail: &AnimeDetail) -> Vec<String> {
    let related = related_anime_titles(detail);
    let franchise = normalized_franchise_names(detail);
    dedupe_strings(own_name_segments(
        &collect_aliases(detail),
        &related,
        &franchise,
    ))
}

/// [`entry_name_segments`] of a film or one-episode entry that say which
/// entry it is, for a caller that takes a release by one of them alone. It
/// has no episode number to check, so a name the show or another entry has
/// too says nothing: "Dragon Ball Z" of a special, "Conan vs. Kid" of "Conan
/// vs. Kid - Shikkoku no Sniper".
///
/// A set of films may have the name ("RE:cycle of the PENGUINDRUM", which
/// groups number on). It is the first one's then. With no related entry to
/// say whose the end of a title is, only the whole title counts.
pub fn entry_names_for_single(detail: &AnimeDetail) -> Vec<String> {
    let pieces = EntryPieces::of(detail);
    let unrelated = related_anime(detail).next().is_none();
    entry_name_segments(detail)
        .into_iter()
        .filter(|segment| {
            let piece = normalize_title(segment);
            let is_an_end = || {
                pieces
                    .own
                    .iter()
                    .any(|parts| parts.len() > 1 && parts.last() == Some(&piece))
            };
            pieces.names_the_entry(&piece) && !(unrelated && is_an_end())
                || names_a_set_from_here(detail, &piece)
        })
        .collect()
}

/// Whether `piece` (normalized) is the name of a set of films or one-episode
/// entries that `detail` is the first of: another one has it, no entry with
/// several episodes does, and none that comes before. Not when the set's name
/// goes on ("Ghost in the Shell" of "Ghost in the Shell: Stand Alone Complex
/// - The Laughing Man").
fn names_a_set_from_here(detail: &AnimeDetail, piece: &str) -> bool {
    let has_it = |rel: &RelatedEntry| {
        titles_of(rel)
            .into_iter()
            .flat_map(|title| normalized_parts(title))
            .any(|part| {
                part.strip_prefix(piece)
                    .is_some_and(|more| more.is_empty() || more.starts_with(' '))
            })
    };
    let is_single =
        |rel: &RelatedEntry| media::EntryShape::of(&rel.format, rel.episodes).is_single();
    // The part after the piece, and whether the title goes on after that.
    let next_part = |title: &String| {
        let parts = normalized_parts(title);
        let at = parts.iter().position(|part| part == piece)?;
        Some((parts.get(at + 1)?.clone(), parts.len() > at + 2))
    };
    let set_goes_on: Vec<String> = collect_aliases(detail)
        .iter()
        .filter_map(next_part)
        .filter_map(|(part, more)| more.then_some(part))
        .collect();
    related_anime(detail).any(has_it)
        && related_anime(detail)
            .filter(|rel| has_it(rel))
            .all(is_single)
        && !earlier_entries(detail).any(has_it)
        && !related_anime(detail)
            .flat_map(titles_of)
            .filter_map(next_part)
            .any(|(part, _)| set_goes_on.contains(&part))
}

/// A title's [`title_parts`], normalized.
pub(crate) fn normalized_parts(title: &str) -> Vec<String> {
    title_parts(title)
        .iter()
        .map(|part| normalize_title(part))
        .collect()
}

/// `franchise_names`, normalized: the form segments are compared in.
fn normalized_franchise_names(detail: &AnimeDetail) -> HashSet<String> {
    franchise_names(detail)
        .iter()
        .map(|h| normalize_title(h))
        .collect()
}

/// Every `split_title_segments` segment of `titles`, in order, that is
/// not one of the (normalized) `franchise` names.
fn own_name_segments(
    titles: &[String],
    related: &HashSet<String>,
    franchise: &HashSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for title in titles {
        for segment in split_title_segments(title, related) {
            if !franchise.contains(&normalize_title(&segment)) {
                out.push(segment);
            }
        }
    }
    out
}

/// The segments of this series' compound titles that name its franchise,
/// not the series: "JoJo no Kimyou na Bouken" in AniList's "JoJo no Kimyou
/// na Bouken: Steel Ball Run - 2nd & 3rd STAGE" and MAL's "Steel Ball Run:
/// JoJo no Kimyou na Bouken". Only an entry with a PREQUEL or parent
/// relation (AniList `PARENT`, MAL `PARENT_STORY`) has them; for the first
/// entry the shared name is its own short name ("Mushoku Tensei").
///
/// A release named by the franchise alone is the first entry's, numbered its
/// own way: as an alias the name matched the 2012 series' `01-03` for Steel
/// Ball Run's episode 1. It is used only where an absolute number picks
/// the entry out (the franchise pass).
///
/// The franchise segment is not always first (MAL puts the subtitle
/// first), so it is found by position-free rules:
/// 1. A segment that is, or starts, the first segment of a prequel's or
///    parent's compound title, or is one of their whole titles (the Mugen
///    Train movie's prequel is "Kimetsu no Yaiba"), names the franchise.
/// 2. The other segments of such a title are the entry's own names, never
///    returned.
/// 3. In any other compound title, the segments beside an entry name name
///    the franchise too. A title holding neither falls back to its first
///    segment when every word of it is in an earlier entry's titles: a word
///    they lack makes it the entry's own ("JUJUTSU KAISEN Season 3",
///    "Kizumonogatari II").
///
/// A segment that is one of the series' own full titles or synonyms is not
/// returned.
pub fn franchise_names(detail: &AnimeDetail) -> Vec<String> {
    let earlier_titles: Vec<&String> = earlier_entries(detail).flat_map(titles_of).collect();
    if earlier_titles.is_empty() {
        return Vec::new();
    }
    // The first segment of each earlier entry's compound titles. A title
    // with no delimiter counts only whole: it may start with the entry's own
    // name ("STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE").
    let earlier_heads: Vec<Vec<String>> = earlier_titles
        .iter()
        .map(|title| title_parts(title))
        .filter(|parts| parts.len() >= 2)
        .map(|parts| words(&parts[0]))
        .filter(|tokens| !tokens.is_empty())
        .collect();
    let earlier_whole: HashSet<String> = earlier_titles
        .iter()
        .map(|title| normalize_title(title))
        .filter(|title| !title.is_empty())
        .collect();
    let earlier_words: HashSet<String> = earlier_titles.iter().flat_map(|t| words(t)).collect();
    let names_an_earlier_entry = |segment: &str| {
        let tokens = words(segment);
        !tokens.is_empty()
            && (earlier_whole.contains(&normalize_title(segment))
                || earlier_heads
                    .iter()
                    .any(|head| head.len() >= tokens.len() && head[..tokens.len()] == tokens[..]))
    };

    let own: Vec<String> = collect_aliases(detail)
        .into_iter()
        .chain(detail.synonyms.iter().cloned())
        .collect();
    let own_full: HashSet<String> = own.iter().map(|t| normalize_title(t)).collect();
    let compound: Vec<Vec<String>> = own
        .iter()
        .map(|t| title_parts(t))
        .filter(|parts| parts.len() >= 2)
        .collect();
    let key = |segment: &str| normalize_title(segment);

    // Step 1 and 2.
    let mut franchise: HashSet<String> = HashSet::new();
    let mut entry: HashSet<String> = HashSet::new();
    for parts in &compound {
        let marked: Vec<bool> = parts.iter().map(|p| names_an_earlier_entry(p)).collect();
        if !marked.iter().any(|m| *m) {
            continue;
        }
        for (part, is_franchise) in parts.iter().zip(marked) {
            if is_franchise {
                franchise.insert(key(part));
            } else {
                entry.insert(key(part));
            }
        }
    }
    // A segment found both ways names the entry.
    franchise.retain(|f| !entry.contains(f));
    // Step 3.
    for parts in &compound {
        let keys: Vec<String> = parts.iter().map(|p| key(p)).collect();
        if keys.iter().any(|k| franchise.contains(k)) {
            continue;
        }
        if keys.iter().any(|k| entry.contains(k)) {
            franchise.extend(keys.into_iter().filter(|k| !entry.contains(k)));
        } else if !entry.contains(&keys[0])
            && words(&parts[0])
                .iter()
                .all(|word| earlier_words.contains(word))
        {
            franchise.insert(keys[0].clone());
        }
    }

    let mut out = Vec::new();
    for parts in &compound {
        for part in parts {
            let k = key(part);
            if k.is_empty()
                || !franchise.contains(&k)
                || own_full.contains(&k)
                || part.len() < 5
                || part.split_whitespace().count() < 2
            {
                continue;
            }
            out.push(part.clone());
        }
    }
    dedupe_strings(out)
}

/// A title's normalized words.
fn words(text: &str) -> Vec<String> {
    normalize_title(text)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// A compound title split at its delimiters: en and em dashes, a colon
/// followed by a space ("Re:Zero" stays whole), and a spaced hyphen.
fn title_parts(title: &str) -> Vec<String> {
    title
        .replace(['–', '—'], "|")
        .replace(": ", "|")
        .replace(" - ", "|")
        .split('|')
        .map(|p| p.trim().to_string())
        .collect()
}

/// Every related anime entry.
fn related_anime(detail: &AnimeDetail) -> impl Iterator<Item = &RelatedEntry> {
    detail
        .relations
        .iter()
        .filter(|rel| rel.media_type.eq_ignore_ascii_case("ANIME"))
}

/// The entries this one follows from: its prequels and parents (AniList
/// `PARENT`, MAL `PARENT_STORY`).
fn earlier_entries(detail: &AnimeDetail) -> impl Iterator<Item = &RelatedEntry> {
    related_anime(detail).filter(|rel| {
        ["PREQUEL", "PARENT", "PARENT_STORY"]
            .iter()
            .any(|t| rel.relation_type.eq_ignore_ascii_case(t))
    })
}

fn titles_of(rel: &RelatedEntry) -> [&String; 3] {
    [&rel.title_romaji, &rel.title_english, &rel.title_native]
}

/// Every related anime entry's titles, normalized.
fn related_anime_titles(detail: &AnimeDetail) -> HashSet<String> {
    related_anime(detail)
        .flat_map(titles_of)
        .map(|title| normalize_title(title))
        .filter(|title| !title.is_empty())
        .collect()
}

/// The useful segments of a compound title, as search queries and gate
/// aliases.
///
/// The longest run of leading segments that spells a related entry's title
/// is skipped, as is any later segment that is one: "Sousou no Frieren: ●●
/// no Mahou" is the minis of "Sousou no Frieren", and that head grabbed the
/// parent's BD batch for them. A head no related entry is titled
/// ("Mushoku Tensei") stays.
///
/// A segment needs two tokens: a one-word subtitle substring-matches any
/// release containing the word, and an over-generic alias is a wrong grab.
fn split_title_segments(title: &str, related_titles: &HashSet<String>) -> Vec<String> {
    let parts = title_parts(title);
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    let related_head = (1..parts.len())
        .rev()
        .find(|&k| related_titles.contains(&normalize_title(&parts[..k].join(" "))))
        .unwrap_or(0);

    let mut segments = Vec::new();
    for &trimmed in &parts[related_head..] {
        if trimmed.len() < 5 {
            continue;
        }
        if trimmed.eq_ignore_ascii_case(title.trim()) {
            continue;
        }
        if related_titles.contains(&normalize_title(trimmed)) {
            continue;
        }
        if trimmed.split_whitespace().count() < 2 {
            continue;
        }
        // Skip pure numbering like "Part 7", "Season 2", "2nd Season".
        let lower = trimmed.to_lowercase();
        if lower.starts_with("part ") && lower.len() < 10 {
            continue;
        }
        if lower.starts_with("season ") && lower.len() < 12 {
            continue;
        }
        if lower.ends_with(" season") && lower.len() < 14 {
            continue;
        }
        segments.push(trimmed.to_string());
    }
    segments
}

pub fn dedupe_strings(values: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Which alias tokens size the tolerance in `passes_content_surplus_check`.
#[derive(Clone, Copy)]
enum SurplusBudget {
    /// Every alias content token: a verbatim match, the whole alias present.
    FullAlias,
    /// Distinctive tokens only: a fuzzy match, so generic words can't widen
    /// the budget.
    Distinctive,
}

/// A release title as the alias scan reads it.
pub(super) struct TitleWords {
    normalized: String,
    all: HashSet<String>,
    /// The words of the show's name alone (`release_title`'s
    /// `series_title`).
    name: HashSet<String>,
    /// The names the title gives the show, normalized: more than one when
    /// it writes `Name / Other Name`.
    names: Vec<String>,
    year: Option<String>,
}

impl TitleWords {
    pub(super) fn of(title: &str, release: &ParsedTitle) -> Self {
        let normalized = gate_title(title);
        Self {
            all: token_set(&normalized),
            normalized,
            name: release
                .series_title
                .as_deref()
                .map(|name| token_set(&normalize_title(name)))
                .unwrap_or_default(),
            names: release
                .name_zones()
                .names
                .iter()
                .map(|name| normalize_title(name))
                .collect(),
            year: release.year.map(|year| year.to_string()),
        }
    }

    /// Whether the title holds the name as whole words.
    fn say(&self, name: &str) -> bool {
        let name = normalize_title(name);
        !name.is_empty() && format!(" {} ", self.normalized).contains(&format!(" {name} "))
    }

    /// Whether every name of the title that has the alias opens with a number
    /// right before it, which the alias doesn't have: `91 Days` is not DAYS.
    fn numbers_it_first(&self, alias: &str) -> bool {
        let mut first = self.names.iter().filter_map(|name| {
            let ahead = &name[..name.find(alias)?];
            let numbers = ahead.ends_with(' ')
                && ahead.split_whitespace().all(|word| {
                    word.bytes().all(|b| b.is_ascii_digit()) && self.year.as_deref() != Some(word)
                });
            Some(numbers)
        });
        first.next() == Some(true) && first.all(|numbers| numbers)
    }

    /// The words that can make the release another show's: those of the
    /// show's name. What follows it outside brackets is no name
    /// (`Show S01E05 1080p CR WEB-DL AAC2.0 H.264-GROUP`).
    ///
    /// The whole title when the name doesn't hold all of the alias that the
    /// title does: it stands in an episode's title, or the name was read
    /// short (`Cyborg` of `Cyborg 009: The Cyborg Soldier`). When the name
    /// holds a number the alias lacks, the year aside: `91 Days` is not
    /// DAYS, and the count below leaves numbers out. And when a word before
    /// the alias is one that [`names_more_than_the_series`] doesn't count, or
    /// that the name leaves out: `The Bubble` is not Bubble, and nothing
    /// after this check would say so.
    fn weighed_against(&self, alias: &str, alias_tokens: &HashSet<String>) -> &HashSet<String> {
        let mut said = self.all.intersection(alias_tokens).peekable();
        let names_it = said.peek().is_some() && said.all(|t| self.name.contains(t));
        let other_number = self
            .name
            .difference(alias_tokens)
            .any(|t| t.chars().all(|c| c.is_ascii_digit()) && self.year.as_ref() != Some(t));
        let ahead = self
            .normalized
            .split_once(alias)
            .map_or("", |(ahead, _)| ahead);
        let counted = content_tokens(ahead);
        let other_start = ahead
            .split_whitespace()
            .any(|word| !counted.contains(word) || !self.name.contains(word));
        if names_it && !other_number && !other_start {
            &self.name
        } else {
            &self.all
        }
    }
}

/// Protects short-named series ("Nichijou", "Bocchi") from substring false
/// positives: a one-token alias matches any release containing the word,
/// and unrelated shows share it ("nichijou" is "everyday"). `identify` only
/// judges relatives, so it can't catch these.
///
/// False when the release's content tokens (numbers 1 to 9999 aside)
/// exceed the alias's by more than a tolerance that shrinks with the alias:
/// tight for one or two tokens, unlimited from three.
fn passes_content_surplus_check(
    title_tokens: &HashSet<String>,
    alias_tokens: &HashSet<String>,
    budget: SurplusBudget,
) -> bool {
    let is_metadata_number = |t: &str| -> bool {
        // Episode and year numbers only. Narrow on purpose: the "0" of
        // "Jujutsu Kaisen 0" stays a content token, and stray codec tokens
        // count as surplus for the tolerance to absorb.
        match t.parse::<i32>() {
            Ok(n) => (1..=9999).contains(&n),
            Err(_) => false,
        }
    };
    let title_content: HashSet<&String> = title_tokens
        .iter()
        .filter(|t| !is_metadata_number(t))
        .collect();
    let alias_content: HashSet<&String> = alias_tokens
        .iter()
        .filter(|t| !is_metadata_number(t))
        .collect();

    if alias_content.is_empty() {
        // A pure-numeric alias: leave it to the other checks.
        return true;
    }

    let surplus = title_content.difference(&alias_content).count();

    // 1 alias token: 1 surplus ("Nichijou" plus a season tag passes, "Otonari
    // no Nichijou" fails). 2 tokens: 3 surplus (a season subtitle). 3 or
    // more: unlimited, the 0.6 ratio carries the load.
    let budget_tokens = match budget {
        SurplusBudget::FullAlias => alias_content.len(),
        SurplusBudget::Distinctive => {
            let distinctive = alias_content
                .iter()
                .filter(|t| !is_generic_title_token(t))
                .count();
            if distinctive == 0 {
                alias_content.len()
            } else {
                distinctive
            }
        }
    };
    let tolerance = match budget_tokens {
        1 => 1,
        2 => 3,
        _ => usize::MAX,
    };
    surplus <= tolerance
}

/// How strict the alias scan is: strict for the automatic paths, relaxed
/// for the interactive lists, where a person picks.
#[derive(Clone, Copy)]
pub(super) struct AliasPolicy {
    pub fuzzy_threshold: f32,
    pub surplus_check: bool,
}

pub(super) const STRICT_ALIAS_POLICY: AliasPolicy = AliasPolicy {
    fuzzy_threshold: 0.6,
    surplus_check: true,
};

pub(super) const RELAXED_ALIAS_POLICY: AliasPolicy = AliasPolicy {
    fuzzy_threshold: 0.5,
    surplus_check: false,
};

/// The best alias match. A verbatim hit returns at once; otherwise the
/// highest fuzzy ratio wins, ties keeping the earlier alias (the AniList
/// titles precede the sequel variants).
///
/// Under the strict policy a verbatim hit must pass the surplus check too,
/// and one that fails does not fall through to fuzzy. The fuzzy path scores
/// and budgets distinctive tokens only: `Risa THE ANIMATION` is a one-word
/// alias, so "The Animation" alone doesn't match and "Risa" can't carry a
/// whole other title around it.
pub(super) fn best_alias_match<'a>(
    title: &TitleWords,
    aliases: impl IntoIterator<Item = &'a String>,
    policy: AliasPolicy,
) -> Option<AliasMatch> {
    let mut best: Option<AliasMatch> = None;
    for alias in aliases {
        let normalized_alias = normalize_title(alias);
        // An empty alias is a substring of every title.
        if normalized_alias.is_empty() {
            continue;
        }
        let alias_tokens = token_set(&normalized_alias);
        if holds_name(&title.normalized, &normalized_alias) {
            if !policy.surplus_check
                || !title.numbers_it_first(&normalized_alias)
                    && passes_content_surplus_check(
                        title.weighed_against(&normalized_alias, &alias_tokens),
                        &alias_tokens,
                        SurplusBudget::FullAlias,
                    )
            {
                return Some(AliasMatch {
                    kind: MatchKind::Verbatim,
                    alias: alias.clone(),
                    ratio: 1.0,
                });
            }
            continue;
        }
        let ratio = distinctive_overlap_ratio(&title.all, &alias_tokens);
        if ratio < policy.fuzzy_threshold {
            continue;
        }
        if policy.surplus_check
            && !passes_content_surplus_check(
                title.weighed_against(&normalized_alias, &alias_tokens),
                &alias_tokens,
                SurplusBudget::Distinctive,
            )
        {
            continue;
        }
        if best.as_ref().is_none_or(|b| ratio > b.ratio) {
            best = Some(AliasMatch {
                kind: MatchKind::Fuzzy,
                alias: alias.clone(),
                ratio,
            });
        }
    }
    best
}

/// Whether `title` has `name` in it, both normalized, without cutting a word
/// in two: "bocchi the rock re" is not in "bocchi the rock recap part 2".
///
/// Only a cut between two letters or two digits counts (`show 4` is not in
/// `show 40`), zeros before a number aside (`3 falling down` is in `03 falling
/// down`). The variant `show s03` ends inside the tag of `show s03e06`,
/// `show ova` before the number of `show ova1`, and kanji and kana have no
/// word breaks. A tag glued to the name (`erasedv2`, `shows01e05`) is no part
/// of its last word.
pub(super) fn holds_name(title: &str, name: &str) -> bool {
    let ends_in_letter = |text: &str| text.ends_with(|c: char| c.is_ascii_alphabetic());
    let in_a_number = |before: &str, after: &str| {
        before.ends_with(|c: char| c.is_ascii_digit())
            && after.starts_with(|c: char| c.is_ascii_digit())
    };
    let word_goes_on = |rest: &str| {
        let letters = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        let tag = letters <= 2 && rest[letters..].starts_with(|c: char| c.is_ascii_digit());
        letters > 0 && !tag
    };
    title.match_indices(name).any(|(start, _)| {
        let (before, rest) = (&title[..start], &title[start + name.len()..]);
        let cut_at_start = in_a_number(before.trim_end_matches('0'), name)
            || ends_in_letter(before) && name.starts_with(|c: char| c.is_ascii_alphabetic());
        let cut_at_end = in_a_number(name, rest) || ends_in_letter(name) && word_goes_on(rest);
        !cut_at_start && !cut_at_end
    })
}

/// Whether the release names something beyond the series: its series title
/// (`release_title`'s `series_title`), minus every word of the given names
/// and the structural and noise tokens, has a word left.
/// "Dr. Stone New World - 02" holds "Dr. STONE" verbatim and is season three,
/// and "Mob Psycho 100 II" is season two. The automatic paths skip such a
/// match and report it.
///
/// Exempt: `Title - Episode Title - 05`, whose series title runs into the
/// episode title. When the first dash segment names the series and nothing
/// else, a later segment counts only if a leftover word reads like a season
/// or part marker ("Yuukaku-hen", "Part 2", "II"), as a sequel's subtitle in
/// that position does.
pub fn names_more_than_the_series(title: &str, aliases: &[String]) -> bool {
    let Some(claimed) = crate::services::library_link::extract_anime_title(title) else {
        return false;
    };
    let mut known: HashSet<String> = HashSet::new();
    for alias in aliases {
        known.extend(name_words(alias));
    }
    series_title_names_more(&claimed, &known)
}

/// Every word of a series' name, for [`series_title_names_more`]'s
/// `known`: one-letter words too, which `token_set` drops.
pub fn name_words(name: &str) -> impl Iterator<Item = String> {
    normalize_title(name)
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
}

/// [`names_more_than_the_series`] from the release's series title
/// (`claimed`) and the series' [`name_words`] (`known`).
///
/// A lone letter ending the name after one of the series' words is a word
/// left over: "Toaru Kagaku no Railgun T" is not "Toaru Kagaku no Railgun".
/// Any other one-letter word is none (an article, a possessive's `s`, the `x`
/// in "Spy x Family").
///
/// A title written twice (`葬送的芙莉蓮 / Sousou no Frieren - 05`, the ` / `
/// `release_title` puts between alternates) is judged a side at a time. One
/// side being the series is enough when the others leave no Latin word over
/// (a name in another script is the same show); a Latin word left over on any
/// side still names more (`Show / Show II`).
pub fn series_title_names_more(claimed: &str, known: &HashSet<String>) -> bool {
    if !one_name_names_more(claimed, known) {
        return false;
    }
    let sides: Vec<&str> = claimed
        .split(" / ")
        .map(str::trim)
        .filter(|side| !side.is_empty())
        .collect();
    if sides.len() < 2 {
        return true;
    }
    let more: Vec<bool> = sides
        .iter()
        .map(|side| one_name_names_more(side, known))
        .collect();
    if more.iter().all(|more| *more) {
        return true;
    }
    sides
        .iter()
        .zip(&more)
        .any(|(side, more)| *more && latin_names_more(side, known))
}

/// [`one_name_names_more`] by the Latin words alone: a name in another
/// script is the same show.
fn latin_names_more(claimed: &str, known: &HashSet<String>) -> bool {
    let latin: String = claimed
        .chars()
        .map(|c| if c.is_ascii() { c } else { ' ' })
        .collect();
    one_name_names_more(&latin, known)
}

/// [`series_title_names_more`] for one name: the whole series title, or
/// one side of a title written twice.
fn one_name_names_more(claimed: &str, known: &HashSet<String>) -> bool {
    let leftover = |text: &str| -> Vec<String> {
        let normalized = normalize_title(text);
        let mut words = content_tokens(&normalized);
        // Noise in a file name. The one `normalize_title` keeps is the name's.
        if normalized.split_whitespace().any(|word| word == "dual") {
            words.insert("dual".to_string());
        }
        if says_sd(&normalized, known) {
            words.insert("sd".to_string());
        }
        words.retain(|t| !known.contains(t));
        words.into_iter().collect()
    };
    let segments: Vec<&str> = claimed
        .split(" - ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    // The name before any ` - ` ends in a lone letter the series lacks.
    let name_ends_in_a_letter = segments.first().is_some_and(|name| {
        let normalized = normalize_title(name);
        let words: Vec<&str> = normalized.split_whitespace().collect();
        matches!(*before_tag(&words), [.., before, last]
            if last.len() == 1
                && last.chars().all(|c| c.is_ascii_alphabetic())
                && !known.contains(last)
                && known.contains(before))
    });
    if segments.len() >= 2
        && !name_ends_in_a_letter
        && leftover(segments[0]).is_empty()
        && !crate::services::misgrab::verdict::content_tokens(&normalize_title(segments[0]))
            .is_empty()
    {
        // Raw tokens: the marker words are the generic ones
        // `content_tokens` strips.
        return segments[1..].iter().any(|seg| {
            token_set(&normalize_title(seg))
                .iter()
                .any(|t| !known.contains(t) && is_season_marker_token(t))
        });
    }
    name_ends_in_a_letter || !leftover(claimed).is_empty()
}

/// Whether a normalized name says `SD` as a word of its own: the chibi
/// spin-off `Naruto SD - 01`, which no relation of Naruto's leads to.
/// `content_tokens` leaves the word out as a definition. Groups write that
/// one in brackets or after the episode, so inside a name it is one only
/// behind a number the series' names don't have (`One Piece 403 SD`) or a
/// season (`Second Season SD`).
fn says_sd(name: &str, known: &HashSet<String>) -> bool {
    let words: Vec<&str> = name.split_whitespace().collect();
    let number = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit());
    let is_definition = |before: &str| {
        number(before) && !known.contains(before)
            || before == "season"
            || before.strip_prefix('s').is_some_and(number)
    };
    words.iter().enumerate().any(|(at, word)| {
        *word == "sd"
            && !at
                .checked_sub(1)
                .is_some_and(|before| is_definition(words[before]))
    })
}

/// Whether the release's show name runs on after a ` - ` to words of which
/// none is in `names`: `Code Geass - Akito the Exiled` for the first season,
/// `Mobile Suit Gundam - The Witch from Mercury` for any other Gundam.
///
/// [`names_more_than_the_series`] reads such a tail as an episode title,
/// which holds only when the words before it are the series' own title. For a
/// match on a looser name (a synonym, a segment of a title, the franchise's
/// name) the tail names a spin-off or another entry, and `identify` can't be
/// relied on to say so: the relations often lack a spin-off, and a film
/// numbered as an episode fits no one-episode entry. A tail with a word of
/// the series is its own subtitle (`Seisen Cerberus - Ryuukoku no Fatalite`).
pub(super) fn tail_names_something_else(title: &str, names: &[String]) -> bool {
    let Some(claimed) = crate::services::library_link::extract_anime_title(title) else {
        return false;
    };
    // Each side of a title written twice has a tail of its own.
    let tail: HashSet<String> = claimed
        .split(" / ")
        .flat_map(|side| side.split(" - ").skip(1))
        .flat_map(|segment| {
            crate::services::misgrab::verdict::content_tokens(&normalize_title(segment))
        })
        .collect();
    !tail.is_empty()
        && !names
            .iter()
            .flat_map(|name| name_words(name))
            .any(|word| tail.contains(&word))
}

/// A name's words without the season tag or volume it ends in (`Railgun T
/// S01`, `Railgun T Vol 8`), nor the numbers before that (`Railgun T 24
/// S01`).
fn before_tag<'a, 'b>(words: &'a [&'b str]) -> &'a [&'b str] {
    let number = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit());
    let mut name = words;
    loop {
        name = match name {
            [rest @ .., tag] if tag.strip_prefix('s').is_some_and(number) => rest,
            [rest @ .., "season" | "vol", n] if number(n) => rest,
            [rest @ .., n] if name.len() < words.len() && number(n) => rest,
            _ => return name,
        };
    }
}

/// Words that mark a season, part or arc after a series title: what tells a
/// sequel's subtitle from an episode title in `Title - X - 05`.
pub(crate) fn is_season_marker_token(token: &str) -> bool {
    if matches!(
        token,
        "season"
            | "seasons"
            | "part"
            | "cour"
            | "arc"
            | "hen"
            | "chapter"
            | "saga"
            | "final"
            | "movie"
            | "film"
            | "ova"
            | "oad"
            | "ona"
            | "special"
            | "specials"
            | "ii"
            | "iii"
            | "iv"
            | "v"
            | "vi"
            | "vii"
            | "viii"
            | "ix"
            | "x"
    ) {
        return true;
    }
    // 2nd, 3rd, 10th
    let digits = token.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
        && matches!(&token[digits.len()..], "st" | "nd" | "rd" | "th")
}

static RE_BRACKETED_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\[(](season |s)0*([2-9]|[1-9]\d)[\])]").expect("RE_BRACKETED_SEASON compiles")
});

/// A release title as the gates match aliases against it: `normalize_title`,
/// or for a title that is all bracket groups
/// (`[Nekomoe kissaten][Sousou no Frieren][05][1080p][JPSC].mp4`, which
/// normalizes to nothing) the show's name as `release_title` reads it, as
/// RSS does.
///
/// A later season in brackets of its own stays, unless the title says a season
/// outside them too: `Show (Season 2)` is `Show S2`, which every season's
/// names have ([`sequel_variant_aliases`]) but for a base that isn't
/// distinctive.
pub(super) fn gate_title(title: &str) -> String {
    let normalized = normalize_title(title);
    if !normalized.is_empty() {
        let says_a_season = normalized.split(' ').any(|word| {
            word == "season"
                || word
                    .strip_prefix('s')
                    .is_some_and(|n| n.parse::<u32>().is_ok())
        });
        if says_a_season {
            return normalized;
        }
        let Some(season) = RE_BRACKETED_SEASON.find(title) else {
            return normalized;
        };
        let said = if is_distinctive_base(&title[..season.start()]) {
            " S$2 "
        } else {
            " $1$2 "
        };
        return normalize_title(&RE_BRACKETED_SEASON.replace(title, said));
    }
    release_title::parse(title)
        .series_title
        .as_deref()
        .map(normalize_title)
        .unwrap_or_default()
}

/// What the auto-search title gate made of one release.
#[derive(Debug, Clone, PartialEq)]
pub enum MatchOutcome {
    /// The release is this series' (or this episode's). The note is the
    /// identify verdict when the gate ran with a franchise.
    Matched(AliasMatch, Option<IdentityNote>),
    /// The release names the series but another entry of its franchise
    /// fits it better.
    Rival(AliasMatch, identify::Rival),
    /// The release holds the episode, and one of the series' names (this
    /// one) among more words than a name that short allows.
    NamesMore(String),
    /// Not this series, season or episode.
    NoMatch,
}

/// Whether the title names another entry in what [`TitleWords::name`]
/// leaves out: `series_title` ends at a bare number, a bracket and the
/// metadata, and a name can go on past each. `season_allowed`: whether a
/// title's season can be the wanted one.
fn says_more_than_the_name(
    release: &ParsedTitle,
    aliases: &[String],
    gate: &GatePrecompute,
    target: &SearchTarget,
    season_allowed: impl Fn(&ParsedTitle) -> bool,
) -> bool {
    let known: HashSet<String> = aliases.iter().flat_map(|a| name_words(a)).collect();
    let single = matches!(target, SearchTarget::Single);
    let reading = |title: &ParsedTitle| title.for_series(&gate.anchors);
    // A pack tagged with another season, a sequel's number (`Show 2 1080p`)
    // or the rest of its name (`Show (2013) Other Show S01`). An episode's
    // number can stand there too, but not when a pack or a film is wanted.
    let another = |title: &ParsedTitle| {
        !season_allowed(title)
            || match title.beside_name {
                Some(BesideName::Number(number)) => {
                    !known.contains(&number.to_string())
                        && (single || reading(title).via != ReadingSource::AfterName)
                }
                Some(BesideName::Words) => true,
                None => false,
            }
    };
    another(release)
        // `Show - 2 1080p`: one number is no pack, and a film has none.
        || single && reading(release).episodes.len() == 1
        // `Show S01 1080p | Other Show`.
        || release.alternates.iter().any(|side| {
            let side = release_title::parse(side);
            another(&side)
                || side
                    .series_title
                    .is_some_and(|name| latin_names_more(&name, &known))
        })
}

/// The auto-search title gate. With a franchise attached
/// ([`GatePrecompute::with_franchise`]), `identify` judges the release
/// against the series' relatives after the season and episode checks pass.
pub fn classify_match_detailed(
    title: &str,
    aliases: &[String],
    gate: &GatePrecompute,
    target: &SearchTarget,
    expected_season: i32,
    allow_batch_episode: bool,
    numbering: impl Into<Numbering>,
) -> MatchOutcome {
    let numbering = numbering.into();
    let release = release_title::parse(title);
    let mut words = TitleWords::of(title, &release);
    let season_allowed =
        |title: &ParsedTitle| numbering.season_allowed(title, expected_season, &gate.anchors);
    // `Show 1080p Movies`: a pack, and not of the series.
    let films = matches!(target, SearchTarget::Single) && release.only_films;
    // The checks below know a sequel by its relation, and AniList relates
    // some to nothing (Cyberpunk: Edgerunners 2).
    if films || says_more_than_the_name(&release, aliases, gate, target, season_allowed) {
        words.name.clear();
    }
    // `Show - 02`, a name made up for the second season, is also how the
    // show's own second episode is written.
    let is_an_episode_of_the_show = |alias: &String| match target {
        SearchTarget::Episode(n) => {
            alias.ends_with(&format!(" - {n:02}"))
                && release.season_hint() != Some(*n)
                && !(gate.franchise.as_ref())
                    .is_some_and(|f| identify::began_alone_in_its_year(f, &release))
        }
        SearchTarget::Single => false,
    };
    let mut names = aliases
        .iter()
        .filter(|alias| !is_an_episode_of_the_show(alias));
    let alias_match = match best_alias_match(&words, names.clone(), STRICT_ALIAS_POLICY) {
        Some(found) => Ok(found),
        // Told apart from no match only once the episode fits.
        None => match names.find(|alias| words.say(alias)) {
            Some(alias) => Err(alias.clone()),
            None => return MatchOutcome::NoMatch,
        },
    };

    if let SearchTarget::Episode(target_ep) = target {
        // An explicit other season is refused. A split part also answers to
        // the TVDB season its offset counts in (`S06E07` for Steel Ball Run
        // 2nd - 3rd STAGE).
        if !season_allowed(&release) {
            return MatchOutcome::NoMatch;
        }

        let parsed = release.for_series(&gate.anchors).episodes;
        if parsed.is_empty() || gate.is_a_special_beside(&release) {
            return MatchOutcome::NoMatch;
        }
        // Three or more numbers is a pack, allowed only when asked for (the
        // upgrade search, where a BD pack is the only better source).
        if !allow_batch_episode && parsed.len() > 2 {
            return MatchOutcome::NoMatch;
        }
        // The numbering decides relative, absolute or either (`episode_match`).
        // A pack's run may reach back into an earlier part, since its files
        // import one at a time (`pack_episode_match`). Two numbers (`- 01-02`)
        // may be one file, which the import refuses.
        let Some(reading) = numbering.for_release(&release, &parsed) else {
            return MatchOutcome::NoMatch;
        };
        let matched = if parsed.len() > 2 && release.is_batch() {
            pack_episode_match(&parsed, *target_ep, reading)
        } else {
            episode_match(&parsed, *target_ep, reading)
        };
        if !matched {
            return MatchOutcome::NoMatch;
        }
    } else {
        // A film or one-episode entry: its PV, trailer or creditless ending
        // names the entry and is not it. (An episode target reads no episode
        // from them.)
        if release.extra || release.half_episode {
            return MatchOutcome::NoMatch;
        }
        // Season numbers are left to `identify` here. It compares names, and
        // a note that only says "sequel" is in none.
        if release.is_sequel_to(expected_season, &gate.anchors) {
            return MatchOutcome::NoMatch;
        }
    }

    let alias_match = match alias_match {
        Ok(found) => found,
        Err(alias) => return MatchOutcome::NamesMore(alias),
    };
    let Some(franchise) = &gate.franchise else {
        return MatchOutcome::Matched(alias_match, None);
    };
    match identify::identify_parsed(franchise, &release) {
        identify::Verdict::Rival(rival) => MatchOutcome::Rival(alias_match, rival),
        verdict => MatchOutcome::Matched(alias_match, Some(IdentityNote::from_verdict(&verdict))),
    }
}

/// [`classify_match_detailed`] for a test that needs only the match.
#[cfg(test)]
pub(super) fn classify_match(
    title: &str,
    aliases: &[String],
    gate: &GatePrecompute,
    target: &SearchTarget,
    expected_season: i32,
    allow_batch_episode: bool,
    numbering: impl Into<Numbering>,
) -> Option<AliasMatch> {
    match classify_match_detailed(
        title,
        aliases,
        gate,
        target,
        expected_season,
        allow_batch_episode,
        numbering,
    ) {
        MatchOutcome::Matched(m, _) => Some(m),
        MatchOutcome::Rival(..) | MatchOutcome::NamesMore(_) | MatchOutcome::NoMatch => None,
    }
}

/// Boolean form of [`classify_match`].
#[cfg(test)]
pub(super) fn matches_target(
    title: &str,
    aliases: &[String],
    gate: &GatePrecompute,
    target: &SearchTarget,
    expected_season: i32,
    allow_batch_episode: bool,
    numbering: impl Into<Numbering>,
) -> bool {
    classify_match(
        title,
        aliases,
        gate,
        target,
        expected_season,
        allow_batch_episode,
        numbering,
    )
    .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_more_than_the_series_catches_sequel_subtitles_and_roman_seasons() {
        let dr_stone = vec!["Dr. STONE".to_string()];
        assert!(names_more_than_the_series(
            "[Group]Dr. Stone New World - 02 [1080p] [CR].mkv",
            &dr_stone
        ));
        assert!(names_more_than_the_series(
            "[Group] Dr. Stone: Stone Wars - 02 [1080p]",
            &dr_stone
        ));
        assert!(!names_more_than_the_series(
            "[Group] Dr. Stone - 02 (1080p) [ABCD1234].mkv",
            &dr_stone
        ));
        assert!(!names_more_than_the_series(
            "Dr.Stone.S01E02.1080p.WEB.x264-GROUP",
            &dr_stone
        ));
        let mob = vec!["Mob Psycho 100".to_string()];
        assert!(names_more_than_the_series(
            "[Group] Mob Psycho 100 II - 01 [1080p]",
            &mob
        ));
        let mob_ii = vec!["Mob Psycho 100 II".to_string()];
        assert!(!names_more_than_the_series(
            "[Group] Mob Psycho 100 II - 01 [1080p]",
            &mob_ii
        ));
        // A second alias covers the extra words.
        let kny = vec![
            "Kimetsu no Yaiba".to_string(),
            "Demon Slayer: Kimetsu no Yaiba".to_string(),
        ];
        assert!(!names_more_than_the_series(
            "[Group] Kimetsu no Yaiba (Demon Slayer) - 02 [1080p]",
            &kny
        ));
        // An alternate title the user added counts the same way.
        let with_alt = vec!["Dr. STONE".to_string(), "Dr. Stone New World".to_string()];
        assert!(!names_more_than_the_series(
            "[Group]Dr. Stone New World - 02 [1080p] [CR].mkv",
            &with_alt
        ));
    }

    #[test]
    fn names_more_than_the_series_counts_a_lone_letter_that_ends_the_name() {
        // `Railgun T` is `Railgun` and one letter more.
        let railgun = vec![
            "Toaru Kagaku no Railgun".to_string(),
            "A Certain Scientific Railgun".to_string(),
        ];
        for title in [
            "[Group] Toaru Kagaku no Railgun T - S01E05 [1080p]",
            "[Group] Toaru Kagaku no Railgun S - S01E05 [1080p]",
            "A Certain Scientific Railgun T S01E05 1080p FUNI WEB-DL AAC2.0 H.264-KS",
            "[Group] Toaru Kagaku no Railgun T - S01 [BD 1080p] (Batch)",
            // Prowlarr's Nyaa and AnimeBytes write the tag after the name.
            "[UQW] Toaru Kagaku no Railgun T S01 [BDRip 1080p AVC-YUV420P10 FLAC]",
            "[D3] A Certain Scientific Railgun T S01  - MMR V (BD RMX 1080p FLAC)",
            "[EA]Toaru_Kagaku_no_Railgun_T_01-25_End_ S01 [1920x1080][Hi10p]",
            "[EA]Toaru_Kagaku_no_Railgun_T_24_ S01 [1920x1080][Hi10p][373BAEBF].mkv",
            "[Misaka-Fans] Toaru Kagaku no Railgun T Vol.8 BDRip S01 [x265 Ma10p FLAC AAC]",
            "[Group] Toaru Kagaku no Railgun T Season 1 [BD 1080p]",
            "[Group] Toaru Kagaku no Railgun T Vol.8 S01 [BD 1080p]",
            "[Nep_Blanc] A Certain Scientific Railgun S - Toaru Kagaku no Railgun S [1080p] [x265] [10Bit] [Dual Audio] [Subbed]",
        ] {
            assert!(names_more_than_the_series(title, &railgun), "{title}");
        }
        for title in [
            "[Group] Toaru Kagaku no Railgun - S01E05 [1080p]",
            "[Group] Toaru Kagaku no Railgun - 05 [1080p].mkv",
            "[Nep_Blanc] A Certain Scientific Railgun S01  - Toaru Kagaku no Railgun [1080p] [x265] [10Bit] [Dual Audio] [Subbed] V2",
            "[WZF]Toaru_Kagaku_no_Railgun_-_01~24 S01 [HD][X264-AAC][848x480][Sub_Esp][MP4]",
            // An episode title, whatever it starts or ends with.
            "[Group] Toaru Kagaku no Railgun - Level 5 A - 05 [1080p]",
        ] {
            assert!(!names_more_than_the_series(title, &railgun), "{title}");
        }
        // The letter is the series' own.
        let railgun_t = vec!["Toaru Kagaku no Railgun T".to_string()];
        assert!(!names_more_than_the_series(
            "[Group] Toaru Kagaku no Railgun T - S01E05 [1080p]",
            &railgun_t
        ));
        // A letter between two words of the name ends nothing.
        let spy = vec!["SPY×FAMILY".to_string(), "Spy Family".to_string()];
        assert!(!names_more_than_the_series(
            "[GJM-Kaleido] Spy x Family - 05 (WEB 1080p) [EFCDA5AA].mkv",
            &spy
        ));
    }

    #[test]
    fn names_more_than_the_series_judges_each_side_of_a_title_written_twice() {
        // A title in the Chinese groups' shape: the Chinese name, then
        // the romaji one.
        let frieren = vec!["Sousou no Frieren".to_string()];
        for title in [
            "[Group] 葬送的芙莉蓮 / Sousou no Frieren - 05 [Baha][WEB-DL][1080p][AVC AAC][CHT][MP4]",
            "[Group] Sousou no Frieren | 葬送的芙莉蓮 - 05 [1080p]",
        ] {
            assert!(!names_more_than_the_series(title, &frieren), "{title}");
        }
        // The other side may repeat the series' words beside its own
        // script.
        let dark = vec!["DARK MACHINE THE ANIMATION".to_string()];
        assert!(!names_more_than_the_series(
            "[LoliHouse] 暗机 DARK MACHINE / DARK MACHINE THE ANIMATION - 03 [WebRip 1080p HEVC-10bit AAC][简繁内封字幕]",
            &dark
        ));
        // A Latin word left over on either side is another show, another
        // entry, or a second show in the pack.
        for title in [
            "[Group] Dungeon Meshi / Sousou no Frieren - 05 [1080p]",
            "[Group] 葬送的芙莉蓮 / Sousou no Frieren Mini Anime - 05 [1080p]",
            "[Group] 葬送的芙莉蓮 Mini / Sousou no Frieren - 05 [1080p]",
            "[Group] 葬送的芙莉蓮 / Sousou no Frieren + Dungeon Meshi [BD 1080p]",
            // No side is the series alone.
            "[Group] 葬送的芙莉蓮 / 迷宫饭 - 05 [1080p]",
        ] {
            assert!(names_more_than_the_series(title, &frieren), "{title}");
        }
        // A name written with a slash is no pair of names.
        let fate = vec!["Fate/Zero".to_string()];
        assert!(!names_more_than_the_series(
            "[Group] Fate/Zero - 05 [1080p]",
            &fate
        ));
        assert!(names_more_than_the_series(
            "[Group] Fate/Grand Order - 05 [1080p]",
            &fate
        ));
    }

    #[test]
    fn names_more_than_the_series_ignores_season_ordinals_and_release_noise() {
        // The series title keeps `2nd Season` and edition words; the season
        // gate judges the season, and an edition is no other show.
        let chihayafuru = vec!["Chihayafuru 2".to_string()];
        assert!(!names_more_than_the_series(
            "[Group] Chihayafuru 2nd Season - 05 [1080p]",
            &chihayafuru
        ));
        let show = vec!["Show".to_string()];
        assert!(!names_more_than_the_series(
            "[G] Show Uncut - 05 [1080p]",
            &show
        ));
        // A sequel's own subtitle still names more.
        let kny = vec!["Kimetsu no Yaiba".to_string()];
        assert!(names_more_than_the_series(
            "[G] Kimetsu no Yaiba (Demon Slayer) Mugen Ressha-hen - 05",
            &kny
        ));
    }

    #[test]
    fn names_more_than_the_series_tells_a_chibi_spin_off_from_a_definition() {
        let naruto = vec!["NARUTO".to_string(), "Naruto".to_string()];
        for title in [
            "[NARUTO-BASE.RU] Naruto SD - 01 [720p][ENG].mkv",
            "[HorribleSubs] Naruto SD - Rock Lee no Seishun Full-Power Ninden - 01 [720p].mkv",
            "[HorribleSubs] Naruto SD - Rock Lee no Seishun Full-Power Ninden 01-51 [1080p]",
        ] {
            assert!(names_more_than_the_series(title, &naruto), "{title}");
            let spin_off = vec!["NARUTO SD Rock Lee no Seishun Full-Power Ninden".to_string()];
            assert!(!names_more_than_the_series(title, &spin_off), "{title}");
        }
        // As a definition it stands outside the show's name.
        for (title, name) in [
            ("One Piece (0001-1155) SD [480p]", "ONE PIECE"),
            ("One Piece 403 SD [Jap dub eng sub][FLV]", "ONE PIECE"),
            (
                "[KNF] Akame Ga Kill! - 01 SD VOSTFR (720x400 XviD MP3).avi",
                "Akame ga Kill!",
            ),
            ("[RKB]Zero no Tsukaima F 01-12 SD", "Zero no Tsukaima F"),
            (
                "[BDMV] Blue Seed {Dual Audio} (US, Discotek) [SD.Blu-ray - 480i]",
                "Blue Seed",
            ),
            (
                "[ASF]_Da_Capo_II_Second_Season_SD_h264",
                "Da Capo II Second Season",
            ),
            ("[Group] Show S01 SD [Batch]", "Show"),
        ] {
            assert!(
                !names_more_than_the_series(title, &[name.to_string()]),
                "{title}"
            );
        }
    }

    #[test]
    fn names_more_than_the_series_reads_a_folded_episode_title_as_the_series() {
        // `Title - Episode Title - 05`: the first dash segment names the
        // series and nothing else, so the tail is an episode title.
        let kny = vec!["Kimetsu no Yaiba".to_string()];
        assert!(!names_more_than_the_series(
            "[Group] Kimetsu no Yaiba - The Hand Demon - 05 [1080p].mkv",
            &kny
        ));
        // The usual order was never affected.
        assert!(!names_more_than_the_series(
            "[Group] Kimetsu no Yaiba - 05 - The Hand Demon [1080p].mkv",
            &kny
        ));
        // A subtitle in that position that reads like a season, part,
        // or arc still names more.
        assert!(names_more_than_the_series(
            "[Group] Kimetsu no Yaiba - Yuukaku-hen - 05 [1080p].mkv",
            &kny
        ));
        assert!(names_more_than_the_series(
            "[Group] Kimetsu no Yaiba - Part 2 - 05 [1080p].mkv",
            &kny
        ));
        assert!(names_more_than_the_series(
            "[Group] Kimetsu no Yaiba - The Final Season - 05 [1080p].mkv",
            &kny
        ));
        let mob = vec!["Mob Psycho 100".to_string()];
        assert!(names_more_than_the_series(
            "[Group] Mob Psycho 100 - II - 01 [1080p].mkv",
            &mob
        ));
        // A colon subtitle is one segment and still names more.
        assert!(names_more_than_the_series(
            "[Group] Kimetsu no Yaiba: Yuukaku-hen - 05 [1080p].mkv",
            &kny
        ));
    }

    #[test]
    fn a_tail_with_none_of_the_series_words_names_something_else() {
        let geass = vec![
            "Code Geass: Hangyaku no Lelouch".to_string(),
            "Code Geass: Lelouch of the Rebellion".to_string(),
            "Code Geass".to_string(),
        ];
        for title in [
            "[Kogami] Code Geass - Akito the Exiled - 05 [BD][720p][MULTI : VOSTFR / VF / English Sub][10bits]",
            "[NOTSUBSXRAWS] Code Geass - Boukoku no Akito - 05 [720p].mkv",
            "[LNS] Code Geass - Boukoku no Akito (Akito the Exiled) - 01 [BD 1080p]",
            // The other side's "Code Geass" is no word of a tail.
            "[Group] Code Geass - Akito the Exiled / Code Geass - Boukoku no Akito - 05 [1080p]",
        ] {
            assert!(tail_names_something_else(title, &geass), "{title}");
            assert!(!names_more_than_the_series(title, &geass), "{title}");
        }
        for title in [
            r"[\ɐ\] Code Geass - 01 [720p].mkv",
            "[Beatrice-Raws] Code Geass - Hangyaku no Lelouch [BDRip 1920x1080 HEVC FLAC]",
            // An episode title after the number is not in the name.
            "[Group] Code Geass - 05 - The Princess and the Witch [1080p].mkv",
        ] {
            assert!(!tail_names_something_else(title, &geass), "{title}");
        }
        // One word of the series is enough: the spelling, a translation or
        // release noise may differ.
        for (title, name) in [
            (
                "[AE] Seisen Cerberus - Ryuukoku no Fatalite - 01 [720p].mp4",
                "Seisen Cerberus: Ryuukoku no Fatalité",
            ),
            (
                "[New Wave] The King Of Fighters - Destiny 16 FULLHD PT-BR",
                "THE KING OF FIGHTERS: DESTINY",
            ),
        ] {
            assert!(
                !tail_names_something_else(title, &[name.to_string()]),
                "{title}"
            );
        }
    }

    // `split_title_segments`' two-token minimum, on abstract inputs.

    #[test]
    fn split_segments_keeps_three_token_subtitle() {
        let segments = split_title_segments("Main Title: Sub One Two Three", &HashSet::new());
        assert!(
            segments.iter().any(|s| s == "Sub One Two Three"),
            "multi-word subtitle should be kept as a segment, got {:?}",
            segments
        );
    }

    #[test]
    fn split_segments_keeps_two_token_subtitle() {
        // Two whitespace-separated tokens is the minimum.
        let segments = split_title_segments("Main Title: Alpha Beta", &HashSet::new());
        assert!(
            segments.iter().any(|s| s == "Alpha Beta"),
            "two-token subtitle should be kept, got {:?}",
            segments
        );
    }

    #[test]
    fn split_segments_rejects_single_word_subtitle() {
        let segments = split_title_segments("Main Title: Singleword", &HashSet::new());
        assert!(
            !segments.iter().any(|s| s == "Singleword"),
            "single-word subtitle should be rejected, got {:?}",
            segments
        );
    }

    #[test]
    fn split_segments_rejects_hyphenated_single_word() {
        // A hyphenated word ("Iron-Blooded") is one token.
        let segments = split_title_segments("Main Title: Hyphen-Word", &HashSet::new());
        assert!(
            !segments.iter().any(|s| s == "Hyphen-Word"),
            "hyphenated single-word segment should be rejected, got {:?}",
            segments
        );
    }

    #[test]
    fn split_segments_keeps_multi_word_main_portion() {
        // Even when the subtitle is rejected, the leading multi-word
        // portion of a compound title remains usable.
        let segments = split_title_segments("Main Title Two: Singleword", &HashSet::new());
        assert!(
            segments.iter().any(|s| s == "Main Title Two"),
            "multi-word leading portion should be kept, got {:?}",
            segments
        );
    }

    /// A name that ends in a padded number (`Digimon Adventure 02`) and the
    /// episode after the dash are no range.
    #[test]
    fn a_release_of_a_name_with_a_padded_number_is_its_one_episode() {
        let takes = |name: &str, title: &str, episode, allow_batch| {
            let aliases = vec![name.to_string()];
            let gate = GatePrecompute::build(&aliases);
            let target = SearchTarget::Episode(episode);
            matches_target(title, &aliases, &gate, &target, 0, allow_batch, 0)
        };
        let digimon = "Digimon Adventure 02";
        let third = "[Group] Digimon Adventure 02 - 03 [1080p]";
        assert!(takes(digimon, third, 3, false));
        assert!(!takes(digimon, third, 2, false));
        let late = "[Rodododgy] Digimon Adventure 02 - 28 (BD 720p) [Dual Audio] FIX";
        assert!(takes(digimon, late, 28, false));
        // An upgrade search takes packs as well.
        assert!(!takes(digimon, late, 7, true));
        let birdy = "[Group] Tetsuwan Birdy Decode 02 - 09 [BD 720p]";
        assert!(takes("Tetsuwan Birdy Decode:02", birdy, 9, false));
        assert!(!takes("Tetsuwan Birdy Decode:02", birdy, 5, true));
    }

    /// Crunchyroll's season 14 is not TVDB's, so no search takes its tag for
    /// an episode of a show AniList keeps as one entry, by either number.
    #[test]
    fn a_later_seasons_tag_is_no_episode_of_a_show_kept_as_one_entry() {
        let aliases = vec!["ONE PIECE".to_string()];
        let gate = GatePrecompute::build(&aliases);
        let takes = |title: &str, episode, allow_batch| {
            let target = SearchTarget::Episode(episode);
            matches_target(title, &aliases, &gate, &target, 0, allow_batch, 0)
        };
        let recap = "One Piece S14E16 Unwavering Justice The Navys Proud Log 1080p CR WEB-DL.AAC2.0 H 264-VARYG (Multi-Subs)";
        for allow_batch in [false, true] {
            assert!(!takes(recap, 16, allow_batch));
            assert!(!takes(recap, 497, allow_batch));
        }
        assert!(takes("[Group] One Piece - 497 (1080p)", 497, false));
    }

    #[test]
    fn matches_target_rejects_unrelated_show_sharing_short_alias_token() {
        // A one-token alias tolerates one surplus content token
        // (`passes_content_surplus_check`), so an unrelated show sharing
        // the word doesn't match.
        let aliases = vec!["Shortname".to_string()];
        let gate = GatePrecompute::build(&aliases);

        // The real release: surplus 1 (the group), at tolerance.
        let legit = "[Group] Shortname - 12 [BD 1080p].mkv";
        assert!(
            matches_target(
                legit,
                &aliases,
                &gate,
                &SearchTarget::Episode(12),
                0,
                false,
                0
            ),
            "real release should still match"
        );

        // An unrelated show sharing the token adds two words.
        let false_positive = "[Group] Some Other Show no Shortname - 12 [BD 1080p].mkv";
        assert!(
            !matches_target(
                false_positive,
                &aliases,
                &gate,
                &SearchTarget::Episode(12),
                0,
                false,
                0
            ),
            "unrelated show sharing the short alias token must be rejected"
        );
    }

    #[test]
    fn matches_target_short_alias_accepts_release_with_episode_marker() {
        // The extension takes no slot of the one-token budget, so a word
        // like `Episode` still fits.
        let aliases = vec!["Shortname".to_string()];
        let gate = GatePrecompute::build(&aliases);
        let with_episode_marker = "[Group] Shortname Episode 12 [BD 1080p].mkv";
        assert!(
            matches_target(
                with_episode_marker,
                &aliases,
                &gate,
                &SearchTarget::Episode(12),
                0,
                false,
                0
            ),
            "legit release with extra `Episode` marker must still match"
        );
        // The v2 / revision form is a similar shape.
        let with_revision = "Shortname - 12 v2 [BD].mkv";
        assert!(
            matches_target(
                with_revision,
                &aliases,
                &gate,
                &SearchTarget::Episode(12),
                0,
                false,
                0
            ),
            "release with v2 revision must still match"
        );
    }

    /// The season tag, service, codecs and group that follow a name outside
    /// brackets are no words of it.
    #[test]
    fn a_short_name_takes_releases_that_write_no_brackets() {
        let takes = |names: &[&str], title: &str, target: SearchTarget| {
            let aliases: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let gate = GatePrecompute::build(&aliases);
            matches_target(title, &aliases, &gate, &target, 0, false, 0)
        };
        let rilakkuma = ["Rilakkuma", "RILAKKUMA", "リラックマ"];
        for title in [
            "RILAKKUMA S01E37 1080p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Dual-Audio, Multi-Subs)",
            "[ToonsHub] RILAKKUMA S01E37 1080p CR WEB-DL DUAL AAC2.0 H.264 (Dual-Audio, Multi-Subs)",
            "[AnoZu] RILAKKUMA S01E37 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264",
            "[Erai-raws] Rilakkuma - 37 [1080p CR WEB-DL AVC AAC][MultiSub][3D8FAF7E]",
        ] {
            assert!(
                takes(&rilakkuma, title, SearchTarget::Episode(37)),
                "{title}"
            );
            assert!(
                !takes(&rilakkuma, title, SearchTarget::Episode(36)),
                "{title}"
            );
        }
        // An episode title is no word of the name either, and a pack is read
        // the same way.
        assert!(takes(
            &["Dreamland"],
            "Dreamland S01E01 Terrence 1080p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Dual-Audio, Multi-Subs)",
            SearchTarget::Episode(1)
        ));
        assert!(takes(
            &["Cerberus"],
            "Cerberus S01 SUBFRENCH 1080p CR WEB-DL AAC2.0 x264-Tsundere-Raws (VOSTFR, Multi Subs, Seisen Cerberus)",
            SearchTarget::Single
        ));

        // The year is no word of the name, any other number may be.
        assert!(takes(
            &["Red River"],
            "Red River 2026 S01E14 The Arrow Wound of Grief 1080p CR WEB-DL AAC2.0 H.264-VARYG (Multi-Subs)",
            SearchTarget::Episode(14)
        ));
        assert!(!takes(
            &["DAYS"],
            "[yolerejiju] 91 Days S01 1080p BD AAC 2.0 Hi10P x264 [Audio: DUAL] [Sub: Multi]",
            SearchTarget::Single
        ));

        // Nor with few words around it, unless a second name lacks the number.
        for (title, target) in [
            (
                "[HorribleSubs] 91 Days - 05 [1080p].mkv",
                SearchTarget::Episode(5),
            ),
            (
                "[HorribleSubs] 91 Days [Unofficial Batch] [480p]",
                SearchTarget::Single,
            ),
        ] {
            assert!(!takes(&["DAYS"], title, target.clone()), "{title}");
            assert!(takes(&["91 Days"], title, target), "{title}");
        }
        let two_names = "[Group] 2 Shortname / Shortname - 05 [1080p]";
        assert!(takes(&["Shortname"], two_names, SearchTarget::Episode(5)));

        // Another show that has the word in its name, or in an episode's.
        for title in [
            "Some Other Show no Shortname S01E04 1080p CR WEB-DL AAC2.0 H.264-GRP",
            "Another Show S01E04 The Shortname 1080p CR WEB-DL AAC2.0 H.264-GRP",
            "Another S01E04 Shortname 1080p CR WEB-DL AAC2.0 H.264-GRP",
        ] {
            assert!(
                !takes(&["Shortname"], title, SearchTarget::Episode(4)),
                "{title}"
            );
        }
    }

    /// What the log says of a release the gate turns away for its name:
    /// only the episode searched for is worth a line.
    #[test]
    fn a_crowded_name_is_told_from_no_match_when_the_episode_fits() {
        let aliases = vec!["Shortname".to_string()];
        let gate = GatePrecompute::build(&aliases);
        let title = "[Group] Some Other Show no Shortname - 12 [BD 1080p].mkv";
        let outcome = |episode, title: &str| {
            let target = SearchTarget::Episode(episode);
            classify_match_detailed(title, &aliases, &gate, &target, 0, false, 0)
        };
        assert_eq!(
            outcome(12, title),
            MatchOutcome::NamesMore("Shortname".to_string())
        );
        assert_eq!(outcome(11, title), MatchOutcome::NoMatch);
        // The word inside another word is not the name.
        assert_eq!(
            outcome(12, "[Group] Some Other Shortnames - 12 [BD 1080p].mkv"),
            MatchOutcome::NoMatch
        );
    }

    #[test]
    fn matches_target_two_token_alias_keeps_legit_subtitle() {
        // A two-token alias tolerates a subtitle word.
        let aliases = vec!["Sword Art".to_string()]; // synthetic 2-tok
        let gate = GatePrecompute::build(&aliases);
        let legit = "[Group] Sword Art Online - Alicization - 12 [BD 1080p].mkv";
        assert!(
            matches_target(
                legit,
                &aliases,
                &gate,
                &SearchTarget::Episode(12),
                0,
                false,
                0
            ),
            "2-token alias should accept a related release with extra subtitle words"
        );
    }

    #[test]
    fn matches_target_rejects_release_whose_only_overlap_is_a_rejected_segment() {
        // A release under the 0.6 overlap can't match through a one-word
        // segment, since no such segment becomes an alias.
        let aliases = vec![
            "Main Title: Subtitle One".to_string(),
            "Main Title: Subtitle Two".to_string(),
        ];
        let gate = GatePrecompute::build(&aliases);
        let unrelated_release =
            "[Group] Totally Different Show - Subtitle One-Word Thing - 01 [1080p].mkv";
        // Only "Subtitle" is shared: overlap 1/4 for either alias.
        assert!(
            !matches_target(
                unrelated_release,
                &aliases,
                &gate,
                &SearchTarget::Episode(1),
                0,
                false,
                0
            ),
            "unrelated release should not match via token overlap alone"
        );
    }

    #[test]
    fn matches_target_accepts_release_with_full_primary_alias_substring() {
        let aliases = vec!["Main Title Subtitle One".to_string()];
        let gate = GatePrecompute::build(&aliases);
        let good_release = "[Group] Main Title Subtitle One [BD 1080p].mkv";
        assert!(matches_target(
            good_release,
            &aliases,
            &gate,
            &SearchTarget::Single,
            0,
            false,
            0
        ));
    }

    // Relative vs absolute episode numbers. Groups number a sequel cour
    // either relative ("Otonari S2 - 03") or absolute, continuing from S1
    // ("Jujutsu Kaisen - 56" for JJK S3 E9).

    fn parsed(nums: &[i32]) -> std::collections::HashSet<i32> {
        nums.iter().copied().collect()
    }

    #[test]
    fn episode_match_accepts_relative_number_without_offset() {
        // Offset 0: only the relative number counts.
        assert!(episode_match(&parsed(&[3]), 3, 0));
        assert!(!episode_match(&parsed(&[25]), 3, 0));
    }

    #[test]
    fn episode_match_accepts_relative_number_even_when_offset_set() {
        // Relative numbering still passes with a 12-episode prequel.
        assert!(episode_match(&parsed(&[3]), 3, 12));
    }

    #[test]
    fn episode_match_accepts_absolute_number_against_relative_target() {
        // JJK S3 E9 as "Jujutsu Kaisen - 56": 24 + 23 = 47 prior episodes.
        assert!(episode_match(&parsed(&[56]), 9, 47));
        // Re:Zero - 68 is another realistic example.
        assert!(episode_match(&parsed(&[68]), 18, 50));
    }

    #[test]
    fn episode_match_rejects_unrelated_numbers_with_offset() {
        // Another episode's absolute number (60 for target 56).
        assert!(!episode_match(&parsed(&[60]), 9, 47));
        // Target S3 E1 (absolute 48), release relative 5.
        assert!(!episode_match(&parsed(&[5]), 1, 47));
    }

    #[test]
    fn matches_target_accepts_subsplease_absolute_numbered_sequel_cour() {
        // The same through `matches_target` with offset 47.
        let own = vec!["Jujutsu Kaisen".to_string()];
        let gate = GatePrecompute::build(&own);
        let release = "[SubsPlease] Jujutsu Kaisen - 56 (1080p) [0F106B43].mkv";
        assert!(matches_target(
            release,
            &own,
            &gate,
            &SearchTarget::Episode(9),
            // The season check's target.
            3,
            false,
            47,
        ));
    }

    /// A sequel longer than everything before it (13 episodes after 12)
    /// has numbers that read both ways: 13 is its own finale and, counted
    /// on from the first season, its episode 1. Knowing the count, it is
    /// the finale, however the title writes the season.
    #[test]
    fn a_sequels_own_episode_number_is_not_an_earlier_episode() {
        use crate::services::numbering::Numbering;
        let own: Vec<String> = [
            "Mob Psycho 100 II",
            "Kagami Tower Season 2",
            "Kagami Tower S2",
            "Kagami Tower S02",
        ]
        .map(String::from)
        .to_vec();
        let gate = GatePrecompute::build(&own);
        let numbering = Numbering::either(12).with_own_count(Some(13));
        for title in [
            "[Group] Kagami Tower - S02E13 [WEB 1080p]",
            "[Group] Kagami Tower S2 - 13 [1080p]",
            "[Group] Mob Psycho 100 II - 13 (BD 1080p HEVC FLAC) [ABCD1234].mkv",
        ] {
            let matches = |episode| {
                matches_target(
                    title,
                    &own,
                    &gate,
                    &SearchTarget::Episode(episode),
                    2,
                    false,
                    numbering,
                )
            };
            assert!(matches(13), "{title} is episode 13");
            assert!(!matches(1), "{title} is not episode 1");
        }
        // Past the count the number is counted on.
        let longer = Numbering::either(12).with_own_count(Some(12));
        assert!(matches_target(
            "[Group] Mob Psycho 100 II - 13 [1080p]",
            &own,
            &gate,
            &SearchTarget::Episode(1),
            2,
            false,
            longer,
        ));
    }

    /// Steel Ball Run 2nd - 3rd STAGE, offset 1 from its split,
    /// reads one number per episode. Every group numbers it from 1st
    /// STAGE, so `- 07` is episode 6 and `- 06` is episode 5.
    #[test]
    fn a_split_part_accepts_only_the_absolute_number() {
        use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource, TagSeason};
        let own = vec!["Steel Ball Run".to_string()];
        let gate = GatePrecompute::build(&own).with_series_format("ONA");
        let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic)
            .with_tag_season(Some(TagSeason {
                season: 6,
                prior: 1,
            }));
        let accepts = |title: &str, episode: i32| {
            matches_target(
                title,
                &own,
                &gate,
                &SearchTarget::Episode(episode),
                1,
                false,
                sbr,
            )
        };
        // Erai-raws' weekly as titled, and the same name for the numbers
        // the corpus has no release of.
        let erai_06 = "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 06 [1080p NF WEB-DL AVC AAC][MultiSub][95DE4991]";
        let named = |n: &str| {
            format!(
                "[Group] JoJo no Kimyou na Bouken: Steel Ball Run - {n} [1080p NF WEB-DL AVC AAC][MultiSub]"
            )
        };
        assert!(accepts(&named("07"), 6));
        assert!(!accepts(erai_06, 6), "- 06 is episode 5");
        assert!(accepts(erai_06, 5));
        assert!(!accepts(&named("01"), 1), "- 01 is 1st STAGE's");
        assert!(accepts(&named("02"), 1));
        // A bracketed number reads the same way.
        assert!(accepts(
            "[桜都字幕组] 飙马野郎 JOJO的奇妙冒险 / Steel Ball Run： JoJo no Kimyou na Bouken [06][1080P][简体内嵌]",
            5
        ));
        // A season tag counts within its season...
        assert!(accepts("[Group] Steel Ball Run S01E06 [1080p]", 6));
        assert!(!accepts("[Group] Steel Ball Run S01E07 [1080p]", 6));
        // ...except TVDB's season 6, where 1st STAGE is S06E01: the
        // season gate lets it through and it reads like a bare number.
        let dkb_06 = "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E06 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]";
        let dkb_01 = "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E01 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]";
        assert!(accepts(dkb_06, 5));
        assert!(!accepts(dkb_06, 6), "S06E06 is episode 5");
        assert!(!accepts(dkb_01, 1), "S06E01 is 1st STAGE's");
        assert!(
            !accepts("[Group] Steel Ball Run S05E07 [1080p]", 6),
            "another season"
        );
        // A season marker before a bare number is a bare number.
        assert!(accepts("[Group] Steel Ball Run S1 - 07 [1080p]", 6));
        // A run reaching into 1st STAGE is none of this part's.
        assert!(!accepts(&named("01-02"), 1));
        // The same releases under a bare offset read both ways.
        assert!(matches_target(
            erai_06,
            &own,
            &gate,
            &SearchTarget::Episode(6),
            1,
            false,
            1,
        ));
    }

    /// A later cour with a rule's offset that TVDB keeps inside the
    /// earlier cour's season (12 episodes before it, TVDB season 1): a tag
    /// of that season is read counting on, so `S01E13` is episode 1 and
    /// never episode 13, and `S01E05` is the earlier cour's.
    #[test]
    fn a_tag_of_the_season_a_rule_offset_counts_in_reads_absolute() {
        use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource, TagSeason};
        let own = vec!["Show Title".to_string()];
        let gate = GatePrecompute::build(&own).with_series_format("TV");
        let cour = Numbering::resolve(12, OffsetSource::Rule, NumberingSetting::Automatic)
            .with_tag_season(Some(TagSeason {
                season: 1,
                prior: 12,
            }));
        let accepts = |title: &str, episode: i32, numbering: Numbering| {
            matches_target(
                title,
                &own,
                &gate,
                &SearchTarget::Episode(episode),
                1,
                false,
                numbering,
            )
        };
        let s01e13 = "[Group] Show Title - S01E13 [1080p]";
        assert!(accepts(s01e13, 1, cour));
        assert!(!accepts(s01e13, 13, cour), "S01E13 is episode 1");
        assert!(!accepts("[Group] Show Title - S01E05 [1080p]", 5, cour));
        assert!(accepts("[Group] Show Title - S01E25 [1080p]", 13, cour));
        // Bare numbers read both ways, as before.
        assert!(accepts("[Group] Show Title - 13 [1080p]", 1, cour));
        assert!(accepts("[Group] Show Title - 05 [1080p]", 5, cour));
        // With no season stored, a tag reads both ways as before.
        assert!(accepts(s01e13, 13, Numbering::either(12)));
        // Fewer episodes come before it in the season than in the show.
        let later = Numbering::either(38).with_tag_season(Some(TagSeason {
            season: 1,
            prior: 13,
        }));
        assert!(accepts("[Group] Show Title - S01E15 [1080p]", 2, later));
        assert!(!accepts("[Group] Show Title - S01E02 [1080p]", 2, later));
        assert!(accepts("[Group] Show Title - 40 [1080p]", 2, later));
    }

    /// A fifth season TVDB keeps inside its third: only TVDB's own tag
    /// passes the season gate, never the third season's name.
    #[test]
    fn tvdbs_season_passes_the_gate_by_its_tag_only() {
        use crate::services::numbering::{Numbering, TagSeason};
        let own = vec!["Show Title".to_string()];
        let gate = GatePrecompute::build(&own).with_series_format("TV");
        let fifth = Numbering::either(50).with_tag_season(Some(TagSeason {
            season: 3,
            prior: 13,
        }));
        let accepts = |title: &str, episode: i32| {
            matches_target(
                title,
                &own,
                &gate,
                &SearchTarget::Episode(episode),
                5,
                false,
                fifth,
            )
        };
        assert!(accepts("[Group] Show Title - S03E18 [1080p]", 5));
        assert!(accepts("[Group] Show Title - S05E05 [1080p]", 5));
        assert!(!accepts("[Group] Show Title - S03E05 [1080p]", 5));
        assert!(!accepts("[Group] Show Title 3rd Season - 05 [1080p]", 5));
        assert!(!accepts("[Group] Show Title S3 - 05 [1080p]", 5));
    }

    /// The upgrade sweep matches packs to episode targets. A pack's
    /// run reaching into 1st STAGE (`01-12`, `S06E01-S06E12`) still holds
    /// 2nd - 3rd STAGE's episodes: the import skips the `01` file.
    #[test]
    fn a_split_parts_pack_matches_its_episodes_in_the_upgrade_sweep() {
        use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource, TagSeason};
        let own = vec!["Steel Ball Run".to_string()];
        let gate = GatePrecompute::build(&own).with_series_format("ONA");
        let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic)
            .with_tag_season(Some(TagSeason {
                season: 6,
                prior: 1,
            }));
        let sweep = |title: &str, episode: i32| {
            matches_target(
                title,
                &own,
                &gate,
                &SearchTarget::Episode(episode),
                1,
                true,
                sbr,
            )
        };
        let bare = "[Group] Steel Ball Run 01-12 [BD 1080p]";
        let tagged = "[Group] Steel Ball Run S06E01-S06E12 [BD 1080p]";
        assert!(sweep(bare, 6));
        assert!(sweep(bare, 11));
        assert!(sweep(tagged, 6));
        assert!(!sweep(bare, 12), "12 + 1 is past the pack");
        // A single multi-episode file reaching back is still refused.
        assert!(!sweep(
            "[Group] JoJo no Kimyou na Bouken: Steel Ball Run - 01-02 [1080p]",
            1
        ));
    }

    /// `matches_target` for one episode of a series named `aliases`.
    fn accepts(title: &str, aliases: &[&str], episode: i32, format: &str) -> bool {
        let own: Vec<String> = aliases.iter().map(|a| a.to_string()).collect();
        let precompute = GatePrecompute::build(&own).with_series_format(format);
        matches_target(
            title,
            &own,
            &precompute,
            &SearchTarget::Episode(episode),
            1,
            false,
            0,
        )
    }

    #[test]
    fn a_number_in_the_series_name_is_never_the_episode() {
        let kaiju = ["Kaiju No. 8"];
        assert!(!accepts(
            "[Group] Kaiju No. 8 - 09 (1080p) [ABCD1234].mkv",
            &kaiju,
            8,
            "TV"
        ));
        assert!(accepts(
            "[Group] Kaiju No. 8 - 09 (1080p) [ABCD1234].mkv",
            &kaiju,
            9,
            "TV"
        ));
        let mob = ["Mob Psycho 100"];
        assert!(!accepts(
            "[Group] Mob Psycho 100 (BD 1080p)",
            &mob,
            100,
            "TV"
        ));
    }

    #[test]
    fn a_title_ending_in_a_digit_names_only_its_dash_episode() {
        let chihaya = ["Chihayafuru 2"];
        let title = "[Group] Chihayafuru 2 - 05 [720p].mkv";
        assert!(accepts(title, &chihaya, 5, "TV"));
        for wrong in 2..=4 {
            assert!(!accepts(title, &chihaya, wrong, "TV"), "episode {wrong}");
        }
    }

    #[test]
    fn a_bare_number_after_the_series_name_is_its_episode() {
        // EternalAnimes weeklies carry no dash.
        let title = "[EA]Dark_Gathering_24_[1920x1080][HEVC][831E9094].mkv";
        assert!(accepts(title, &["Dark Gathering"], 24, "TV"));
        assert!(!accepts(title, &["Dark Gathering"], 23, "TV"));
    }

    #[test]
    fn a_special_is_an_episode_only_of_a_series_that_is_not_tv() {
        let title = "[Group] Hellsing Ultimate OVA 03 (BD 1080p)";
        assert!(accepts(title, &["Hellsing Ultimate"], 3, "OVA"));
        assert!(!accepts(title, &["Hellsing Ultimate"], 3, "TV"));
        // The `S01` Prowlarr's Nyaa adds names no season of the show.
        let title =
            "[Erai-raws] Shingeki no Kyojin OAD S01  - 08 END [1080p][Multiple Subtitle].mkv";
        assert!(!accepts(title, &["Shingeki no Kyojin"], 8, "TV"));
        assert!(accepts(title, &["Shingeki no Kyojin OAD"], 8, "OVA"));
    }

    #[test]
    fn a_series_named_special_is_not_rejected_as_a_special() {
        // The automatic passes drop a TV target's specials through this
        // reading; a series whose own name ends in `Special` keeps its
        // weeklies.
        let own = vec!["A Returner's Magic Should Be Special".to_string()];
        let precompute = GatePrecompute::build(&own).with_series_format("TV");
        let weekly = release_title::parse(
            "[Doomdos] - A Returner's Magic Should Be Special - S02E03 [1080p BILIBILI INTERNATIONAL WEB-DL]",
        );
        assert!(!weekly.is_special_for(precompute.anchors()));
        let ova =
            release_title::parse("[Group] A Returner's Magic Should Be Special - OVA 01 [1080p]");
        assert!(ova.is_special_for(precompute.anchors()));
    }

    // Sequel-variant aliases.

    #[test]
    fn season_variants_leave_out_the_film_form() {
        let names = [
            "Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka IV: Shin Shou Meikyuu-hen",
            "Jujutsu Kaisen",
        ]
        .map(str::to_string);
        assert_eq!(
            season_variant_aliases(&names),
            [
                "Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S4",
                "Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka S04",
                "Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka IV",
            ]
        );
    }

    #[test]
    fn sequel_variants_generate_s2_and_s02_from_ordinal_season() {
        let input = vec!["Sono Bisque Doll wa Koi wo Suru 2nd Season".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(
            variants
                .iter()
                .any(|v| v == "Sono Bisque Doll wa Koi wo Suru S2")
        );
        assert!(
            variants
                .iter()
                .any(|v| v == "Sono Bisque Doll wa Koi wo Suru S02")
        );
        assert!(
            variants
                .iter()
                .any(|v| v == "Sono Bisque Doll wa Koi wo Suru - 02")
        );
        // An ordinal alias also yields the Roman form groups may use.
        assert!(
            variants
                .iter()
                .any(|v| v == "Sono Bisque Doll wa Koi wo Suru II")
        );
    }

    /// An arc name after the `Nth Season` marker (COTE S4's `... 4th Season
    /// 2-nensei-hen Ichi Gakki`, released as `... S4 - 06`) still yields
    /// variants.
    #[test]
    fn sequel_variants_strip_trailing_arc_descriptor_after_season_marker() {
        let input = vec![
            "Youkoso Jitsuryoku Shijou Shugi no Kyoushitsu e 4th Season 2-nensei-hen Ichi Gakki"
                .to_string(),
        ];
        let variants = sequel_variant_aliases(&input, true);
        let base = "Youkoso Jitsuryoku Shijou Shugi no Kyoushitsu e";
        assert!(
            variants.iter().any(|v| v == &format!("{} S4", base)),
            "expected base+S4 variant for COTE-shape title; got {:?}",
            variants
        );
        assert!(
            variants.iter().any(|v| v == &format!("{} S04", base)),
            "expected base+S04 variant; got {:?}",
            variants
        );
        assert!(
            variants.iter().any(|v| v == &format!("{} - 04", base)),
            "expected base+`- 04` variant; got {:?}",
            variants
        );
    }

    /// A word-form season marker with a trailing arc.
    #[test]
    fn sequel_variants_handle_word_season_with_trailing_descriptor() {
        let input = vec!["Some Title Second Season Sub Arc".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(
            variants.iter().any(|v| v == "Some Title S2"),
            "word-form season + trailing arc must still produce S2 variant; got {:?}",
            variants
        );
    }

    /// A marker that ends the alias.
    #[test]
    fn sequel_variants_still_handle_bare_season_markers() {
        let input = vec!["Sono Bisque Doll wa Koi wo Suru 2nd Season".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(
            variants
                .iter()
                .any(|v| v == "Sono Bisque Doll wa Koi wo Suru S2")
        );
    }

    #[test]
    fn sequel_variants_skip_roman_when_alias_already_ends_in_roman() {
        // The alias already ends in the Roman form: no duplicate of it,
        // the other forms still built.
        let input = vec!["Overlord IV".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(variants.iter().any(|v| v == "Overlord S4"));
        assert!(variants.iter().any(|v| v == "Overlord S04"));
        assert!(variants.iter().any(|v| v == "Overlord - 04"));
        assert!(
            !variants.iter().any(|v| v == "Overlord IV"),
            "duplicate Roman variant must be suppressed, got {:?}",
            variants
        );
    }

    #[test]
    fn sequel_variants_generate_movie_trilogy_hyphen_number() {
        // `Kizumonogatari II: Nekketsu-hen`, released as `Kizumonogatari - 02`.
        let input = vec!["Kizumonogatari II: Nekketsu-hen".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(variants.iter().any(|v| v == "Kizumonogatari - 02"));
        assert!(variants.iter().any(|v| v == "Kizumonogatari S2"));
        assert!(variants.iter().any(|v| v == "Kizumonogatari S02"));
    }

    #[test]
    fn sequel_variants_generate_short_s_forms_for_part_numbered() {
        let input = vec!["Some Long Title Part 3".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(variants.iter().any(|v| v == "Some Long Title - 03"));
        assert!(variants.iter().any(|v| v == "Some Long Title S3"));
        assert!(variants.iter().any(|v| v == "Some Long Title S03"));
    }

    #[test]
    fn a_seasons_ova_gives_no_sequel_variants() {
        // "Golden Kamuy 2nd Season OVA" is the season's OVA: no variants,
        // or it matches every `Golden Kamuy S2 - 01` weekly.
        for name in [
            "Golden Kamuy 2nd Season OVA",
            "My Hero Academia Season 5 (ONA)",
            "Some Long Title Second Season Specials",
            "Some Long Title S2 Recap",
        ] {
            assert!(
                sequel_base(name, true).is_some_and(|cut| cut.side_entry),
                "{name}"
            );
            assert!(
                sequel_variant_aliases(&[name.to_string()], true).is_empty(),
                "{name}"
            );
        }
        // An arc name or a part after the marker is still the season.
        for (name, base, season) in [
            (
                "Youkoso Jitsuryoku Shijou Shugi no Kyoushitsu e 4th Season 2-nensei-hen Ichi Gakki",
                "Youkoso Jitsuryoku Shijou Shugi no Kyoushitsu e",
                4,
            ),
            (
                "JUJUTSU KAISEN Season 3: The Culling Game Part 1",
                "JUJUTSU KAISEN",
                3,
            ),
            ("Golden Kamuy 2nd Season", "Golden Kamuy", 2),
        ] {
            assert_eq!(
                sequel_base(name, true),
                Some(SequelBase {
                    name: base.to_string(),
                    position: season,
                    side_entry: false,
                }),
                "{name}"
            );
        }
    }

    /// MAL and AniList titles of specials that come beside a season. The
    /// season's number is where they belong, not what they are.
    #[test]
    fn a_special_named_after_its_season_gives_no_sequel_variants() {
        for name in [
            "Tensei shitara Slime Datta Ken 3rd Season: Kanwa - Diablo Nikki",
            "Tensei shitara Slime Datta Ken 2nd Season: Kanwa - Veldora Nikki 2",
            "K-ON! Season 2: Plan!",
            "VINLAND SAGA SEASON 2: Drowning in the Shadow",
            "Maria-sama ga Miteru 4th Season: Maria-sama ni wa Naisho.",
        ] {
            let names = [name.to_string()];
            assert!(sequel_variant_aliases(&names, false).is_empty(), "{name}");
            assert!(names_beside_its_season(name, false), "{name}");
            // A series by that name is the season, called by its arc.
            assert!(!sequel_variant_aliases(&names, true).is_empty(), "{name}");
        }
        // Nothing after the marker: `S3` is all of the name.
        let bare = ["Some Long Title Season 3".to_string()];
        assert!(!sequel_variant_aliases(&bare, false).is_empty());

        for (format, episodes, season) in [
            ("TV", Some(24), true),
            ("TV", None, true),
            ("ONA", Some(12), true),
            ("ONA", Some(1), false),
            ("OVA", Some(3), false),
            ("SPECIAL", Some(11), false),
            ("TV_SPECIAL", Some(2), false),
            ("MOVIE", None, false),
        ] {
            assert_eq!(
                can_be_a_season(format, episodes),
                season,
                "{format} {episodes:?}"
            );
        }
    }

    #[test]
    fn sequel_variants_cap_at_four_per_qualifying_alias() {
        // Each variant is a request per sweep: at most four per alias, so
        // growing the list is a deliberate decision.
        let ordinal_input = vec!["Some Long Title Part 3".to_string()];
        let ordinal_variants = sequel_variant_aliases(&ordinal_input, true);
        assert_eq!(
            ordinal_variants.len(),
            4,
            "ordinal-marker alias should produce 4 variants, got {:?}",
            ordinal_variants
        );
        // Three when the alias already ends in the Roman form.
        let roman_input = vec!["Overlord IV".to_string()];
        let roman_variants = sequel_variant_aliases(&roman_input, true);
        assert_eq!(
            roman_variants.len(),
            3,
            "Roman-canonical alias should produce 3 variants, got {:?}",
            roman_variants
        );
    }

    #[test]
    fn sequel_variants_handle_word_season_second() {
        let input = vec!["Monogatari Second Season".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(variants.iter().any(|v| v == "Monogatari S2"));
        assert!(variants.iter().any(|v| v == "Monogatari - 02"));
    }

    #[test]
    fn sequel_variants_reject_short_generic_base() {
        // `Gundam` is too generic a base.
        let input = vec!["Gundam Season 2".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(
            variants.is_empty(),
            "short generic base should be rejected, got {:?}",
            variants
        );
    }

    #[test]
    fn sequel_variants_skip_alias_without_marker() {
        let input = vec!["Some Title Without Any Marker".to_string()];
        let variants = sequel_variant_aliases(&input, true);
        assert!(variants.is_empty(), "got {:?}", variants);
    }

    #[test]
    fn sequel_variants_dedupe_across_multi_alias_input() {
        // Two aliases with the same base yield one set.
        let input = vec![
            "Some Long Title 2nd Season".to_string(),
            "Some Long Title Season 2".to_string(),
        ];
        let variants = sequel_variant_aliases(&input, true);
        let s2_count = variants
            .iter()
            .filter(|v| *v == "Some Long Title S2")
            .count();
        assert_eq!(s2_count, 1, "duplicate S2 variant, got {:?}", variants);
    }

    #[test]
    fn matches_target_accepts_movie_trilogy_hyphen_number_via_variant() {
        // With the variants, `Kizumonogatari - 02` passes for Part 2.
        let primary = vec!["Kizumonogatari II: Nekketsu-hen".to_string()];
        let variants = sequel_variant_aliases(&primary, true);
        let all_aliases: Vec<String> = primary.iter().chain(variants.iter()).cloned().collect();
        let precompute = GatePrecompute::build(&all_aliases);
        let release = "[Group] Kizumonogatari - 02 [BD 1080p FLAC].mkv";
        assert!(
            matches_target(
                release,
                &all_aliases,
                &precompute,
                &SearchTarget::Single,
                0,
                false,
                0,
            ),
            "Kizumonogatari Part 2 release must match via sequel variant"
        );
    }

    #[test]
    fn matches_target_rejects_wrong_trilogy_entry_via_alias_overlap() {
        // But not `- 01` or `- 03`, the trilogy's other parts.
        let primary = vec!["Kizumonogatari II: Nekketsu-hen".to_string()];
        let variants = sequel_variant_aliases(&primary, true);
        let all_aliases: Vec<String> = primary.iter().chain(variants.iter()).cloned().collect();
        let gate = GatePrecompute::build(&all_aliases);
        let wrong_entry = "[Group] Kizumonogatari - 01 [BD 1080p FLAC].mkv";
        assert!(
            !matches_target(
                wrong_entry,
                &all_aliases,
                &gate,
                &SearchTarget::Single,
                0,
                false,
                0,
            ),
            "wrong trilogy entry must not match Part 2 target via variants"
        );
    }

    #[test]
    fn matches_target_rejects_absolute_numbered_sibling_cour_against_wrong_target() {
        // Target S3 E1 (absolute 48), release absolute 59.
        let own = vec!["Jujutsu Kaisen".to_string()];
        let gate = GatePrecompute::build(&own);
        let release = "[SubsPlease] Jujutsu Kaisen - 59 (1080p) [EC8F1EBF].mkv";
        assert!(!matches_target(
            release,
            &own,
            &gate,
            &SearchTarget::Episode(1),
            3,
            false,
            47,
        ));
    }

    #[test]
    fn issue_219_generic_the_animation_alias_must_not_match_unrelated_show() {
        // The aliases built for AniList 21521, colon-split segment
        // included. `the` + `animation` are 2 of the segment's 3 tokens and
        // must not clear the 0.6 gate for any "The Animation" release.
        let segments = split_title_segments("Kowaremono: Risa THE ANIMATION", &HashSet::new());
        assert_eq!(segments, vec!["Risa THE ANIMATION".to_string()]);
        let aliases = vec![
            "Kowaremono: Risa THE ANIMATION".to_string(),
            "コワレモノ:璃沙 THE ANIMATION".to_string(),
            "Risa THE ANIMATION".to_string(),
        ];
        let gate = GatePrecompute::build(&aliases);
        let target = SearchTarget::Single;
        for legit in [
            "[H-Enc] コワレモノ：璃沙 THE ANIMATION / Kowaremono Risa The Animation 01-02 (BDRip 1080p HEVC AAC)",
            "[Group] Risa The Animation - 01 [1080p]",
            "[Diogo4D] Kowaremono Risa The Animation [DVD][576p][Uncensored] [7FED77BC].mkv",
        ] {
            assert!(
                matches_target(legit, &aliases, &gate, &target, 0, false, 0),
                "the real release must still match: {legit}"
            );
        }
        for wrong in [
            "[APRZ] Grisaia: Phantom Trigger - The Animation - 01 [SORD] [1080p]",
            "[APRZ] Grisaia: Phantom Trigger - The Animation - 02 [SOUL SPEED]",
            "Grisaia Phantom Trigger - The Animation Episode 1-2",
            "[Xonline].Grisaia.Phantom.Trigger.The.Animation-02.BD.1920p.x.264-10Bit.Flac.[02964F5A]",
            "[Group] Sword Art Online the Animation - 01 (1080p)",
            // Shares the distinctive token, but the budget is keyed on
            // it, so the extra title words reject it.
            "[Group] Amagami SS Risa and Miya Arc (BD 1920x1080 h264 AAC)",
        ] {
            assert!(
                !matches_target(wrong, &aliases, &gate, &target, 0, false, 0),
                "unrelated release must be rejected: {wrong}"
            );
        }
    }

    #[test]
    fn distinctive_overlap_ratio_ignores_generic_tokens() {
        let title = token_set("grisaia phantom trigger the animation 01");
        let risa = token_set("risa the animation");
        assert_eq!(distinctive_overlap_ratio(&title, &risa), 0.0);
        assert!(
            token_overlap_ratio(&title, &risa) > 0.6,
            "the old ratio is what let #219 through"
        );

        // Generic tokens are not in the denominator.
        let hero = token_set("boku no hero academia");
        let release = token_set("boku hero academia 12");
        assert_eq!(distinctive_overlap_ratio(&release, &hero), 1.0);

        // An all-generic alias has no signal on the fuzzy path.
        let movie = token_set("the movie");
        assert_eq!(
            distinctive_overlap_ratio(&token_set("some show the movie"), &movie),
            0.0
        );
    }

    #[test]
    fn classify_match_prefers_verbatim_over_earlier_fuzzy_alias() {
        // The first alias matches only fuzzily (2 of 3 distinctive
        // tokens); the second verbatim, and the scan must not stop at the
        // first.
        let aliases = vec![
            "Frieren Journey Beyond".to_string(),
            "Frieren Beyond Journeys End".to_string(),
        ];
        let gate = GatePrecompute::build(&aliases);
        let m = classify_match(
            "[G] Frieren Beyond Journeys End - 01 [1080p].mkv",
            &aliases,
            &gate,
            &SearchTarget::Episode(1),
            0,
            false,
            0,
        )
        .expect("matches");
        assert_eq!(m.kind, MatchKind::Verbatim);
        assert_eq!(m.alias, "Frieren Beyond Journeys End");
        assert_eq!(m.ratio, 1.0);
    }

    #[test]
    fn classify_match_reports_highest_fuzzy_ratio_when_no_verbatim() {
        let aliases = vec![
            "Boku no Hero Academia Final Season".to_string(),
            "Boku no Hero Academia".to_string(),
        ];
        let gate = GatePrecompute::build(&aliases);
        // "boku hero academia 12": alias 1 has distinctive tokens
        // {boku, hero, academia, final} -> 0.75; alias 2 has
        // {boku, hero, academia} -> 1.0 but not a substring because
        // "no" is missing from the title.
        let m = classify_match(
            "[G] Boku Hero Academia - 12 [1080p].mkv",
            &aliases,
            &gate,
            &SearchTarget::Episode(12),
            0,
            false,
            0,
        )
        .expect("matches");
        assert_eq!(m.kind, MatchKind::Fuzzy);
        assert_eq!(m.alias, "Boku no Hero Academia");
        assert!((m.ratio - 1.0).abs() < f32::EPSILON, "ratio {}", m.ratio);
    }

    #[test]
    fn classify_match_returns_none_when_episode_check_fails() {
        let aliases = vec!["Sousou no Frieren".to_string()];
        let gate = GatePrecompute::build(&aliases);
        let title = "[G] Sousou no Frieren - 07 [1080p].mkv";
        assert!(
            classify_match(
                title,
                &aliases,
                &gate,
                &SearchTarget::Episode(7),
                0,
                false,
                0
            )
            .is_some()
        );
        assert!(
            classify_match(
                title,
                &aliases,
                &gate,
                &SearchTarget::Episode(8),
                0,
                false,
                0
            )
            .is_none(),
            "a verbatim alias hit must still fail the episode check"
        );
    }

    #[test]
    fn best_alias_match_relaxed_accepts_0_5_that_strict_rejects() {
        let aliases = vec!["Alpha Beta Gamma Delta".to_string()];
        let title = "[G] Alpha Beta Something - 01";
        let title = TitleWords::of(title, &release_title::parse(title));
        assert!(best_alias_match(&title, &aliases, STRICT_ALIAS_POLICY).is_none());
        let relaxed = best_alias_match(&title, &aliases, RELAXED_ALIAS_POLICY)
            .expect("relaxed policy accepts 2 of 4 distinctive tokens");
        assert_eq!(relaxed.kind, MatchKind::Fuzzy);
        assert!((relaxed.ratio - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn a_single_target_refuses_an_extras_release() {
        // A film's PV, trailer and creditless ending name the film and are
        // not it.
        let aliases = vec![
            "Made in Abyss: Fukaki Tamashii no Reimei".to_string(),
            "Made in Abyss: Dawn of the Deep Soul".to_string(),
        ];
        let gate = GatePrecompute::build(&aliases).with_series_format("MOVIE");
        for title in [
            "[Asenshi-MTBB] Made in Abyss - Dawn of the Deep Soul - PV",
            "[Group] Made in Abyss - Dawn of the Deep Soul - Trailer 2 [1080p].mkv",
            "[Group] Made in Abyss - Dawn of the Deep Soul - NCED [BD 1080p].mkv",
        ] {
            assert!(
                !matches_target(title, &aliases, &gate, &SearchTarget::Single, 1, false, 0),
                "{title}"
            );
        }
        assert!(matches_target(
            "[Vodes] Made in Abyss - Dawn of the Deep Soul [BD 1080p HEVC Opus]",
            &aliases,
            &gate,
            &SearchTarget::Single,
            1,
            false,
            0
        ));
        // The number glued to the label (`PV3`).
        let aliases = vec!["Jujutsu Kaisen 0".to_string()];
        let gate = GatePrecompute::build(&aliases).with_series_format("MOVIE");
        assert!(!matches_target(
            "[9volt] Jujutsu Kaisen 0 - PV3.mkv",
            &aliases,
            &gate,
            &SearchTarget::Single,
            1,
            false,
            0
        ));
        assert!(matches_target(
            "[Kaizoku] Jujutsu Kaisen 0 (BD 1080p) [00000000].mkv",
            &aliases,
            &gate,
            &SearchTarget::Single,
            1,
            false,
            0
        ));
    }

    #[test]
    fn an_all_bracket_title_is_matched_by_its_series_title() {
        // `[Group][Show][05][1080p]`, the usual shape of Chinese subtitle
        // groups, normalizes to nothing: the gate reads the show's name.
        let aliases = vec!["Sousou no Frieren".to_string()];
        let gate = GatePrecompute::build(&aliases);
        for title in [
            "[GroupA][Sousou no Frieren][05][1080p][JPSC].mp4",
            "[GroupB][Sousou no Frieren][05][WebRip][HEVC_AAC][CHS_JP].mp4",
            "[GroupC][Sousou no Frieren][05][1080P][GB].mp4",
            "[GroupD][Sousou no Frieren][05][1080p]",
        ] {
            assert!(
                matches_target(
                    title,
                    &aliases,
                    &gate,
                    &SearchTarget::Episode(5),
                    1,
                    false,
                    0
                ),
                "{title}"
            );
        }
        for title in [
            // Another show, another episode.
            "[GroupA][Oshi no Ko][05][1080p][JPSC].mp4",
            "[GroupA][Sousou no Frieren][06][1080p][JPSC].mp4",
            // A name that only starts the same.
            "[GroupA][Sousou no Frieren Mini Anime][05][1080p][JPSC].mp4",
        ] {
            let matched = matches_target(
                title,
                &aliases,
                &gate,
                &SearchTarget::Episode(5),
                1,
                false,
                0,
            );
            assert!(
                !matched || names_more_than_the_series(title, &aliases),
                "{title}"
            );
        }
        assert!(!matches_target(
            "[GroupA][Oshi no Ko][05][1080p][JPSC].mp4",
            &aliases,
            &gate,
            &SearchTarget::Episode(5),
            1,
            false,
            0
        ));
    }

    #[test]
    fn a_wholly_bracketed_name_keeps_its_text() {
        assert_eq!(normalize_title("[Oshi No Ko]"), "oshi no ko");
        assert_eq!(normalize_title("  (Oshi no Ko)  "), "oshi no ko");
        assert_eq!(normalize_title("[[Nested] Name]"), "name");
        // Several groups are release decorations.
        assert_eq!(normalize_title("[Group][Show][01][1080p]"), "");
        assert_eq!(
            normalize_title("[Group] Oshi no Ko - 05 (1080p)"),
            "oshi no ko 05"
        );
        assert_eq!(normalize_title("[]"), "");
        assert_eq!(normalize_title("Mai-HiME(2004)Blu-ray"), "mai hime blu ray");
        assert_eq!(normalize_title("Gi(a)rlish Number"), "girlish number");
    }

    #[test]
    fn a_bracketed_alias_matches_only_its_own_releases() {
        // AniList's English title for Oshi no Ko is `[Oshi No Ko]`; as ""
        // it would match every release verbatim.
        let aliases = vec!["[Oshi No Ko]".to_string()];
        let precompute = GatePrecompute::build(&aliases);
        let matches = |title: &str| {
            matches_target(
                title,
                &aliases,
                &precompute,
                &SearchTarget::Episode(1),
                0,
                false,
                0,
            )
        };
        assert!(!matches("[Group] Kaiju No. 8 - 01 (1080p) [ABCD1234].mkv"));
        assert!(matches("[Group] Oshi no Ko - 01 (1080p) [ABCD1234].mkv"));
    }

    /// AniList 166531 and 182587. Dropped with its brackets, the name left
    /// `2nd season`, `s2` and `02`, which any show's release has.
    #[test]
    fn a_bracketed_name_with_its_season_matches_only_its_own_releases() {
        for (title, normalized) in [
            ("[Oshi no Ko] 2nd Season", "oshi no ko 2nd season"),
            ("[Oshi no Ko] Final Season", "oshi no ko final season"),
            ("[OSHI NO KO] Season 2", "oshi no ko season 2"),
            ("[Group] [Oshi no Ko] S2 - 05 (1080p)", "oshi no ko s2 05"),
            // Who released it, and what the release is.
            ("[Group] S2 - 05 (1080p)", "s2 05"),
            ("[Group] Oshi no Ko [BD] S2 - 05", "oshi no ko s2 05"),
            ("[Group] 86 - 05 [1080p]", "86 05"),
        ] {
            assert_eq!(normalize_title(title), normalized, "{title}");
        }
        assert!(bracketed_words("[Oshi no Ko] 2nd Season").is_empty());

        let gate = |season: i32, names: [&str; 2]| {
            let mut aliases: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            aliases.extend(sequel_variant_aliases(&aliases, true));
            let precompute = GatePrecompute::build(&aliases);
            move |title: &str, target: SearchTarget| {
                matches_target(title, &aliases, &precompute, &target, season, true, 0)
            }
        };
        let second = gate(2, ["[Oshi no Ko] 2nd Season", "OSHI NO KO Season 2"]);
        let third = gate(3, ["[Oshi no Ko] 3rd Season", "OSHI NO KO Season 3"]);
        let episode = SearchTarget::Episode;
        assert!(!second(
            "[HorribleSubs] Seisen Cerberus - 02 [720p].mkv",
            episode(2)
        ));
        assert!(!third(
            "[HorribleSubs] Chihayafuru S3 - 02 [720p].mkv",
            episode(2)
        ));
        for title in [
            "[Erai-raws] Oshi no Ko 2nd Season - 03 [1080p][HEVC][Multiple Subtitle] [ENG][FRE]",
            "[Group] [Oshi no Ko] S2 - 03 (1080p)",
            "[Group] [Oshi no Ko] 2nd Season - 03 (1080p)",
        ] {
            assert!(second(title, episode(3)), "{title}");
        }
        assert!(third(
            "[DB] [Oshi no Ko] 3rd Season | [Oshi No Ko] Season 3 [Dual Audio 10bit 1080p][HEVC-x265]",
            SearchTarget::Single
        ));
    }

    #[test]
    fn an_alias_that_normalizes_to_nothing_matches_nothing() {
        let aliases = vec!["!!!".to_string(), "[A][B]".to_string()];
        let title = "[Group] Kaiju No. 8 - 01 (1080p)";
        let title = TitleWords::of(title, &release_title::parse(title));
        assert!(best_alias_match(&title, &aliases, STRICT_ALIAS_POLICY).is_none());
        assert!(best_alias_match(&title, &aliases, RELAXED_ALIAS_POLICY).is_none());
    }

    #[test]
    fn a_name_is_not_found_inside_a_word() {
        for (title, name, held) in [
            // The last word goes on.
            (
                "BOCCHI THE ROCK S06E00 BOCCHI THE ROCK Recap Part 2 1080p CR WEB-DL AAC2.0 H 264-VARYG (Bocchi the Rock!, Multi-Subs)",
                "Bocchi the Rock! Re:",
                false,
            ),
            (
                "[Shiniori-Raws] K-ON Batch (BD 1920x1080 x265 10bit FLAC)",
                "C",
                false,
            ),
            (
                "[CyC] R-15 Season 1 (BD 1080p x264 Hi10P FLAC)",
                "EAS",
                false,
            ),
            // One whole place among several is enough.
            (
                "[Group] Bocchi the Rock! Recap - Bocchi the Rock! Re [1080p]",
                "Bocchi the Rock! Re:",
                true,
            ),
            // A longer number, and the same one behind a zero.
            ("[Group] Show 40 [1080p]", "Show 4", false),
            (
                "[Group] Show 13 Falling Down [1080p]",
                "3 Falling Down",
                false,
            ),
            (
                "[Group] Show 03 Falling Down [1080p]",
                "3 Falling Down",
                true,
            ),
            // A number or a tag right behind the name.
            ("[Group] Show S03E06 [1080p]", "Show S03", true),
            ("[Group] Show OVA1 [1080p]", "Show OVA", true),
            (
                "[Arid] ERASEDv2 [Dual-Audio][BDRip 1920x1080 x264 FLAC]",
                "ERASED",
                true,
            ),
            ("[Group] ShowS01E05 [1080p]", "Show", true),
            (
                "Kyoukai.no.Kanata(2013)HDTV.h264.720p[UTW]",
                "Kyoukai no Kanata",
                true,
            ),
            // A script without word breaks.
            (
                "[Group] 劇場版ぼっち・ざ・ろっく！総集編 [1080p]",
                "ぼっち・ざ・ろっく！",
                true,
            ),
        ] {
            let (title, name) = (normalize_title(title), normalize_title(name));
            assert_eq!(holds_name(&title, &name), held, "{name} in {title}");
        }
    }

    fn jjk_franchise(target: i64) -> Arc<Franchise> {
        use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode};
        let node = |id, romaji: &str, episodes, year| GraphNode {
            id,
            title_romaji: romaji.to_string(),
            format: "TV".to_string(),
            episodes: Some(episodes),
            season_year: Some(year),
            ..GraphNode::default()
        };
        let graph = FranchiseGraph {
            nodes: vec![
                node(1, "Jujutsu Kaisen", 24, 2020),
                node(2, "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen", 12, 2026),
            ],
            edges: vec![GraphEdge {
                from: 2,
                to: 1,
                relation: "PREQUEL".to_string(),
            }],
            ..FranchiseGraph::default()
        };
        Arc::new(graph.build(target, &[]).unwrap())
    }

    #[test]
    fn with_a_franchise_the_gate_names_the_rival_and_stamps_the_verdict() {
        let aliases = vec!["Jujutsu Kaisen".to_string()];
        let precompute = GatePrecompute::build(&aliases).with_franchise(jjk_franchise(1));
        let outcome = |title: &str, ep| {
            classify_match_detailed(
                title,
                &aliases,
                &precompute,
                &SearchTarget::Episode(ep),
                0,
                false,
                0,
            )
        };
        match outcome(
            "[Group] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 06 (1080p)",
            6,
        ) {
            MatchOutcome::Rival(_, rival) => assert_eq!(rival.entry, Some(2)),
            other => panic!("expected a rival, got {other:?}"),
        }
        match outcome("[Group] Jujutsu Kaisen - 06 (1080p)", 6) {
            MatchOutcome::Matched(m, Some(note)) => {
                assert_eq!(m.kind, MatchKind::Verbatim);
                assert_eq!(note.verdict, super::super::IdentityVerdict::Target);
            }
            other => panic!("expected a match, got {other:?}"),
        }
        // The episode check still runs first.
        assert_eq!(
            outcome("[Group] Jujutsu Kaisen - 07 (1080p)", 6),
            MatchOutcome::NoMatch
        );
        // The bool forms read a rival as no match.
        assert!(!matches_target(
            "[Group] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 06 (1080p)",
            &aliases,
            &precompute,
            &SearchTarget::Episode(6),
            0,
            false,
            0
        ));
    }

    #[test]
    fn a_release_noted_as_a_sequel_is_not_the_first_seasons() {
        // AniList names the second season by its number alone, so only the
        // word itself says the release is not the first's.
        let aliases = vec![
            "Houkago Shounen Hanako-kun".to_string(),
            "After-school Hanako-kun".to_string(),
        ];
        let gate = GatePrecompute::build(&aliases).with_series_format("TV_SHORT");
        let takes = |title: &str, target: &SearchTarget| {
            matches_target(title, &aliases, &gate, target, 0, true, 0)
        };
        let second = SearchTarget::Episode(2);
        for title in [
            "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 02 [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
            "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 02 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
            "[Group] Houkago Shounen Hanako-kun (Zoku-hen) - 01 ~ 04 [1080p][Batch]",
        ] {
            assert!(!takes(title, &second), "{title}");
            // A batch search asks for no episode.
            assert!(!takes(title, &SearchTarget::Single), "{title}");
        }
        assert!(takes(
            "[SubsPlease] Houkago Shounen Hanako-kun - 02 (1080p) [2CA9D193].mkv",
            &second
        ));
        assert!(takes(
            "[Group] Houkago Shounen Hanako-kun - 01 ~ 04 [1080p][Batch]",
            &SearchTarget::Single
        ));

        // AniList names an announced sequel by the word itself.
        let aliases = vec!["Kingdom (Zoku-hen)".to_string()];
        let gate = GatePrecompute::build(&aliases);
        for (title, target) in [
            ("[Group] Kingdom (Zoku-hen) - 02 [1080p]", &second),
            (
                "[Group] Kingdom (Zoku-hen) - 01 ~ 12 [1080p][Batch]",
                &SearchTarget::Single,
            ),
        ] {
            assert!(
                matches_target(title, &aliases, &gate, target, 0, true, 0),
                "{title}"
            );
        }
    }

    /// The gate of one entry with where TVDB files it: `(season, offset)`.
    fn gate_of(
        names: &[&str],
        format: &str,
        episodes: i32,
        placed: &[(i32, i32)],
    ) -> (Vec<String>, GatePrecompute) {
        use crate::services::identify::{FranchiseGraph, GraphNode, TvdbRow};
        let graph = FranchiseGraph {
            nodes: vec![GraphNode {
                id: 1,
                title_romaji: names[0].to_string(),
                title_english: names[1].to_string(),
                format: format.to_string(),
                episodes: Some(episodes),
                ..GraphNode::default()
            }],
            tvdb: placed
                .iter()
                .map(|&(season, offset)| TvdbRow {
                    id: 1,
                    tvdb_id: 9,
                    season,
                    episode_offset: Some(offset),
                })
                .collect(),
            ..FranchiseGraph::default()
        };
        let aliases: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let gate = GatePrecompute::build(&aliases)
            .with_series_format(format)
            .with_franchise(Arc::new(graph.build(1, &[]).unwrap()));
        (aliases, gate)
    }

    const CITY_OF_SILVER: &str = "Lord of Mysteries S00E01 Lord of Mysteries Special City of Silver 1427p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Guimi Zhi Zhu Specials, Dual-Audio, Multi-Subs)";

    /// TVDB files the ONA in season 1, so season 0 holds its specials,
    /// which AniList has as an entry of their own.
    #[test]
    fn a_season_zero_tag_is_no_episode_of_a_series_with_a_season_of_its_own() {
        let lom = ["Guimi Zhi Zhu: Xiaochou Pian", "Lord of Mysteries"];
        let link_click = ["Shiguang Dailiren", "Link Click"];
        let agency = ["Lee Shi Zhentan Shiwusuo", "Lee's Detective Agency"];
        let own = [(1, 0)];
        for (names, format, episodes, placed, title, episode) in [
            (lom, "ONA", 13, &own[..], CITY_OF_SILVER, 1),
            (
                lom,
                "ONA",
                13,
                &own[..],
                "Lord of Mysteries S00E03 Lord of Mysteries Special The Marked Hunt Part 2 1427p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Guimi Zhi Zhu Specials, Dual-Audio, Multi-Subs)",
                3,
            ),
            // Mappings that don't have the entry, or are not in yet.
            (lom, "ONA", 13, &[][..], CITY_OF_SILVER, 1),
            (lom, "OVA", 13, &[][..], CITY_OF_SILVER, 1),
            (
                link_click,
                "ONA",
                11,
                &own[..],
                "[Dae] Link Click - S00E03 (WEB AVC 1080p AAC) (Link Click: The Daily Life in Lightime)",
                3,
            ),
            (
                agency,
                "ONA",
                6,
                &[][..],
                "Lee's Detective Agency S00E03 1080p WEB x264 AAC -Tsundere-Raws (CR) (Multi-Subs, VOSTFR, A Holiday of Two Hours)",
                3,
            ),
            // Twelve episodes in season 1, the thirteenth in season 0.
            (lom, "ONA", 13, &[(1, 0), (0, -12)][..], CITY_OF_SILVER, 1),
        ] {
            let (aliases, gate) = gate_of(&names, format, episodes, placed);
            let target = SearchTarget::Episode(episode);
            assert!(
                !matches_target(title, &aliases, &gate, &target, 1, false, 0),
                "{format} {placed:?}: {title}"
            );
            assert!(gate.is_a_special_beside(&release_title::parse(title)));
        }
        // The specials pack, which a batch search takes by name alone.
        let (_, gate) = gate_of(&lom, "ONA", 13, &own);
        assert!(gate.is_a_special_beside(&release_title::parse(
            "Lord of Mysteries S00E18-E20 1440p CR WEB-DL H.264 E-AC-3 [MoodiSubs]"
        )));
        // The series' own episode, and the name form, which counts the
        // entry's own episodes for any format but TV.
        for title in [
            "Lord of Mysteries S01E01 1080p CR WEB-DL AAC2.0 H.264-VARYG",
            "[Group] Lord of Mysteries OVA 01 [1080p]",
        ] {
            assert!(
                !gate.is_a_special_beside(&release_title::parse(title)),
                "{title}"
            );
        }
    }

    /// Films, one-episode entries and the entries TVDB files among a
    /// show's specials are what the tag is for.
    #[test]
    fn a_season_zero_tag_names_a_film_and_an_entry_filed_among_the_specials() {
        for (names, format, episodes, placed, title, target) in [
            (
                [
                    "HUNTER\u{d7}HUNTER: THE LAST MISSION",
                    "Hunter x Hunter: The Last Mission",
                ],
                "MOVIE",
                1,
                &[][..],
                "Hunter.x.Hunter.2011.The.Last.Mission.S00E02.1080p-Hi10P.BluRay.FLAC5.1.x264-CTR.[BA20236F].mkv",
                SearchTarget::Single,
            ),
            (
                ["Haikyuu!!: Lev Kenzan!", "HAIKYU!!: Lev Appears!"],
                "OVA",
                1,
                &[(0, 0)][..],
                "[Poopoo] Haikyu S00E01 (WEB 1080p HEVC AC3) | HAIKYU!!: Lev Appears! | Haikyuu!!: Lev Kenzan! | The Arrival of Lev",
                SearchTarget::Single,
            ),
            (
                [
                    "Bokutachi wa Benkyou ga Dekinai OVAs",
                    "We Never Learn: BOKUBEN OVA",
                ],
                "OVA",
                2,
                &[(0, 0)][..],
                "[Moxie] We Never Learn: BOKUBEN S00E01-E02 (BD Remux 1080p x264 8-bit FLAC) | We Never Learn OVAs | Bokutachi wa Benkyou ga Dekinai OVAs",
                SearchTarget::Episode(1),
            ),
            (
                [
                    "Go-toubun no Hanayome\u{223d}",
                    "The Quintessential Quintuplets\u{223d}",
                ],
                "SPECIAL",
                2,
                &[][..],
                "[Yameii] The Quintessential Quintuplets - S00E02 [English Dub] [CR WEB-DL 1080p H264 AAC] [102F59B4] (5-toubun no Hanayome\u{223d} | 5-toubun no Hanayome*)",
                SearchTarget::Episode(2),
            ),
        ] {
            let (aliases, gate) = gate_of(&names, format, episodes, placed);
            assert!(
                !gate.is_a_special_beside(&release_title::parse(title)),
                "{title}"
            );
            assert!(
                matches_target(title, &aliases, &gate, &target, 1, true, 0),
                "{placed:?}: {title}"
            );
        }
        // The specials' own entry, which TVDB has as S00E18 to E20 and the
        // group from S00E01, by the mappings or else by its name.
        let specials = ["Guimi Zhi Zhu Specials", "Lord of Mysteries Specials"];
        for placed in [&[(0, 17)][..], &[]] {
            let (_, gate) = gate_of(&specials, "ONA", 3, placed);
            assert!(!gate.is_a_special_beside(&release_title::parse(CITY_OF_SILVER)));
        }
        let (_, film) = gate_of(&["Mirai no Mirai", "Mirai"], "MOVIE", 1, &[]);
        assert!(!film.is_a_special_beside(&release_title::parse(
            "Mirai S00E01 Mirai 1080p CR WEB-DL AAC2.0 H.264-VARYG (Mirai no Mirai)"
        )));
    }

    #[test]
    fn a_later_shows_release_is_not_the_ended_series_episode() {
        use crate::services::identify::{FranchiseGraph, GraphNode};
        // The 1997 series; the 2023 one is no entry of its franchise.
        let graph = FranchiseGraph {
            nodes: vec![GraphNode {
                id: 527,
                title_romaji: "Pocket Monsters".to_string(),
                title_english: "Pokémon".to_string(),
                format: "TV".to_string(),
                episodes: Some(276),
                season_year: Some(1997),
                end_year: Some(2002),
                ..GraphNode::default()
            }],
            ..FranchiseGraph::default()
        };
        let aliases = vec!["Pocket Monsters".to_string(), "Pokémon".to_string()];
        let gate = GatePrecompute::build(&aliases)
            .with_franchise(Arc::new(graph.build(527, &[]).unwrap()));
        let outcome = |title: &str, target| {
            classify_match_detailed(title, &aliases, &gate, &target, 0, false, 0)
        };
        for (title, target) in [
            (
                "[Some-Stuffs] Pocket Monsters (2023) 157 (1080p) v2 [CE2064AE]",
                SearchTarget::Episode(157),
            ),
            (
                "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]",
                SearchTarget::Episode(161),
            ),
        ] {
            match outcome(title, target) {
                MatchOutcome::Rival(_, rival) => {
                    assert_eq!(rival.title, "Pocket Monsters (2023)")
                }
                other => panic!("{title}: {other:?}"),
            }
        }
        assert!(matches!(
            outcome(
                "[Group] Pocket Monsters - 161 [480p]",
                SearchTarget::Episode(161)
            ),
            MatchOutcome::Matched(_, Some(_))
        ));
    }

    #[test]
    fn a_box_of_the_final_season_is_not_the_first_seasons() {
        use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode};
        let node = |id, romaji: &str, english: &str, native: &str, episodes, year| GraphNode {
            id,
            title_romaji: romaji.to_string(),
            title_english: english.to_string(),
            title_native: native.to_string(),
            format: "TV".to_string(),
            episodes: Some(episodes),
            season_year: Some(year),
            ..GraphNode::default()
        };
        let graph = FranchiseGraph {
            nodes: vec![
                node(
                    16498,
                    "Shingeki no Kyojin",
                    "Attack on Titan",
                    "進撃の巨人",
                    25,
                    2013,
                ),
                node(
                    110277,
                    "Shingeki no Kyojin: The Final Season",
                    "Attack on Titan Final Season",
                    "進撃の巨人 The Final Season",
                    16,
                    2021,
                ),
                node(
                    131681,
                    "Shingeki no Kyojin: The Final Season Part 2",
                    "Attack on Titan Final Season Part 2",
                    "進撃の巨人 The Final Season Part 2",
                    12,
                    2022,
                ),
            ],
            edges: [(110277, 16498), (131681, 110277)]
                .map(|(from, to)| GraphEdge {
                    from,
                    to,
                    relation: "PREQUEL".to_string(),
                })
                .to_vec(),
            ..FranchiseGraph::default()
        };
        // The alternate titles a person adds to find Chinese releases.
        let chinese = ["进击的巨人", "進擊的巨人"].map(String::from);
        let outcome = |id: i64, own: &[&str], alternates: &[String], title: &str, target| {
            let mut aliases: Vec<String> = own.iter().map(|a| a.to_string()).collect();
            aliases.extend_from_slice(alternates);
            let gate = GatePrecompute::build(&aliases)
                .with_franchise(Arc::new(graph.build(id, alternates).unwrap()));
            classify_match_detailed(title, &aliases, &gate, &target, 0, true, 0)
        };
        let first = ["Shingeki no Kyojin", "Attack on Titan"];
        let boxed = "[DBD-Raws][进击的巨人 最终季/Shingeki no Kyojin: The Final Season/進撃の巨人 The Final Season][01-28TV全集+完结篇+特典映像][1080P][BDRip][HEVC-10bit][简繁日双语外挂][FLAC][MKV](Attack on Titan The Final Season)";
        for (title, target) in [
            (boxed, SearchTarget::Episode(1)),
            (boxed, SearchTarget::Episode(25)),
            (
                "[AnimeRG] Shingeki no Kyojin (The Final Season) - 08 [1080p 10bit Dual Audio] (Attack on Titan - 67).mkv",
                SearchTarget::Episode(8),
            ),
            (
                "[Sunshine] Shingeki no Kyojin - The Final Season 1-28",
                SearchTarget::Single,
            ),
            // Dated by the year it began, for the first season's batch grab.
            (
                "Attack on Titan/Shingeki no Kyojin The Final Season/Season 4/S04 - 2020 1080p WEBRip 10bits x265-Rapta",
                SearchTarget::Single,
            ),
        ] {
            for alternates in [&[][..], &chinese] {
                match outcome(16498, &first, alternates, title, target.clone()) {
                    MatchOutcome::Rival(_, rival) => assert_eq!(rival.entry, Some(110277)),
                    other => panic!("{title} with {alternates:?}: {other:?}"),
                }
            }
        }
        // The final season's own search keeps it.
        let own = [
            "Shingeki no Kyojin: The Final Season",
            "Attack on Titan Final Season",
        ];
        for alternates in [&[][..], &chinese] {
            assert!(matches!(
                outcome(110277, &own, alternates, boxed, SearchTarget::Episode(1)),
                MatchOutcome::Matched(_, Some(_))
            ));
        }
    }

    #[test]
    fn identify_reads_an_episode_title_that_spells_a_relatives_name() {
        // The episode's own title spells a relative's name; the franchise
        // reads 30 as the sequel's absolute number (24 + 6).
        let own = vec![
            "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen".to_string(),
            "Jujutsu Kaisen".to_string(),
        ];
        let title = "[G] Jujutsu Kaisen - 30 - Shibuya Jihen (1080p)";
        let gate = GatePrecompute::build(&own).with_franchise(jjk_franchise(2));
        assert!(matches!(
            classify_match_detailed(title, &own, &gate, &SearchTarget::Episode(6), 0, false, 24),
            MatchOutcome::Matched(_, Some(_))
        ));
    }

    /// Oshi no Ko's second season, 13 episodes after 11. A pack numbered
    /// `12~20` holds its episodes 1 to 9, so it is no upgrade of 12.
    #[test]
    fn a_pack_past_the_seasons_end_holds_the_counted_on_episodes_only() {
        use crate::services::numbering::Numbering;
        let own = vec!["Oshi no Ko 2nd Season".to_string()];
        let gate = GatePrecompute::build(&own);
        let numbering = Numbering::either(11).with_own_count(Some(13));
        let held = |title: &str, numbering: Numbering| -> Vec<i32> {
            (1..=13)
                .filter(|ep| {
                    matches_target(
                        title,
                        &own,
                        &gate,
                        &SearchTarget::Episode(*ep),
                        2,
                        true,
                        numbering,
                    )
                })
                .collect()
        };
        let part = "[New-raws] Oshi No Ko S2 - 12~20 [1080p].mkv";
        assert_eq!(held(part, numbering), (1..=9).collect::<Vec<i32>>());
        let whole = "[New-raws] Oshi No Ko S2 - 12~24 [1080p] [AMZN].mkv";
        assert_eq!(held(whole, numbering), (1..=13).collect::<Vec<i32>>());
        // After a first season of 12 the range is one off.
        let off = Numbering::either(12).with_own_count(Some(13));
        assert!(held(whole, off).is_empty());
    }
}
