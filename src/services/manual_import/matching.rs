//! Series matching for the manual-import wizard: a parsed title to a
//! ranked list of AniList candidates.
//!
//! `anilist::search_anime` does the call (cache, throttle, MAL fallback).
//! This module builds the query (title plus "season N" when the files say
//! so), reranks the results by what the files know (year, file count,
//! season), and flags a weak top pick for the preview.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex_lite::Regex;

use super::parse::{split_season_marker, strip_special_marker};
use crate::services::anilist::AnimeEntry;
use crate::services::library_link::share_substantive_token;
use crate::services::release_title;

/// What a group's files say, as ranking input.
#[derive(Clone, Debug, Default)]
pub struct RankInput<'a> {
    pub title: &'a str,
    pub season: Option<i32>,
    pub year: Option<i32>,
    pub file_count: usize,
}

/// Lowercase alphanumeric words joined by single spaces, for both sides of
/// every comparison.
pub fn normalize_title(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Grouping key for "these files are the same series": the normalized
/// title, with the season folded in when the files carry one, so
/// `Show S01` and `Show S02` become two groups (AniList lists seasons
/// as separate entries).
pub fn group_key(title: &str, season: Option<i32>) -> String {
    match season {
        Some(n) if n > 1 => format!("{}|s{}", normalize_title(title), n),
        _ => normalize_title(title),
    }
}

/// A symbol of a name in one spelling. `None` for a letter, and for what
/// separates or encloses words.
///
/// An unknown symbol counts: AniList closes a title with any (`Go-toubun no
/// Hanayome ∬`), and dropping one merges two seasons.
pub fn name_mark(c: char) -> Option<char> {
    let c = match c {
        '’' | '′' => '\'',
        // The full-width forms of ASCII.
        '！'..='～' => char::from_u32(c as u32 - 0xfee0)?,
        _ => c,
    };
    let is_text = c.is_alphanumeric()
        || c.is_whitespace()
        || c.is_control()
        // Combining accents, variation selectors.
        || matches!(c, '\u{300}'..='\u{36f}' | '\u{3099}'..='\u{309a}' | '\u{fe00}'..='\u{fe0f}');
    let separates = matches!(
        c,
        '-' | '_' | '.' | ',' | ':' | ';' | '/' | '\\' | '|' | '~' | '&' | '@' | '=' | '·' | '・'
            | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '`' | '´' | '«' | '»'
            | '\u{ad}' | '\u{feff}'
            // Dashes, quotes, dots and invisible characters, then the
            // Japanese comma, brackets and dashes.
            | '\u{2000}'..='\u{201f}' | '\u{2024}'..='\u{202f}' | '‹' | '›'
            | '\u{2060}'..='\u{206f}' | '\u{3000}'..='\u{303f}'
    );
    (!is_text && !separates).then_some(c)
}

/// Whether an apostrophe opens a quotation (`'Show Season 2' Episode 9`), so
/// that one at the end closes it and is not the name's.
pub fn is_quoted(text: &str) -> bool {
    let mut before = ' ';
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if matches!(c, '\'' | '‘' | '’')
            && !before.is_alphanumeric()
            && chars.peek().is_some_and(|next| next.is_alphanumeric())
        {
            return true;
        }
        before = c;
    }
    false
}

/// The punctuation that belongs to a title's name, each run after the number
/// of words before it: `2:!!` for `New Game!!`. AniList tells some seasons
/// apart by nothing else (`WORKING!!`, `WORKING'!!`, `WORKING!!!`), and
/// [`normalize_title`] drops it.
///
/// `!` and `?` count anywhere, any other [`name_mark`] only at the end,
/// where spellings of one title rarely differ by it.
pub fn title_marks(title: &str) -> Vec<String> {
    let mut out = Vec::new();
    let quoted = is_quoted(title);
    let mut words = 0;
    let mut in_word = false;
    let mut run = String::new();
    let mut end_run = |words: usize, run: &mut String| {
        if !run.is_empty() {
            out.push(format!("{words}:{run}"));
            run.clear();
        }
    };
    for c in title.chars() {
        if c.is_alphanumeric() {
            if !in_word {
                run.retain(|m| matches!(m, '!' | '?'));
                end_run(words, &mut run);
                words += 1;
            }
            in_word = true;
        } else {
            in_word = false;
            run.extend(name_mark(c).filter(|m| *m != '\'' || !quoted));
        }
    }
    end_run(words, &mut run);
    out
}

/// Whether `title` has punctuation that no name of the entry has. A spelling
/// that leaves some out (`BanG Dream! It's MyGO`) has none.
pub fn marked_unlike(title: &str, entry: &AnimeEntry) -> bool {
    let marks = title_marks(title);
    let name = normalize_title(title);
    !marks.is_empty()
        && !title_slots(entry).any(|slot| {
            let its = title_marks(slot);
            normalize_title(slot) == name && marks.iter().all(|m| its.contains(m))
        })
}

/// True when one of the entry's names is `title`, punctuation included.
pub fn named_exactly(title: &str, entry: &AnimeEntry) -> bool {
    title_slots(entry).any(|slot| same_marked_name(title, slot))
}

