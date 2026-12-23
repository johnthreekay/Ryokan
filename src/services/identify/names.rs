//! Names as comparable token sets.
//!
//! Both sides go through [`NameForm::of`]: an entry's titles and a
//! release's name zones. Apostrophes are deleted (`JoJo's` is `jojos`),
//! diacritics folded, a name that is wholly one bracket group keeps its
//! text (`[Oshi No Ko]`), a four-digit year becomes a year marker, and
//! season / part markers, Roman sequence numbers, generic words and lone
//! letters are removed, and a volume and its number are one word. What is
//! left are the name's distinctive tokens: Latin words and numbers, and
//! CJK runs, which are matched by containment because CJK text has no
//! word breaks.

use std::sync::LazyLock;

use regex_lite::Regex;

use crate::services::auto_search::{is_generic_title_token, sole_bracket_group};
use crate::services::release_title::{self, fold};

/// Words that say what kind of thing a name is, not which one; on top of
/// the auto-search's generic list.
const IDENTIFY_GENERIC: &[&str] = &["hen", "arc", "x", "gekijouban"];

/// Words that name a release format (`HUNTER×HUNTER OVA`, `... Movie`):
/// a name carrying one says something a title may not.
const FORMAT_WORDS: &[&str] = &[
    "ova",
    "oad",
    "ona",
    "special",
    "specials",
    "movie",
    "film",
    "gekijouban",
];

/// Ordinal words that open a season or part marker (`Second Season`,
/// `The Final Season`).
const ORDINAL_WORDS: &[&str] = &[
    "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth", "final",
];

/// A title's word for the second half of a film in two parts, or for the
/// last part of three. Behind a kanji it is another word (`放課後編`, after
/// school).
static SECOND_HALF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:kouhen|koushou|second volume)\b|(?:^|[^\x{4E00}-\x{9FFF}])後[編篇章]")
        .expect("SECOND_HALF compiles")
});

/// The same for the second part of three (not `空中編`, in the air).
static MIDDLE_PART: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:chuuhen|chuushou)\b|(?:^|[^\x{4E00}-\x{9FFF}])中[編篇章]")
        .expect("MIDDLE_PART compiles")
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct NameForm {
    /// Distinctive Latin tokens (words and numbers), in order.
    pub latin: Vec<String>,
    /// The ones of `latin` the name says again, once for each time: `re`
    /// for `Re:Re:`.
    pub repeated: Vec<String>,
    /// Lone letters. Too weak to match by, but `Dragon Ball Z` is another
    /// show than `Dragon Ball`.
    pub letters: Vec<String>,
    /// CJK runs, matched by containment.
    pub cjk: Vec<String>,
    /// A four-digit year the name carries (`Fruits Basket (2019)`).
    pub year: Option<i32>,
    /// The season the name advertises (`2nd Season`, `Season 3`, `II`).
    pub season: Option<i32>,
    /// The part of a season the name advertises (`Part 2`, `Cour 2`).
    pub part: Option<i32>,
    /// An uppercase Roman number after the first word (`Kizumonogatari
    /// II: Nekketsu-hen`, `Lupin III`): a movie series' part number.
    pub sequence: Option<i32>,
    /// The name calls its season the last (`The Final Season`).
    pub final_season: bool,
    /// The name carries a format word (`HUNTER×HUNTER OVA`).
    pub format_word: bool,
    /// Every word of the name ([`clean_words`]), what the tokens leave
    /// out included: lone letters, markers, the year. `Sailor Moon R` and
    /// `Sailor Moon S` hold the same tokens and are two names.
    pub words: Vec<String>,
}

impl NameForm {
    pub fn of(raw: &str) -> Self {
        let raw = raw.trim();
        let raw = sole_bracket_group(raw).unwrap_or(raw);
        if raw.is_empty() {
            return Self::default();
        }
        let parsed = release_title::parse(raw);
        let (season, part) = if parsed.seasons.hint_only {
            (None, parsed.seasons.part.or(parsed.season_hint()))
        } else {
            (
                release_title::season_marker(raw),
                parsed
                    .seasons
                    .part
                    .filter(|p| *p > 0 && !parsed.seasons.part_is_volume),
            )
        };
        let (text, sequence) = strip_roman_sequence(raw);
        let text = strip_cjk_markers(&fold(&text));
        let mut form = Self {
            season: season.filter(|s| *s > 0),
            part,
            sequence,
            words: clean_words(raw),
            final_season: parsed.final_season,
            ..Self::default()
        };
        let mut latin: Vec<String> = Vec::new();
        for token in tokens(&text) {
            match token {
                Token::Latin(t) => latin.push(t),
                Token::Cjk(c) => {
                    if c.chars().count() > 1 {
                        form.cjk.push(c);
                    }
                }
            }
        }
        let latin = strip_markers(join_volumes(latin));
        form.format_word = latin.iter().any(|t| FORMAT_WORDS.contains(&t.as_str()));
        for t in latin {
            if let Some(year) = as_year(&t) {
                form.year.get_or_insert(year);
                continue;
            }
            if t.chars().count() == 1 && t.chars().all(|c| c.is_alphabetic()) {
                form.letters.push(t);
                continue;
            }
            if is_generic_title_token(&t) || IDENTIFY_GENERIC.contains(&t.as_str()) {
                continue;
            }
            form.say(t);
        }
        form
    }

    fn say(&mut self, token: String) {
        if self.latin.contains(&token) {
            self.repeated.push(token);
        } else {
            self.latin.push(token);
        }
    }

    /// Every token as `split` writes it.
    pub fn respell(&mut self, split: impl FnOnce(&[String]) -> Vec<String>) {
        let mut said = std::mem::take(&mut self.latin);
        said.append(&mut self.repeated);
        for token in split(&said) {
            self.say(token);
        }
    }

    /// How often the name says a token of `latin`.
    pub fn times(&self, token: &str) -> usize {
        let is_it = |t: &&String| *t == token;
        self.latin
            .iter()
            .chain(&self.repeated)
            .filter(is_it)
            .count()
    }

    /// What the name says before its word for a second half (`Kouhen`).
    /// `part` does not have that word: most entries titled so are no film,
    /// and their releases count otherwise.
    pub fn before_second_half(&self) -> Option<String> {
        self.before(&SECOND_HALF)
    }

    /// The same for the middle part of three (`Chuuhen`).
    pub fn before_middle_part(&self) -> Option<String> {
        self.before(&MIDDLE_PART)
    }

    fn before(&self, word: &Regex) -> Option<String> {
        let name = self.words.join(" ");
        let found = word.find(&name)?;
        Some(name[..found.start()].trim_end().to_string())
    }

    /// No distinctive token at all (`The Movie`, an empty field).
    pub fn is_empty(&self) -> bool {
        self.latin.is_empty() && self.cjk.is_empty()
    }

    /// A season or part marker of 2 or more.
    pub fn sequel_marker(&self) -> Option<i32> {
        self.season
            .filter(|s| *s >= 2)
            .or(self.part.filter(|p| *p >= 2))
    }
}

/// A name that says its season, read to tell whether two are one name
/// whatever way each writes the season: `K-ON! S2`, `[Group] K-ON! Season 2
/// (2010)` and AniList's `K-ON! Season 2`. Every other word counts, which
/// [`NameForm`] doesn't keep (nothing of `K-ON!`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonName {
    words: Vec<String>,
    season: i32,
    part: Option<i32>,
}

impl SeasonName {
    /// `None` for a name that says no later season, or nothing else.
    pub fn of(raw: &str) -> Option<Self> {
        let parsed = release_title::parse(raw);
        let name = parsed.name_zones().names.into_iter().next()?;
        let season = release_title::named_season(&name).filter(|s| *s > 1)?;
        let (text, _) = strip_roman_sequence(&name);
        let words = tokens(&strip_cjk_markers(&fold(&text)))
            .into_iter()
            .map(|token| match token {
                Token::Latin(word) | Token::Cjk(word) => word,
            })
            .collect();
        let words: Vec<String> = strip_markers(words)
            .into_iter()
            .filter(|word| as_year(word).is_none())
            .collect();
        (!words.is_empty()).then_some(Self {
            words,
            season,
            part: parsed.seasons.part,
        })
    }
}

fn as_year(token: &str) -> Option<i32> {
    if token.len() != 4 || !token.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let year: i32 = token.parse().ok()?;
    (1900..=2100).contains(&year).then_some(year)
}