/// [`same_name`], punctuation included.
fn same_marked_name(a: &str, b: &str) -> bool {
    normalize_title(a) == normalize_title(b) && title_marks(a) == title_marks(b)
}

/// Whether two years can be one show's. Sites put a show that runs over
/// New Year in either.
pub fn same_year(a: i32, b: i32) -> bool {
    (a - b).abs() <= 1
}

/// True when another of `candidates` has the name `title` and other years
/// (`Hunter x Hunter` and `Hunter x Hunter (2011)`).
pub fn has_namesake(title: &str, entry: &AnimeEntry, candidates: &[AnimeEntry]) -> bool {
    candidates.iter().any(|c| {
        let years_apart = match (c.season_year, entry.season_year) {
            (Some(a), Some(b)) => !same_year(a, b),
            _ => true,
        };
        let named = title_slots(c).any(|slot| {
            let bare = RE_TRAILING_YEAR.replace(slot, "");
            same_marked_name(&bare, title)
        });
        c.id != entry.id && years_apart && named
    })
}

/// True when one of the entry's names is `title`, whatever AniList put in
/// parentheses after it (`(TV)`, `(2011)`).
pub fn goes_by(title: &str, entry: &AnimeEntry) -> bool {
    let name = normalize_title(title);
    title_slots(entry).any(|slot| {
        normalize_title(slot) == name
            || normalize_title(&RE_TRAILING_NOTE.replace(slot, "")) == name
    })
}

/// True when one of the entry's names is `title` with season `n` after it
/// (`Jujutsu Kaisen 2nd Season`).
pub fn goes_by_season(title: &str, n: i32, entry: &AnimeEntry) -> bool {
    title_slots(entry).any(|slot| {
        let (bare, season) = split_season_marker(slot);
        season == Some(n) && normalize_title(&bare) == normalize_title(title)
    })
}

static RE_TRAILING_NOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\([^()]*\)\s*$").expect("RE_TRAILING_NOTE compiles"));

static RE_TRAILING_YEAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*\((?:19|20)\d{2}\)\s*$").expect("RE_TRAILING_YEAR compiles"));

/// The AniList search string for a group: season 2 and later append
/// "season N", which AniList's search matches against "2nd Season",
/// "Season 2" and "II" titles.
pub fn build_query(title: &str, season: Option<i32>) -> String {
    let t = title.trim();
    match season {
        Some(n) if n > 1 => format!("{t} season {n}"),
        _ => t.to_string(),
    }
}