pub(super) fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{30FF}' // kana, including the prolonged sound mark
        | '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{AC00}'..='\u{D7AF}'
        | '\u{31F0}'..='\u{31FF}')
}

/// A name as Sonarr's `CleanSeriesTitle` compares it: folded, `&` read as
/// `and`, every run of non-alphanumerics a break, and the articles and
/// conjunctions `a` / `an` / `the` / `and` / `or` / `of` dropped unless
/// first, then the words joined. Years, numbers and season words stay, so
/// `Fruits Basket 1st Season` and `Fruits Basket` are different names, as
/// are `Ranma 1/2 (2024)` and `Ranma 1/2`.
pub(crate) fn clean_title(text: &str) -> String {
    clean_words(text).concat()
}

/// [`clean_title`] without the year AniList writes after a name several
/// shows have: `Gegege no Kitarou (1985)` and `(2018)` are one name here.
pub(super) fn undated_title(text: &str) -> String {
    let mut words = clean_words(text);
    if words.len() > 1 && words.last().is_some_and(|w| as_year(w).is_some()) {
        words.pop();
    }
    words.concat()
}

/// Whether a title's name is an entry's, word for word ([`clean_title`]) and
/// past a season tag that says nothing (`Show S01`).
pub(crate) fn is_the_name_of(title: &str, entry: &str) -> bool {
    let entry = clean_title(entry);
    let is_it = |name: &str| clean_title(name) == entry;
    !entry.is_empty() && (is_it(title) || text_before_idle_tag(title).is_some_and(is_it))
}

/// Whether a title's name is an entry's but for their seasons and years
/// ([`show_name`]): `Ranma1-2 2024 S01` and `Ranma 1/2 (2024)`.
pub(crate) fn is_the_show_of(title: &str, entry: &str) -> bool {
    let show = show_name(entry);
    !show.is_empty() && show_name(title) == show
}

/// A name without its season or part marker and its year, as one word: the
/// show, whichever of its seasons is meant (`Yuru Camp△ SEASON3` and `Yuru
/// Camp S3`).
pub(super) fn show_name(text: &str) -> String {
    let (text, _) = strip_roman_sequence(text);
    let words = tokens(&strip_cjk_markers(&fold(&text)))
        .into_iter()
        .map(|token| match token {
            Token::Latin(word) | Token::Cjk(word) => word,
        })
        .collect();
    strip_markers(words)
        .into_iter()
        .filter(|word| as_year(word).is_none())
        .collect()
}

/// [`clean_title`] with the name's `!`, `?` and apostrophes after it, in
/// order: `K-On!` and `K-On!!` clean to one name and are two seasons, as
/// are `WORKING!!`, `WORKING'!!` and `WORKING!!!`.
pub(super) fn marked_title(text: &str) -> String {
    let marks: String = text
        .chars()
        .filter_map(|c| match c {
            '!' | '！' => Some('!'),
            '?' | '？' => Some('?'),
            '\'' | '’' => Some('\''),
            _ => None,
        })
        .collect();
    clean_title(text) + &marks
}

/// The name before the disc volume a title writes after it: `Working!!!`
/// of `Working!!! - Vol 2`, and `Railgun S` of `Railgun S Volume`, where
/// the parser has read the range (`1-3`) as no part of the name.
pub(super) fn text_before_volume(name: &str) -> &str {
    static VOLUME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[\s\-:,]*\bvol(?:umes?)?[\s.]*(?:\d|$)").unwrap());
    VOLUME.find(name).map_or(name, |m| &name[..m.start()])
}

/// The name before each subtitle a title writes after a colon or a dash,
/// shortest first. A colon needs a space after it (`Re:Zero`).
pub(super) fn before_each_subtitle(title: &str) -> impl Iterator<Item = &str> {
    SUBTITLE.find_iter(title).map(|m| &title[..m.start()])
}

/// What a title writes after the last of them.
pub(super) fn last_subtitle(title: &str) -> Option<&str> {
    SUBTITLE.find_iter(title).last().map(|m| &title[m.end()..])
}

static SUBTITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":\s|：|\s[-\u{2013}\u{2014}]\s").unwrap());

/// The [`clean_title`] part of a [`marked_title`].
pub(super) fn clean_title_of_marked(marked: &str) -> &str {
    marked.trim_end_matches(['!', '?', '\''])
}