/// Queries to try, in order, when `query` came back empty: the bare
/// title (drops the `season N` suffix), a title that kept its season
/// marker as `season N` and then without it, then the title cut at its
/// first ` - ` / `: ` subtitle separator or parenthetical. Each entry
/// is distinct from `query` and from the ones before it.
pub fn fallback_queries(title: &str, query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |q: String| {
        let q = q.trim().to_string();
        if q.len() >= 2
            && normalize_title(&q) != normalize_title(query)
            && !out
                .iter()
                .any(|o| normalize_title(o) == normalize_title(&q))
        {
            out.push(q);
        }
    };
    push(title.to_string());
    let (bare, marker) = split_season_marker(title);
    if marker.is_some() {
        push(build_query(&bare, marker));
        push(bare);
    }
    let head = title
        .split_once(" - ")
        .or_else(|| title.split_once(": "))
        .map(|(h, _)| h)
        .unwrap_or(title);
    let no_parens: String = {
        let mut depth = 0i32;
        head.chars()
            .filter(|c| {
                match c {
                    '(' | '[' => depth += 1,
                    ')' | ']' => depth = (depth - 1).max(0),
                    _ if depth == 0 => return true,
                    _ => {}
                }
                false
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    if normalize_title(&no_parens).chars().count() >= 3 {
        push(no_parens);
    }
    out
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// 0.0..=1.0 similarity of two normalized titles. One inside the other
/// scores at least 0.85, so `Frieren` and `Sousou no Frieren` are a near
/// match.
pub fn similarity(a: &str, b: &str) -> f32 {
    let na = normalize_title(a);
    let nb = normalize_title(b);
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    let ca: Vec<char> = na.chars().collect();
    let cb: Vec<char> = nb.chars().collect();
    let dist = levenshtein(&ca, &cb) as f32;
    let max_len = ca.len().max(cb.len()) as f32;
    let lev = 1.0 - dist / max_len;
    let contained = na.contains(&nb) || nb.contains(&na);
    if contained { lev.max(0.85) } else { lev }
}

fn best_slot_similarity(title: &str, entry: &AnimeEntry) -> f32 {
    [
        &entry.title_romaji,
        &entry.title_english,
        &entry.title_native,
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .map(|s| similarity(title, s))
    .fold(0.0, f32::max)
}

/// `season 2` / `2nd season` / `II` / `part 2` / trailing ` 2` in any
/// title slot.
static RE_SEASON_MARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:season\s*(\d{1,2})|(\d{1,2})(?:st|nd|rd|th)\s+season|part\s*(\d{1,2})|\s(\d{1,2})$|\s(ii|iii|iv|v|vi|vii|viii|ix|x)$)")
        .expect("RE_SEASON_MARK compiles")
});

/// Season number an AniList title advertises, if any.
pub fn season_marker(slot: &str) -> Option<i32> {
    let caps = RE_SEASON_MARK.captures(slot)?;
    for i in 1..=4 {
        if let Some(m) = caps.get(i) {
            return m.as_str().parse().ok();
        }
    }
    caps.get(5)
        .and_then(|m| release_title::roman_value(m.as_str()))
        .filter(|n| *n >= 2)
        .map(|n| n as i32)
}

fn entry_season_marker(entry: &AnimeEntry) -> Option<i32> {
    [&entry.title_romaji, &entry.title_english]
        .into_iter()
        .filter(|s| !s.is_empty())
        .find_map(|s| season_marker(s))
}

/// Combined score for one candidate. Title similarity dominates, the file
/// signals nudge, and `position` (AniList's order) only breaks ties.
pub fn score_entry(input: &RankInput<'_>, entry: &AnimeEntry, position: usize) -> f32 {
    let mut score = best_slot_similarity(input.title, entry);
    let is_movie = entry.format.eq_ignore_ascii_case("MOVIE");
    let is_series = matches!(
        entry.format.to_ascii_uppercase().as_str(),
        "TV" | "TV_SHORT" | "ONA" | "OVA" | "SPECIAL"
    );
    if input.file_count == 1 && is_movie {
        score += 0.10;
    } else if input.file_count >= 3 && is_movie {
        score -= 0.20;
    } else if input.file_count >= 3 && is_series {
        score += 0.05;
    }

    let later = |n: &i32| *n > 1;
    let want = input
        .season
        .filter(later)
        .or_else(|| season_marker(input.title).filter(later));

    // `Hunter x Hunter (2011)` is the files' own name for the show.
    if let Some(y) = input.year.filter(|_| want.is_none()) {
        let dated = normalize_title(&format!("{} {y}", input.title));
        if title_slots(entry).any(|slot| normalize_title(slot) == dated) {
            score += 1.0 - best_slot_similarity(input.title, entry);
        }
    }
    if let (Some(y), Some(sy)) = (input.year, entry.season_year) {
        match (y - sy).abs() {
            0 => score += 0.15,
            1 => score += 0.05,
            2 => {}
            // A show goes by its first season's year, and a later season
            // came out later.
            _ if want.is_some() && sy > y => {}
            _ => score -= 0.10,
        }
    }

    match (want, entry_season_marker(entry)) {
        (Some(want), Some(have)) if want == have => score += 0.15,
        (Some(_), Some(_)) => score -= 0.10,
        (Some(_), None) => score -= 0.05,
        // Files say season 1 (or nothing); an entry advertising a
        // later season is probably the wrong one.
        (None, Some(have)) if have > 1 => score -= 0.10,
        (None, _) => {}
    }

    score - 0.02 * position as f32
}

/// Reorder results by [`score_entry`], best first (stable).
///
/// When two results are the title but for its punctuation, the one spelled
/// like the files is raised above the other. It is also spared the strike
/// for a later season, since `K-ON!!` is `K-ON! Season 2` in English. A
/// season the files state decides instead.
pub fn rank_entries(input: &RankInput<'_>, entries: Vec<AnimeEntry>) -> Vec<AnimeEntry> {
    let name = normalize_title(input.title);
    let states_season = input.season.is_some_and(|n| n > 1);
    let told_apart = !states_season
        && entries.iter().any(|e| named_exactly(input.title, e))
        && entries.iter().any(|e| {
            !named_exactly(input.title, e) && title_slots(e).any(|s| normalize_title(s) == name)
        });
    let raised = |e: &AnimeEntry| {
        if !told_apart || !named_exactly(input.title, e) {
            0.0
        } else if entry_season_marker(e).is_some_and(|n| n > 1) {
            0.30
        } else {
            0.20
        }
    };
    let mut scored: Vec<(f32, usize, AnimeEntry)> = entries
        .into_iter()
        .enumerate()
        .map(|(i, e)| (score_entry(input, &e, i) + raised(&e), i, e))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().map(|(_, _, e)| e).collect()
}

/// True when the top pick deserves a "check this" flag: no substantive
/// token shared with the parsed title, or a weak best similarity.
pub fn is_low_confidence(title: &str, entry: &AnimeEntry) -> bool {
    let shares = [
        &entry.title_romaji,
        &entry.title_english,
        &entry.title_native,
    ]
    .iter()
    .any(|slot| !slot.is_empty() && share_substantive_token(title, slot));
    !shares || best_slot_similarity(title, entry) < 0.45
}

pub(super) fn title_slots(entry: &AnimeEntry) -> impl Iterator<Item = &str> {
    [
        entry.title_romaji.as_str(),
        entry.title_english.as_str(),
        entry.title_native.as_str(),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
}

/// True when the title kept a later season's marker (`Show Season 3`) and
/// the entry's names do not say that season.
pub fn lacks_stated_season(title: &str, entry: &AnimeEntry) -> bool {
    split_season_marker(title)
        .1
        .is_some_and(|n| n > 1 && !states_season(entry, n))
}

/// True when one of the entry's names says season `n`.
pub fn states_season(entry: &AnimeEntry, n: i32) -> bool {
    title_slots(entry).any(|slot| season_marker(slot) == Some(n))
}

/// True for an entry that is a show's specials by name (`Guimi Zhi Zhu
/// Specials`, `Mob Psycho 100 OVA`), so files kept as that show's specials
/// can be its episodes.
pub fn is_the_specials(entry: &AnimeEntry) -> bool {
    title_slots(entry).any(|slot| strip_special_marker(slot) != slot.trim())
}

/// A title's words, a closing season marker read as one, so
/// `Overlord Season 4` and `Overlord IV` are the same name.
fn name_words(title: &str) -> HashSet<String> {
    let (bare, season) = split_season_marker(title);
    normalize_title(&bare)
        .split(' ')
        .map(str::to_string)
        .chain(season.map(|n| format!("season {n}")))
        .collect()
}

/// True when `title` is one of `names`, word for word.
pub fn is_called<'a>(title: &str, names: impl IntoIterator<Item = &'a str>) -> bool {
    let said = name_words(title);
    names.into_iter().any(|name| name_words(name) == said)
}

/// How far `said` is from the nearest of `names`: the fewest words of it
/// that a name lacks, and the fewest words the two do not share.
fn name_gap<'a>(said: &HashSet<String>, names: impl Iterator<Item = &'a str>) -> (usize, usize) {
    let mut gap = (usize::MAX, usize::MAX);
    for name in names {
        let words = name_words(name);
        let missing = said.difference(&words).count();
        gap.0 = gap.0.min(missing);
        gap.1 = gap.1.min(missing + words.difference(said).count());
    }
    gap
}

/// True when `title` names `pick` and not the franchise's first entry: it
/// says a word the first entry is not called by, and is nearer to `pick`'s
/// name overall. Or it is `pick`'s name with punctuation the first entry's
/// lack (`NEW GAME!!`).
///
/// `first_names` holds the first entry's synonyms as well as its titles. A
/// show's name on TMDB is often only a synonym (`Case Closed` for Detective
/// Conan), and it must not pass for the special with that in its title.
pub fn names_over(title: &str, pick: &AnimeEntry, first_names: &[&str]) -> bool {
    if !title_marks(title).is_empty()
        && named_exactly(title, pick)
        && !first_names.iter().any(|name| same_marked_name(title, name))
    {
        return true;
    }
    let said = name_words(title);
    let (pick_missing, pick_apart) = name_gap(&said, title_slots(pick));
    let (first_missing, first_apart) = name_gap(&said, first_names.iter().copied());
    pick_missing < first_missing && pick_apart < first_apart
}

/// Words a subtitle can hold without naming anything: what a release calls
/// a part of the show it belongs to.
const NAMELESS_WORDS: &[&str] = &[
    "a",
    "an",
    "and",
    "arc",
    "batch",
    "bd",
    "bluray",
    "box",
    "chapter",
    "complete",
    "cour",
    "disc",
    "dvd",
    "ep",
    "episode",
    "episodes",
    "hen",
    "no",
    "oad",
    "oads",
    "of",
    "ona",
    "ova",
    "ovas",
    "part",
    "saga",
    "season",
    "seasons",
    "series",
    "sp",
    "special",
    "specials",
    "the",
    "tv",
    "uncensored",
    "uncut",
    "vol",
    "volume",
];

/// `2`, `2nd`, `S01`, `II`.
fn is_number_word(word: &str) -> bool {
    let digits = word
        .strip_prefix('s')
        .unwrap_or(word)
        .trim_end_matches(|c: char| c.is_ascii_alphabetic());
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        || release_title::roman_value(word).is_some()
}

/// True when a part of the parsed title between ` - ` or `: ` separators
/// shares no word with any of the entry's names (`Dandadan - Cast Talk`):
/// the files may be another entry of the franchise, or no episodes at all.
/// A part ending in an episode number is the last one read, since the
/// episode's own title follows it (`Monster - Chapter 74 - The Real
/// Monster`).
pub fn names_something_else(title: &str, entry: &AnimeEntry) -> bool {
    let names: Vec<String> = [
        &entry.title_romaji,
        &entry.title_english,
        &entry.title_native,
    ]
    .into_iter()
    .map(|s| normalize_title(s))
    .collect();
    let known: std::collections::HashSet<&str> = names.iter().flat_map(|n| n.split(' ')).collect();
    let joined: Vec<String> = names.iter().map(|n| n.replace(' ', "")).collect();

    let title = title.replace(": ", " - ");
    let parts: Vec<String> = title.split(" - ").map(normalize_title).collect();
    if parts.len() < 2 {
        return false;
    }
    let ends_in_episode = |part: &str| {
        let mut words = part.split(' ').rev();
        words.next().is_some_and(|w| {
            !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()) && !known.contains(w)
        }) && !matches!(words.next(), Some("season" | "part" | "cour"))
    };
    let last = parts
        .iter()
        .position(|p| ends_in_episode(p))
        .unwrap_or(parts.len() - 1);
    parts[..=last].iter().any(|part| {
        let words: Vec<&str> = part
            .split(' ')
            .filter(|w| !w.is_empty() && !NAMELESS_WORDS.contains(w) && !is_number_word(w))
            .collect();
        // `Dandadan` against `DAN DA DAN`.
        let whole = words.concat();
        !words.is_empty()
            && !words.iter().any(|w| known.contains(w))
            && !joined.iter().any(|n| n.contains(&whole))
    })
}

/// True when `title` names `pick` in full and not the show called
/// `show_names`: [`names_over`], with every word of it one of `pick`'s name.
/// `Show Picture Drama 2` is nearer to `Show 2` than to `Show` and names
/// neither.
pub fn names_only(title: &str, pick: &AnimeEntry, show_names: &[&str]) -> bool {
    name_gap(&name_words(title), title_slots(pick)).0 == 0 && names_over(title, pick, show_names)
}

/// True when `title` has no word that `other` lacks.
pub fn says_no_more(title: &str, other: &str) -> bool {
    name_words(title).is_subset(&name_words(other))
}

/// True when the two titles are the same words.
pub fn same_name(a: &str, b: &str) -> bool {
    name_words(a) == name_words(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, romaji: &str, english: &str, format: &str, year: Option<i32>) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: romaji.to_string(),
            title_english: english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: format.to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes: Some(12),
            season_year: year,
            source: "anilist".to_string(),
            average_score: None,
        }
    }

    #[test]
    fn normalize_and_group_key() {
        assert_eq!(normalize_title("Sousou no Frieren!"), "sousou no frieren");
        assert_eq!(group_key("Mob Psycho 100", Some(1)), "mob psycho 100");
        assert_eq!(group_key("Mob Psycho 100", Some(2)), "mob psycho 100|s2");
        assert_eq!(
            build_query("Mob Psycho 100", Some(2)),
            "Mob Psycho 100 season 2"
        );
        assert_eq!(build_query(" Naruto ", None), "Naruto");
    }

    #[test]
    fn fallback_queries_drop_the_season_suffix_then_the_subtitle() {
        assert_eq!(
            fallback_queries("Enen no Shouboutai", "Enen no Shouboutai season 3"),
            vec!["Enen no Shouboutai"]
        );
        assert_eq!(
            fallback_queries("Frieren - Sousou no Frieren", "Frieren - Sousou no Frieren"),
            vec!["Frieren"]
        );
        assert_eq!(
            fallback_queries("Show (2019)", "Show (2019) season 2"),
            vec!["Show (2019)", "Show"]
        );
        // Nothing left to try when the bare title IS the query.
        assert!(fallback_queries("Naruto", "Naruto").is_empty());
    }

    #[test]
    fn a_title_names_a_side_entry_only_in_full() {
        let coleus = entry(
            161802,
            "Tensei Shitara Slime Datta Ken: Coleus no Yume",
            "That Time I Got Reincarnated as a Slime: Visions of Coleus",
            "OVA",
            Some(2023),
        );
        let show = [
            "Tensei Shitara Slime Datta Ken",
            "That Time I Got Reincarnated as a Slime",
        ];
        let names = |title: &str| names_only(title, &coleus, &show);
        assert!(names("Tensei shitara Slime Datta Ken - Coleus no Yume"));
        // The show's own name, though the entry's holds it.
        assert!(!names("Tensei shitara Slime Datta Ken"));
        // More than the entry's name.
        assert!(!names(
            "Tensei shitara Slime Datta Ken - Coleus no Yume Mini"
        ));

        assert!(same_name(
            show[1],
            "That Time I Got Reincarnated as a Slime!"
        ));
        assert!(!same_name(
            "Guimi Zhi Zhu",
            "Guimi Zhi Zhu: Wu Mian Ren Pian"
        ));
        assert!(says_no_more("Show", "Show - Another Name"));
        assert!(!says_no_more("Show OVA", "Show"));
    }

    #[test]
    fn similarity_basics() {
        assert_eq!(similarity("Naruto", "NARUTO"), 1.0);
        assert!(similarity("Frieren", "Sousou no Frieren") >= 0.85);
        assert!(similarity("Naruto", "Bleach") < 0.4);
        assert_eq!(similarity("", "Bleach"), 0.0);
    }

    #[test]
    fn year_and_format_reorder_al_results() {
        // AniList returns the 1999 series first; many files dated 2011 pick
        // the 2011 entry.
        let input = RankInput {
            title: "Hunter x Hunter",
            season: None,
            year: Some(2011),
            file_count: 24,
        };
        let entries = vec![
            entry(1, "Hunter x Hunter", "Hunter x Hunter", "TV", Some(1999)),
            entry(
                2,
                "Hunter x Hunter (2011)",
                "Hunter x Hunter",
                "TV",
                Some(2011),
            ),
            entry(
                3,
                "Hunter x Hunter Movie",
                "Hunter x Hunter: Phantom Rouge",
                "MOVIE",
                Some(2013),
            ),
        ];
        let ranked = rank_entries(&input, entries);
        assert_eq!(ranked[0].id, 2);
        assert_eq!(
            ranked.last().unwrap().id,
            3,
            "movie sinks under a 24-file group"
        );
    }

    #[test]
    fn a_first_season_marker_is_no_strike_against_the_remake() {
        // AniList's order for the bare name.
        let entries = vec![
            entry(120, "Fruits Basket", "Fruits Basket", "TV", Some(2001)),
            entry(
                105334,
                "Fruits Basket: 1st Season",
                "Fruits Basket (2019)",
                "TV",
                Some(2019),
            ),
            entry(
                124194,
                "Fruits Basket: The Final",
                "Fruits Basket The Final Season",
                "TV",
                Some(2021),
            ),
            entry(
                111762,
                "Fruits Basket: 2nd Season",
                "Fruits Basket Season 2",
                "TV",
                Some(2020),
            ),
        ];
        for (season, year, want) in [
            (None, Some(2019), 105334),
            (None, Some(2001), 120),
            (None, None, 120),
            // The show's year beside a later season.
            (Some(2), Some(2019), 111762),
        ] {
            let input = RankInput {
                title: "Fruits Basket",
                season,
                year,
                file_count: 25,
            };
            let ranked = rank_entries(&input, entries.clone());
            assert_eq!(ranked[0].id, want, "{season:?} {year:?}");
        }
        let (first, remake) = (&entries[0], &entries[1]);
        assert!(has_namesake("Fruits Basket", first, &entries));
        assert!(has_namesake("Fruits Basket", remake, &entries));
        assert!(!has_namesake("Fruits Basket", first, &entries[2..]));
    }

    #[test]
    fn single_file_prefers_movie() {
        let input = RankInput {
            title: "Your Name",
            season: None,
            year: None,
            file_count: 1,
        };
        let entries = vec![
            entry(
                1,
                "Kimi no Na wa. Another Side",
                "Your Name Another Side",
                "TV",
                Some(2017),
            ),
            entry(2, "Kimi no Na wa.", "Your Name.", "MOVIE", Some(2016)),
        ];
        let ranked = rank_entries(&input, entries);
        assert_eq!(ranked[0].id, 2);
    }

    #[test]
    fn a_subtitle_no_name_holds_is_something_else() {
        let e = |romaji: &str, english: &str| entry(1, romaji, english, "TV", None);
        let dandadan = e("Dandadan", "DAN DA DAN");
        for title in [
            "DAN DA DAN - S01 Interview",
            "DAN DA DAN - Cast Visit",
            "DAN DA DAN: Cast Visit",
            "DAN DA DAN S01 - Cast Visit",
        ] {
            assert!(names_something_else(title, &dandadan), "{title}");
        }
        assert!(names_something_else(
            "Fairy Tail - 100 Years Quest",
            &e("FAIRY TAIL", "Fairy Tail")
        ));
        assert!(names_something_else(
            "Mob Psycho 100 - Cast Visit",
            &e("Mob Psycho 100", "Mob Psycho 100")
        ));

        for title in [
            "DAN DA DAN",
            "Dan-Da-Dan - Dandadan",
            "Dandadan - Season 2",
            "Dandadan - Part 2 - Vol. 3",
            "Dandadan - 2nd Season",
            "Dandadan - 05 - Cast Visit",
        ] {
            assert!(!names_something_else(title, &dandadan), "{title}");
        }
        assert!(!names_something_else(
            "Monster - Chapter 74 - The Real Monster",
            &e("MONSTER", "Monster")
        ));
        assert!(!names_something_else(
            "Bleach - Sennen Kessen-hen",
            &e(
                "BLEACH: Sennen Kessen-hen",
                "BLEACH: Thousand-Year Blood War"
            )
        ));
        assert!(!names_something_else(
            "Frieren - Beyond Journey's End",
            &e("Sousou no Frieren", "Frieren: Beyond Journey’s End")
        ));
    }

    #[test]
    fn season_marker_matching() {
        assert_eq!(season_marker("Mob Psycho 100 II"), Some(2));
        assert_eq!(season_marker("Mob Psycho 100 Season 3"), Some(3));
        assert_eq!(season_marker("Yuru Camp 2nd Season"), Some(2));
        assert_eq!(season_marker("Mob Psycho 100"), None);

        let input = RankInput {
            title: "Mob Psycho 100",
            season: Some(2),
            year: None,
            file_count: 13,
        };
        let entries = vec![
            entry(1, "Mob Psycho 100", "Mob Psycho 100", "TV", Some(2016)),
            entry(
                2,
                "Mob Psycho 100 II",
                "Mob Psycho 100 II",
                "TV",
                Some(2019),
            ),
            entry(
                3,
                "Mob Psycho 100 III",
                "Mob Psycho 100 III",
                "TV",
                Some(2022),
            ),
        ];
        let ranked = rank_entries(&input, entries);
        assert_eq!(ranked[0].id, 2);

        // Season 1 files should not pick a later season.
        let input = RankInput {
            title: "Mob Psycho 100",
            season: Some(1),
            year: None,
            file_count: 12,
        };
        let entries = vec![
            entry(
                2,
                "Mob Psycho 100 II",
                "Mob Psycho 100 II",
                "TV",
                Some(2019),
            ),
            entry(1, "Mob Psycho 100", "Mob Psycho 100", "TV", Some(2016)),
        ];
        let ranked = rank_entries(&input, entries);
        assert_eq!(ranked[0].id, 1);
    }

    #[test]
    fn a_marker_the_title_kept_ranks_its_season_first() {
        // AniList's order for the bare name: Season 4 comes sixth.
        let base = "Re:ZERO -Starting Life in Another World-";
        let entries = vec![
            entry(
                21355,
                "Re:Zero kara Hajimeru Isekai Seikatsu",
                base,
                "TV",
                Some(2016),
            ),
            entry(
                163134,
                "Re:Zero kara Hajimeru Isekai Seikatsu 3rd Season",
                &format!("{base} Season 3"),
                "TV",
                Some(2024),
            ),
            entry(
                100049,
                "Re:Zero kara Hajimeru Isekai Seikatsu OVA",
                &format!("{base} OVAs"),
                "OVA",
                Some(2018),
            ),
            entry(
                108632,
                "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
                &format!("{base} Season 2"),
                "TV",
                Some(2020),
            ),
            entry(
                219904,
                "Re:Zero kara Hajimeru Isekai Seikatsu 5th Season",
                "",
                "TV",
                None,
            ),
            entry(
                189046,
                "Re:Zero kara Hajimeru Isekai Seikatsu 4th Season",
                &format!("{base} Season 4"),
                "TV",
                Some(2026),
            ),
            entry(
                119661,
                "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2",
                &format!("{base} Season 2 Part 2"),
                "TV",
                Some(2021),
            ),
        ];
        for (title, id) in [
            ("Re ZERO Starting Life in Another World- Season 4", 189046),
            (
                "Re ZERO Starting Life in Another World Season 2 Part 2",
                119661,
            ),
            ("Re ZERO Starting Life in Another World", 21355),
        ] {
            let input = RankInput {
                title,
                season: None,
                year: None,
                file_count: 19,
            };
            assert_eq!(rank_entries(&input, entries.clone())[0].id, id, "{title}");
        }
        let first = &entries[0];
        let fourth = &entries[5];
        let title = "Re ZERO Starting Life in Another World- Season 4";
        assert!(lacks_stated_season(title, first));
        assert!(!lacks_stated_season(title, fourth));
        assert!(!lacks_stated_season(
            "Re ZERO Starting Life in Another World",
            first
        ));
    }

    #[test]
    fn a_kept_marker_has_its_own_fallback_queries() {
        assert_eq!(
            fallback_queries(
                "Kusuriya no Hitorigoto 3rd Season",
                "Kusuriya no Hitorigoto 3rd Season"
            ),
            vec!["Kusuriya no Hitorigoto season 3", "Kusuriya no Hitorigoto"]
        );
    }

    #[test]
    fn names_over_needs_a_word_the_first_entry_is_not_called_by() {
        let pick = |romaji: &str, english: &str| entry(1, romaji, english, "TV", None);
        let edgerunners_2 = pick("Cyberpunk: Edgerunners 2", "Cyberpunk: Edgerunners 2");
        let stage_1 = pick(
            "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
            "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
        );
        let jojo: &[&str] = &[
            "JoJo no Kimyou na Bouken (TV)",
            "JoJo's Bizarre Adventure (TV)",
        ];
        let overlord_4 = pick("Overlord IV", "Overlord IV");
        let nise = pick("Nisemonogatari", "Nisemonogatari");
        let second = pick(
            "Monogatari Series: Second Season",
            "Monogatari Series: Second Season",
        );
        let suspects = pick(
            "Meitantei Conan: 16 Nin no Yougisha",
            "Case Closed: 16 Suspects",
        );
        let conan: &[&str] = &["Meitantei Conan", "Detective Conan", "Case Closed"];

        for (title, pick, first, want) in [
            (
                "Cyberpunk Edgerunners 2",
                &edgerunners_2,
                &["Cyberpunk: Edgerunners"][..],
                true,
            ),
            (
                "Cyberpunk Edgerunners",
                &edgerunners_2,
                &["Cyberpunk: Edgerunners"],
                false,
            ),
            (
                "JoJo no Kimyou na Bouken - Steel Ball Run",
                &stage_1,
                jojo,
                true,
            ),
            ("JoJo's Bizarre Adventure", &stage_1, jojo, false),
            // `Season 4` and `IV` are one marker.
            ("Overlord Season 4", &overlord_4, &["Overlord"], true),
            ("Nisemonogatari", &nise, &["Bakemonogatari"], true),
            // TMDB's names for these shows, which the first entry's own
            // titles do not hold.
            ("Monogatari", &second, &["Bakemonogatari"], false),
            ("Case Closed", &suspects, conan, false),
        ] {
            assert_eq!(names_over(title, pick, first), want, "{title}");
        }
    }

    #[test]
    fn a_title_is_a_name_only_word_for_word() {
        for (title, name) in [
            ("The Ultraman", "The☆Ultraman"),
            ("Duel Masters!", "Duel Masters!"),
            (
                "Re ZERO Starting Life in Another World",
                "Re:ZERO -Starting Life in Another World-",
            ),
            ("Overlord season 4", "Overlord IV"),
        ] {
            assert!(is_called(title, ["x", name]), "{title} / {name}");
        }
        for (title, name) in [
            ("The Ultraman", "ULTRAMAN"),
            ("Saint Seiya", "Saint Seiya: The Hades Chapter - Inferno"),
            ("Shaman King", "SHAMAN KING (2021)"),
            ("Overlord", "Overlord IV"),
        ] {
            assert!(!is_called(title, [name]), "{title} / {name}");
        }
    }

    #[test]
    fn title_marks_keep_what_normalizing_drops() {
        for (title, marks) in [
            ("New Game!!", "2:!!"),
            ("Working'!!", "1:'!!"),
            ("K-ON！！", "2:!!"),
            ("Kakegurui ××", "1:××"),
            ("Gintama°", "1:°"),
            ("Love Live! Sunshine!!", "2:!3:!!"),
            // Inside a title these are separators or spelling.
            ("JoJo's Bizarre Adventure: Part 2", ""),
            ("Lucky☆Star", ""),
            ("Working!! (2010)", "1:!!"),
            // Any symbol at the end, in one spelling.
            ("Go-toubun no Hanayome ∬", "4:∬"),
            ("Saenai Heroine no Sodatekata ♭", "4:♭"),
            ("Seitokai Yakuindomo＊", "2:*"),
            ("SHOW BY ROCK!!#", "3:!!#"),
            ("Yuru Yuri Nachuyachumi!+", "3:!+"),
            ("Kaguya-sama: Love is War？", "5:?"),
            // Not what separates or encloses, and no accent.
            ("'Show'", ""),
            ("Nisekoi:", ""),
            ("Gintama.", ""),
            ("Tsukimichi -Moonlit Fantasy-", ""),
            ("Show ~Sub~ (TV)", ""),
            ("Show “Sub”…", ""),
            ("Show「Sub」", ""),
            ("Cafe\u{301}", ""),
        ] {
            assert_eq!(title_marks(title).concat(), marks, "{title}");
        }
    }

    #[test]
    fn a_name_with_some_of_the_marks_is_no_other_series() {
        let mygo = entry(1, "BanG Dream! It's MyGO!!!!!", "", "TV", None);
        assert!(!marked_unlike("BanG Dream! It's MyGO!!!!!", &mygo));
        assert!(!marked_unlike("BanG Dream! It's MyGO", &mygo));
        assert!(!marked_unlike("BanG Dream It's MyGO", &mygo));
        assert!(marked_unlike("BanG Dream! It's MyGO!!", &mygo));
        let first = entry(2, "SHOW BY ROCK!!", "Show By Rock!!", "TV", None);
        assert!(marked_unlike("SHOW BY ROCK!!#", &first));
    }

    #[test]
    fn names_apart_by_punctuation_rank_their_own_entry_first() {
        // AniList's order for each query.
        let k_on = entry(5680, "K-ON!", "K-ON!", "TV", Some(2009));
        let k_on_2 = entry(7791, "K-ON!!", "K-ON! Season 2", "TV", Some(2010));
        let gintama = entry(918, "Gintama", "Gintama", "TV", Some(2006));
        let gintama_2 = entry(9969, "Gintama'", "Gintama Season 2", "TV", Some(2011));
        for (title, season, results, want) in [
            ("K-On!!", None, [&k_on_2, &k_on], 7791),
            ("K-On!!", None, [&k_on, &k_on_2], 7791),
            ("K-On!", None, [&k_on_2, &k_on], 5680),
            // The season the files state is the better word.
            ("K-On!", Some(2), [&k_on, &k_on_2], 7791),
            ("Gintama'", None, [&gintama, &gintama_2], 9969),
            // Without the punctuation there is nothing to tell them by.
            ("K-On", None, [&k_on, &k_on_2], 5680),
        ] {
            let input = RankInput {
                title,
                season,
                year: None,
                file_count: 13,
            };
            let ranked = rank_entries(&input, results.into_iter().cloned().collect());
            assert_eq!(ranked[0].id, want, "{title} {season:?}");
        }
        assert!(names_over("K-ON!!", &k_on_2, &["K-ON!", "けいおん!"]));
        assert!(!names_over("K-ON", &k_on_2, &["K-ON!", "けいおん!"]));
        // The first entry may be called that too.
        assert!(!names_over("K-ON!!", &k_on_2, &["K-ON!", "K-ON!!"]));
    }

    #[test]
    fn low_confidence_flags_unrelated_top_hit() {
        let e = entry(1, "Bleach", "Bleach", "TV", None);
        assert!(is_low_confidence("Naruto", &e));
        let e = entry(2, "Naruto", "Naruto", "TV", None);
        assert!(!is_low_confidence("Naruto", &e));
        // Shares a token but barely resembles: still flagged.
        let e = entry(3, "Boruto: Naruto Next Generations", "", "TV", None);
        assert!(is_low_confidence("Naruto Shippuden", &e));
        // Containment counts as plausible; ranking puts such an entry
        // below the series.
        let e = entry(
            4,
            "Naruto: Shippuuden Movie 4 - The Lost Tower",
            "",
            "MOVIE",
            None,
        );
        assert!(!is_low_confidence("Naruto", &e));
    }
}