/// [`clean_title`]'s words, before they are joined.
pub(super) fn clean_words(text: &str) -> Vec<String> {
    let folded = fold(text).replace('&', " and ").replace('×', "x");
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .enumerate()
        .filter(|(i, w)| *i == 0 || !matches!(*w, "a" | "an" | "the" | "and" | "or" | "of"))
        .map(|(_, w)| w.to_string())
        .collect()
}

/// The same for a clean name's words, where the volume ends them
/// (`Railgun T Vol 8`, `Railgun T Volume 4 5`).
pub(super) fn before_volume(words: &[String]) -> &[String] {
    let numbers = words.iter().rev().take_while(|w| is_number(w)).count();
    let glued = |w: &str| w.strip_prefix("vol").is_some_and(is_number);
    match &words[..words.len() - numbers] {
        [name @ .., vol] if is_volume_word(vol) || glued(vol) => name,
        _ => words,
    }
}

/// A clean name's words on each side of a season tag that says nothing
/// the name needs: the first season's (`Railgun T S01`, `Railgun T Season
/// 1`), or one that repeats the ordinal before it (`2nd Season S2 Part
/// 2`). `1st Season` is no tag: entries are titled that way.
pub(super) fn split_at_idle_tag(words: &[String]) -> Option<(&[String], &[String])> {
    let season = |w: &str| w.parse::<u32>().ok();
    (0..words.len()).find_map(|i| {
        let (before, rest) = words.split_at(i);
        if let Some(n) = rest[0].strip_prefix('s').and_then(season) {
            let repeats = matches!(before, [.., nth, word]
                if word == "season"
                    && is_ordinal_number(nth)
                    && season(&nth[..nth.len() - 2]) == Some(n));
            return (n == 1 || repeats).then_some((before, &rest[1..]));
        }
        (rest[0] == "season" && rest.get(1).and_then(|w| season(w)) == Some(1))
            .then(|| (before, &rest[2..]))
    })
}

/// A name as written, up to the season tag [`split_at_idle_tag`] finds in
/// it, which hides marks as it hides words (`K-On!! S01`).
pub(super) fn text_before_idle_tag(text: &str) -> Option<&str> {
    let words = clean_words(text);
    let (before, _) = split_at_idle_tag(&words)?;
    text.match_indices(char::is_whitespace)
        .map(|(at, _)| &text[..at])
        .take_while(|cut| clean_words(cut).len() <= before.len())
        .last()
        .filter(|cut| clean_words(cut) == before)
}

/// [`text_before_idle_tag`] without the number it ends in, which a weekly
/// writes there for its episode and which hides the marks before it as the
/// tag does (`New Game!! 12 S01`). The number may be the name's own, so
/// this is one more reading of the name and never the only one.
pub(super) fn text_before_tagged_number(text: &str) -> Option<&str> {
    let name = text_before_idle_tag(text)?;
    let before = name.trim_end_matches(|c: char| c.is_ascii_digit());
    (is_plain_number(&name[before.len()..]) && !before.ends_with(char::is_alphanumeric))
        .then(|| before.trim_end())
}

/// The name before the Spanish word for its episodes, which the parser
/// leaves at a name's end (`Working!!! - Capitulo` of `Working!!! -
/// Capitulo 08~10`). It hides the marks as a tag does.
pub(super) fn text_before_chapter_word(text: &str) -> Option<&str> {
    let (name, word) = text.rsplit_once(char::is_whitespace)?;
    matches!(fold(word).as_str(), "capitulo" | "capitulos").then_some(name)
}

/// A word that says what kind of thing a name is and not which one: a
/// format word (`OVA`, `Specials`, `Movie`) or a generic one (`series`).
pub(super) fn says_no_entry(word: &str) -> bool {
    FORMAT_WORDS.contains(&word) || IDENTIFY_GENERIC.contains(&word) || is_generic_title_token(word)
}

/// A word for something released beside a season (`OVA`, `Movies`).
pub(super) fn is_extra(word: &str) -> bool {
    let one = word.strip_suffix('s').unwrap_or(word);
    one == "sp" || FORMAT_WORDS.contains(&one)
}

/// Whether the last word before the season tag is joined to the name
/// (`Show & OVA S01`, `Show, OVA S01`).
pub(super) fn joins_its_last_word(text: &str) -> bool {
    text_before_idle_tag(text).is_some_and(|name| {
        name.trim_end()
            .trim_end_matches(char::is_alphanumeric)
            .trim_end()
            .ends_with(['&', ','])
    })
}

/// Whether words after a season tag name what a pack holds beside the
/// season (`OVAs`, `Specials 1-6`), and no part of it (`Part 2 OVA`).
pub(super) fn are_extras(words: &[String]) -> bool {
    words.iter().any(|w| is_extra(w))
        && words
            .iter()
            .all(|w| is_extra(w) || is_number(w) || w != "part" && says_no_entry(w))
}

/// Whether a clean title ([`clean_title`]) is `name` with only words after
/// it that AniList tells namesakes apart by and a release leaves out: a
/// year (`(2019)`), a first season (`1st Season`), `(TV)`. A release that
/// writes a year (`written`) left out no other one.
pub(super) fn is_name_told_apart(name: &str, title: &str, written: Option<i32>) -> bool {
    let Some(mut rest) = title.strip_prefix(name).filter(|rest| !rest.is_empty()) else {
        return false;
    };
    while !rest.is_empty() {
        let after_year = || {
            let (year, after) = rest.split_at_checked(4)?;
            let year = as_year(year)?;
            written.is_none_or(|w| w == year).then_some(after)
        };
        let Some(after) = ["1stseason", "firstseason", "season1", "tv"]
            .iter()
            .find_map(|word| rest.strip_prefix(word))
            .or_else(after_year)
        else {
            return false;
        };
        rest = after;
    }
    true
}

/// Whether two clean titles ([`clean_title`]) are one name, give or take
/// words written after it that say what kind of thing it is and not
/// which one: `littlewitchacademia` and `littlewitchacademiatv` (AniList's
/// "(TV)", which no release writes), `show` and `showova`. `showre` and
/// `showrere` are two names.
pub(super) fn same_but_for_kind_words(a: &str, b: &str) -> bool {
    // Longest first, so `specials` is not read as `special` and an `s`.
    const KIND_WORDS: &[&str] = &[
        "gekijouban",
        "specials",
        "special",
        "movie",
        "film",
        "ova",
        "oad",
        "ona",
        "tv",
    ];
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let Some(mut rest) = long.strip_prefix(short) else {
        return false;
    };
    while !rest.is_empty() {
        let Some(after) = KIND_WORDS.iter().find_map(|word| rest.strip_prefix(word)) else {
            return false;
        };
        rest = after;
    }
    true
}

enum Token {
    Latin(String),
    Cjk(String),
}

/// Latin alphanumeric runs and CJK runs; everything else separates.
fn tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut latin = String::new();
    let mut cjk = String::new();
    let flush = |latin: &mut String, cjk: &mut String, out: &mut Vec<Token>| {
        if !latin.is_empty() {
            out.push(Token::Latin(std::mem::take(latin)));
        }
        if !cjk.is_empty() {
            out.push(Token::Cjk(std::mem::take(cjk)));
        }
    };
    for c in text.chars() {
        if is_cjk(c) {
            if !latin.is_empty() {
                out.push(Token::Latin(std::mem::take(&mut latin)));
            }
            cjk.push(c);
        } else if c.is_alphanumeric() {
            if !cjk.is_empty() {
                out.push(Token::Cjk(std::mem::take(&mut cjk)));
            }
            latin.push(c);
        } else {
            flush(&mut latin, &mut cjk, &mut out);
        }
    }
    flush(&mut latin, &mut cjk, &mut out);
    out
}

fn is_number(t: &str) -> bool {
    !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())
}

/// A number that is no year: an episode's, which says nothing of the name.
pub(super) fn is_plain_number(t: &str) -> bool {
    is_number(t) && as_year(t).is_none()
}

fn is_ordinal_number(t: &str) -> bool {
    let digits = t.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let suffix = &t[digits.len()..];
    is_number(digits) && matches!(suffix, "st" | "nd" | "rd" | "th")
}

/// `s2`, `s02`, `season2`, `cour2`, `part2`.
fn is_glued_marker(t: &str) -> bool {
    ["season", "part", "cour", "s"].iter().any(|prefix| {
        t.strip_prefix(prefix)
            .is_some_and(|rest| is_number(rest) && rest.len() <= 2)
    })
}

/// A volume, its number joined to it or not (`vol2`).
pub(super) fn is_volume(word: &str) -> bool {
    is_volume_word(word.trim_end_matches(|c: char| c.is_ascii_digit()))
}

fn is_volume_word(t: &str) -> bool {
    matches!(t, "vol" | "volume" | "volumes")
}

/// `Vol.2` and `Volume 02` as the one word `vol2`: a volume's number is
/// not a number of the name, so a first season's `Show Vol.2` does not
/// say the `2` of a sequel's `Show 2`, and a name that is a volume's own
/// (`Star Wars: Visions Volume 3`) still tells it from the others. Each
/// number after the word is another volume (`Vol. 4-5`).
fn join_volumes(tokens: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut in_volumes = false;
    for token in tokens {
        if in_volumes && is_number(&token) {
            out.pop_if(|word| is_volume_word(word));
            out.push(format!("vol{}", token.trim_start_matches('0')));
        } else {
            in_volumes = is_volume_word(&token);
            out.push(token);
        }
    }
    out
}

/// Season and part markers out of a token list: `season 2`, `2nd season`,
/// `second season`, `the final season`, `part 2`, `cour 2`, `s2`.
fn strip_markers(tokens: Vec<String>) -> Vec<String> {
    let marker_word = |t: &str| matches!(t, "season" | "seasons" | "part" | "cour");
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        let next = tokens.get(i + 1).map(String::as_str);
        if marker_word(t) {
            // `Season 2`: the number is the marker's.
            i += if next.is_some_and(is_number) { 2 } else { 1 };
            continue;
        }
        if (is_ordinal_number(t) || ORDINAL_WORDS.contains(&t)) && next.is_some_and(marker_word) {
            i += 2;
            continue;
        }
        if is_glued_marker(t) {
            i += 1;
            continue;
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

/// An uppercase Roman number (`II`..`IX`, and `I` right before a colon;
/// never `X`, which is `Hunter X Hunter`'s) after the first word is a
/// sequence number, not a word of the name.
fn strip_roman_sequence(raw: &str) -> (String, Option<i32>) {
    let mut out = String::with_capacity(raw.len());
    let mut sequence = None;
    let mut word_count = 0usize;
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_alphanumeric() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            word_count += 1;
            let before_colon = chars[i..]
                .iter()
                .find(|c| !c.is_whitespace())
                .is_some_and(|c| *c == ':');
            let roman = word
                .chars()
                .all(|c| matches!(c, 'I' | 'V' | 'X'))
                .then(|| release_title::roman_value(&word))
                .flatten()
                .filter(|n| (2..=9).contains(n) || *n == 1 && before_colon);
            if word_count > 1
                && let Some(n) = roman
            {
                sequence.get_or_insert(n as i32);
                out.push(' ');
                continue;
            }
            out.push_str(&word);
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    (out, sequence)
}

/// `第2季`, `第二期`, `第3部`, `第2クール`: CJK season markers.
fn strip_cjk_markers(text: &str) -> String {
    const NUMERALS: &str = "0123456789一二三四五六七八九十";
    const COUNTERS: &[&str] = &["季", "期", "部", "章", "クール"];
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '第' {
            let mut j = i + 1;
            while j < chars.len() && NUMERALS.contains(chars[j]) {
                j += 1;
            }
            if j > i + 1 {
                let rest: String = chars[j..].iter().collect();
                if let Some(counter) = COUNTERS.iter().find(|c| rest.starts_with(**c)) {
                    out.push(' ');
                    i = j + counter.chars().count();
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{NameForm, SeasonName, clean_title, marked_title};

    fn latin(name: &str) -> Vec<String> {
        NameForm::of(name).latin
    }

    #[test]
    fn a_name_is_one_whatever_way_its_season_is_written() {
        let second = SeasonName::of("K-ON! Season 2").unwrap();
        for same in [
            "K-ON! Season 2 (2010)",
            "K-On! S2",
            "K-On!! 2nd Season",
            "[Group] K-ON! Season 2 (BD 1080p)",
        ] {
            assert_eq!(SeasonName::of(same).as_ref(), Some(&second), "{same}");
        }
        for other in [
            "K-ON! Season 3",
            "Working!! Season 2",
            "K-ON! Season 2 Part 2",
        ] {
            assert_ne!(SeasonName::of(other).as_ref(), Some(&second), "{other}");
        }
        // No season, a first one, or nothing but the season.
        for none in ["K-ON!", "K-ON! Season 1 (2009)", "Season 2", "S02"] {
            assert_eq!(SeasonName::of(none), None, "{none}");
        }
        assert_eq!(
            SeasonName::of("Mob Psycho 100 II"),
            SeasonName::of("Mob Psycho 100 Season 2")
        );
    }

    #[test]
    fn a_name_keeps_its_distinctive_tokens() {
        assert_eq!(
            latin("JoJo no Kimyou na Bouken: Steel Ball Run"),
            ["jojo", "kimyou", "na", "bouken", "steel", "ball", "run"]
        );
        assert_eq!(
            latin("JoJo's Bizarre Adventure"),
            ["jojos", "bizarre", "adventure"]
        );
        assert_eq!(latin("[Oshi No Ko]"), ["oshi", "ko"]);
        assert_eq!(latin("HUNTER×HUNTER"), ["hunter"]);
        assert_eq!(latin("Hunter x Hunter"), ["hunter"]);
        assert_eq!(latin("Kaiju No. 8"), ["kaiju", "8"]);
        assert_eq!(latin("Pokémon"), ["pokemon"]);
        let ova = NameForm::of("HUNTER×HUNTER OVA");
        assert_eq!(
            (ova.latin.as_slice(), ova.format_word),
            (["hunter".to_string()].as_slice(), true)
        );
        assert!(!NameForm::of("HUNTER×HUNTER").format_word);
    }

    /// AniList writes the sign and a release the letter.
    #[test]
    fn a_times_sign_in_a_name_is_the_letter() {
        for (entry, release) in [
            ("SPY×FAMILY Part 2", "Spy x Family Part 2"),
            ("HUNTER×HUNTER (2011)", "Hunter X Hunter (2011)"),
            ("Kakegurui ××", "Kakegurui xx"),
        ] {
            assert_eq!(clean_title(entry), clean_title(release));
        }
        assert_ne!(clean_title("Kakegurui ××"), clean_title("Kakegurui"));
        assert_eq!(marked_title("Durarara!!×2"), marked_title("Durarara!! x2"));
    }

    #[test]
    fn markers_and_years_come_out_of_the_tokens() {
        let f = NameForm::of("Fruits Basket (2019)");
        assert_eq!(f.latin, ["fruits", "basket"]);
        assert_eq!(f.year, Some(2019));
        let f = NameForm::of("Jujutsu Kaisen 2nd Season");
        assert_eq!(f.latin, ["jujutsu", "kaisen"]);
        assert_eq!(f.season, Some(2));
        let f = NameForm::of("SPY×FAMILY Part 2");
        assert_eq!(f.latin, ["spy", "family"]);
        assert_eq!(f.part, Some(2));
        assert_eq!(f.sequel_marker(), Some(2));
        let f = NameForm::of("Shingeki no Kyojin: The Final Season");
        assert_eq!(f.latin, ["shingeki", "kyojin"]);
        let f = NameForm::of("Mob Psycho 100 II");
        assert_eq!(f.latin, ["mob", "psycho", "100"]);
        assert_eq!(f.season, Some(2));
        let f = NameForm::of("Kizumonogatari II: Nekketsu-hen");
        assert_eq!(f.latin, ["kizumonogatari", "nekketsu"]);
        assert_eq!((f.sequence, f.season), (Some(2), None));
        let f = NameForm::of("Kizumonogatari I: Tetsuketsu-hen");
        assert_eq!(f.sequence, Some(1));
        // A first word is never a sequence number, nor is `X`.
        assert_eq!(NameForm::of("I Want to Eat Your Pancreas").sequence, None);
        assert_eq!(NameForm::of("Hunter X Hunter").sequence, None);
    }

    #[test]
    fn the_word_for_a_half_is_found_in_a_title() {
        let before = |name| NameForm::of(name).before_second_half();
        for (name, show) in [
            ("Free!: the Final Stroke - Kouhen", "free final stroke"),
            (
                "Free! the Final Stroke: The Second Volume",
                "free final stroke",
            ),
            (
                "Koutetsujou no Kabaneri Soushuuhen Kouhen: Moeru Inochi",
                "koutetsujou no kabaneri soushuuhen",
            ),
            (
                "デッドデッドデーモンズデデデデデストラクション　後章",
                "デッドデッドデーモンズデデデデデストラクション",
            ),
        ] {
            assert_eq!(before(name).as_deref(), Some(show), "{name}");
        }
        for name in [
            "劇場版Fate/Grand Order -神聖円卓領域キャメロット- 後編Paladin; Agateram",
            "最終楽章 響け！ユーフォニアム後編",
            "RE:cycle of the PENGUINDRUM ［後編］ 僕は君を愛してる",
        ] {
            assert!(before(name).is_some(), "{name}");
        }
        for name in [
            "Free!: the Final Stroke - Zenpen",
            "Yuugo: Koushoujin",
            "Show Title 放課後編",
            "Show Title Volume 2",
        ] {
            assert_eq!(before(name), None, "{name}");
        }
        let middle = |name| NameForm::of(name).before_middle_part();
        assert_eq!(middle("Show Title: Chuuhen").as_deref(), Some("show title"));
        assert_eq!(middle("Show Title 中編").as_deref(), Some("show title"));
        assert_eq!(middle("Show Title 空中編"), None);
    }

    #[test]
    fn cjk_runs_are_kept_whole_without_their_markers() {
        let f = NameForm::of("進撃の巨人 Season2");
        assert_eq!(f.cjk, ["進撃の巨人"]);
        assert!(f.latin.is_empty());
        let f = NameForm::of("呪術廻戦 第2期");
        assert_eq!(f.cjk, ["呪術廻戦"]);
        assert!(f.latin.is_empty(), "{:?}", f.latin);
    }

    #[test]
    fn a_namesake_is_told_apart_by_a_year_a_first_season_or_tv() {
        let told = |name, title| super::is_name_told_apart(name, title, None);
        for title in [
            "show2019",
            "show1stseason",
            "showseason1",
            "showtv",
            "showtv2019",
        ] {
            assert!(told("show", title), "{title}");
        }
        for title in [
            "show",
            "showt",
            "showseason12",
            "show2ndseason",
            "show20199",
            "showova",
            "other2019",
        ] {
            assert!(!told("show", title), "{title}");
        }
        let written = |title| super::is_name_told_apart("show", title, Some(1981));
        assert!(written("show1981") && written("showtv"));
        assert!(!written("show2022"));
    }

    #[test]
    fn extras_after_a_season_tag_are_not_a_part_of_it() {
        let extras = |text| super::are_extras(&super::clean_words(text));
        for text in ["OVA", "+ OVAs", "Specials 1-6", "TV + Movie"] {
            assert!(extras(text), "{text}");
        }
        for text in ["", "02", "Part 2 OVA", "Stardust Crusaders", "OVA Subtitle"] {
            assert!(!extras(text), "{text}");
        }
    }

    #[test]
    fn a_name_before_its_season_tag_keeps_its_marks() {
        let before = super::text_before_idle_tag;
        assert_eq!(before("K-On!! S01"), Some("K-On!!"));
        assert_eq!(before("Show Title! Season 1 + OVA"), Some("Show Title!"));
        assert_eq!(before("K-On!!"), None);
        assert_eq!(before("K-On!! S02"), None);
        assert_eq!(before("S01 K-On!!"), None);

        let before = super::text_before_tagged_number;
        assert_eq!(before("New Game!! 12 S01"), Some("New Game!!"));
        assert_eq!(before("New Game!!12 S01"), Some("New Game!!"));
        assert_eq!(before("New Game!! S01"), None);
        assert_eq!(before("New Game!! 12"), None);
        assert_eq!(before("Show Title! 2017 S01"), None);
        assert_eq!(before("Area88 S01"), None);

        let before = super::text_before_chapter_word;
        assert_eq!(before("Working!!! - Capitulo"), Some("Working!!! -"));
        assert_eq!(before("WORKING!! CAPÍTULOS"), Some("WORKING!!"));
        assert_eq!(before("Working!!! - Capitulo Final"), None);
        assert_eq!(before("Capitulo"), None);
    }

    #[test]
    fn a_name_of_generic_words_is_empty() {
        assert!(NameForm::of("The Movie").is_empty());
        assert!(NameForm::of("").is_empty());
        assert!(NameForm::of("!!!").is_empty());
    }
}
