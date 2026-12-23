//! Step four: the ordered rules that turn tokens into a [`ParsedTitle`].
//!
//! Episode rules run in this order and the first that matches wins (the
//! order is load-bearing, see `AGENTS.md`):
//!
//! 1. `SxxEyy` tags, any depth (`(S01E03)` counts).
//! 2. The number after a ` - ` / `_-_`, when what follows it is a
//!    boundary (bracket, metadata, another dash, the end), never title
//!    text: `Series - 100 Years Quest - 05` is episode 5. A season marker
//!    right before the dash binds the season (`S2 - 04`, `IV - 13`). Past
//!    a mark of rules 3 and 4 only a number written like an episode
//!    counts: `Episode 23 - ... - 2` is 23, `Marginal#4 - ... - 05` is 5.
//! 3. `E05` / `EP05` / `Ep 05`.
//! 4. `Episode 05`, `#05`, `第05话`, `04 of 12`.
//! 5. `OVA 01` / `SP01` (a special).
//! 6. A bracketed number or range (`[03]`, `[08v2]`, `(01-12)`).
//! 7. A bare range in the title text (`01-25`, `1100-1104`).
//! 8. A season marker then a bare number (`S2 05`, `2nd Season 05`, `II 05`).
//!
//! Then two gates drop the claim: a half episode (`- 07.5`) and an extra
//! (NCOP, preview). A bare number after the title that none of these
//! place is recorded as ambiguous for series-aware readers.

use super::anchors::title_words;
use super::lexer::{Group, Kind, Lexed, Sep, Tok, lex};
use super::normalize::{fold, is_metadata, normalize};
use super::vocab::{Class, classify, is_cjk_final_season, is_crc, word_ordinal};
use super::{BesideName, ClaimRule, EpisodeClaim, ParsedTitle, Seasons};

/// An episode mark's number ([`Ctx::episode_marks`]).
struct Mark {
    /// The token holding the number.
    at: usize,
    value: i32,
    digits: usize,
}

struct Ctx<'a> {
    text: &'a [char],
    toks: &'a [Tok],
    groups: &'a [Group],
    class: Vec<Class>,
    /// Tokens no rule reads: the leading group and `{...}` notes.
    skip: Vec<bool>,
}

fn english_ordinal(lower: &str) -> bool {
    lower.ends_with("st") || lower.ends_with("nd") || lower.ends_with("rd") || lower.ends_with("th")
}

/// Largest season a range reads (`S01-S04`, `Seasons 1-3`): a range end
/// past it is not a season, and an unbounded one would expand into a
/// vector the size of the number.
const MAX_SEASON: u32 = 99;

fn is_year(value: u32, digits: u8) -> bool {
    digits == 4 && (1900..=2100).contains(&value)
}

impl Ctx<'_> {
    fn next(&self, i: usize) -> Option<usize> {
        (i + 1..self.toks.len()).find(|&j| !self.skip[j])
    }

    fn prev(&self, i: usize) -> Option<usize> {
        (0..i).rev().find(|&j| !self.skip[j])
    }

    fn num(&self, i: usize) -> Option<(u32, u8, Option<u32>)> {
        self.toks.get(i).and_then(Tok::num)
    }

    /// A number usable as an episode: up to four digits, not a year.
    fn episode_num(&self, i: usize) -> Option<u32> {
        let (value, digits, _) = self.num(i)?;
        (digits <= 4 && !is_year(value, digits)).then_some(value)
    }

    fn group(&self, id: u32) -> Option<&Group> {
        self.groups.iter().find(|g| g.id == id)
    }

    fn inner_text(&self, g: &Group) -> String {
        let start = self.toks[g.open].end;
        let end = self
            .toks
            .get(g.close)
            .map(|t| t.start)
            .unwrap_or(self.text.len());
        self.text[start..end]
            .iter()
            .collect::<String>()
            .trim()
            .to_string()
    }

    /// Tokens directly inside a bracket (any depth), skipped ones excluded.
    fn content(&self, g: &Group) -> Vec<usize> {
        (g.open + 1..g.close.min(self.toks.len()))
            .filter(|&i| !self.skip[i])
            .collect()
    }

    /// Whether token `i` marks an episode: a tag, `E05`, `OVA 01`, a dash
    /// followed by a number, or a number after `Episode`.
    fn marks_episode(&self, i: usize) -> bool {
        matches!(
            self.class[i],
            Class::Tag { .. } | Class::EpPrefix(..) | Class::SpecialNum(_)
        ) || self.toks[i].kind == Kind::SegDash
            && self.next(i).is_some_and(|n| self.episode_num(n).is_some())
            || self.episode_num(i).is_some()
                && self
                    .prev(i)
                    .is_some_and(|p| self.class[p] == Class::EpisodeWord)
    }

    /// The number an episode mark starting at token `i` writes: `Episode
    /// 02`, `Ep 8`, `E01`, `#01`.
    fn number_after_mark(&self, i: usize) -> Option<u32> {
        if let Class::EpPrefix(first, _) = self.class[i] {
            return Some(first);
        }
        let k = self.next(i)?;
        let glued_hash = self.toks[i].kind == Kind::Hash && self.toks[k].sep == Sep::None;
        if self.class[i] != Class::EpisodeWord && !glued_hash {
            return None;
        }
        self.episode_num(k)
    }

    /// The episode marks with a number before token `end`: `E23`, `Episode
    /// 23`, `#23`, `第23話`. A `#17` in running text (`#17 and #18`) is none,
    /// and neither is an `Episode 0`, which films are named.
    fn episode_marks(&self, end: usize) -> impl Iterator<Item = Mark> {
        (0..end).filter_map(|i| {
            if self.skip[i] || self.toks[i].depth > 0 || bonus_episode(self, i) {
                return None;
            }
            let (at, value) = if self.class[i] == Class::CjkOrdinal {
                let k = self.next(i)?;
                let counter = self.next(k)?;
                (self.class[counter] == Class::CjkEpisode).then_some(())?;
                (k, self.episode_num(k)?)
            } else {
                let value = self.number_after_mark(i)?;
                let at = match self.class[i] {
                    Class::EpPrefix(..) => i,
                    _ => self.next(i)?,
                };
                (at, value)
            };
            if value == 0 || self.toks[i].kind == Kind::Hash && !self.boundary_after(at) {
                return None;
            }
            let digits = self.toks[at].text.chars().filter(char::is_ascii_digit);
            Some(Mark {
                at,
                value: value as i32,
                digits: digits.count(),
            })
        })
    }

    /// Whether the number `k`, after a dash, is written like an episode for
    /// all that `mark` stands before it: zero-padded, or wider than the
    /// mark's. The mark is then likely the show's (`Marginal#4 - Kiss kara
    /// Tsukuru Big Bang - 05`, `- 12`).
    fn outweighs(&self, k: usize, mark: &Mark) -> bool {
        self.num(k)
            .is_some_and(|(_, digits, _)| usize::from(digits) > mark.digits || self.zero_padded(k))
    }

    fn zero_padded(&self, k: usize) -> bool {
        self.num(k)
            .is_some_and(|(_, digits, _)| digits >= 2 && self.toks[k].text.starts_with('0'))
    }

    /// Whether the number `k` is a figure in a title (`10% Survival Rate`,
    /// `100,000,000 Yen`, `0+2=1`), never an episode.
    fn is_figure(&self, k: usize) -> bool {
        let glued = |j: &usize| self.toks[*j].sep == Sep::None;
        self.num(k).is_some()
            && (self.in_a_sum(k)
                || self.next(k).filter(glued).is_some_and(|j| {
                    self.toks[j].text == "%"
                        || self.toks[j].kind == Kind::Comma
                            && self
                                .next(j)
                                .filter(glued)
                                .is_some_and(|m| self.toks[m].text == "000")
                }))
    }

    /// Whether the number `k` is one of a sum in one piece (`0+2=1`,
    /// `8+3=?`), which only a title holds. The equals sign tells it:
    /// `1661+1176` is a file of two episodes. The `7` of a mistyped tag
    /// (`S02E=7`) is an episode still, and so is the `01` of `8+3= 01`.
    fn in_a_sum(&self, k: usize) -> bool {
        let glued = |i: usize| self.toks[i].sep == Sep::None;
        let is = |i: usize, sign: &str| glued(i) && self.toks[i].text == sign;
        let number = |i: usize| self.num(i).is_some();
        let before = |i: usize, sign: &str| {
            let p = self.prev(i).filter(|&p| glued(i) && is(p, sign))?;
            self.prev(p).filter(|&n| number(n))
        };
        let after = |i: usize, sign: &str| {
            let p = self.next(i).filter(|&p| is(p, sign))?;
            self.next(p).filter(|&n| glued(n) && number(n))
        };
        // From any of its numbers to the last one added.
        let mut last = before(k, "=").unwrap_or(k);
        while let Some(n) = after(last, "+") {
            last = n;
        }
        number(k) && before(last, "+").is_some() && self.next(last).is_some_and(|j| is(j, "="))
    }

    /// Whether what follows token `i` ends an episode number: the end,
    /// a bracket, a dash, a separator, or a non-title word (metadata, end
    /// / special / extra / batch markers). A plain word is title text.
    fn boundary_after(&self, i: usize) -> bool {
        let Some(j) = self.next(i) else {
            return true;
        };
        match self.toks[j].kind {
            Kind::Num { .. } | Kind::Decimal { .. } | Kind::RangeOp => false,
            _ if self.is_figure(i) => false,
            Kind::Word => !matches!(
                self.class[j],
                Class::Plain
                    | Class::HalfPrefix
                    | Class::SeasonWord
                    | Class::PartWord
                    | Class::VolWord
                    | Class::Ordinal(_)
                    | Class::WordNumber(_)
                    | Class::Of
                    | Class::Collection
                    | Class::Roman(_)
                    | Class::CjkEpisode
                    | Class::CjkSeasonCounter
            ),
            _ => true,
        }
    }

    /// A range starting at the number `k`: `-` / `~` (or, in an episode
    /// slot, a spaced dash) then a larger number. Outside an episode slot
    /// a spaced range needs equal widths or a zero-padded left side, so a
    /// title's own number (`Chihayafuru 2 - 05`) is never a range start.
    fn range_after(&self, k: usize, slot: bool) -> Option<(u32, usize)> {
        let (a, a_digits, _) = self.num(k)?;
        let j = self.next(k)?;
        let op = &self.toks[j];
        let spaced = match op.kind {
            Kind::RangeOp => {
                op.sep == Sep::Space || self.toks.get(j + 1).is_some_and(|t| t.sep == Sep::Space)
            }
            Kind::SegDash if slot => true,
            _ => return None,
        };
        let m = self.next(j)?;
        let (b, b_digits, _) = self.num(m)?;
        if b <= a || is_year(b, b_digits) || is_year(a, a_digits) || b_digits > 4 {
            return None;
        }
        if spaced
            && !slot
            && a_digits != b_digits
            && !(a_digits >= 2 && self.toks[k].text.starts_with('0'))
        {
            return None;
        }
        Some(self.extend_glued(b, m))
    }

    /// `Ep. 1 to 11`, `Episodios 208 a 220`: a range written with a word,
    /// read only after an episode marker.
    fn to_range(&self, k: usize) -> Option<(u32, usize)> {
        let (a, _, _) = self.num(k)?;
        let to = self
            .next(k)
            .filter(|&w| matches!(self.toks[w].lower.as_str(), "to" | "a"))?;
        let m = self.next(to)?;
        let b = self.episode_num(m)?;
        (b > a).then_some((b, m))
    }

    /// Whether an episode word past the number `k` opens a range without
    /// that number in it. The number is then a volume's, and the range is
    /// what the volume holds (`- 06 - Arco de los Cinco del Sonido -
    /// Episodios 101-135,5`).
    fn is_a_volume_of_a_range(&self, k: usize) -> bool {
        (k + 1..self.toks.len())
            .filter(|&i| !self.skip[i] && self.class[i] == Class::EpisodeWord)
            .filter_map(|i| self.next(i))
            .any(|n| {
                let range = self.range_after(n, true).or_else(|| self.to_range(n));
                self.num(n).zip(self.num(k)).zip(range).is_some_and(
                    |(((first, ..), (number, ..)), (last, _))| !(first..=last).contains(&number),
                )
            })
    }

    /// Follows a glued run of further numbers (`01-02-03`, `S01E05-06`).
    fn extend_glued(&self, mut last: u32, mut at: usize) -> (u32, usize) {
        while let Some(op) = self.next(at)
            && self.toks[op].kind == Kind::RangeOp
            && self.toks[op].sep == Sep::None
            && let Some(n) = self.next(op)
            && let Some((v, d, _)) = self.num(n)
            && v > last
            && !is_year(v, d)
        {
            last = v;
            at = n;
        }
        (last, at)
    }

    /// The season a marker right before token `i` names: `S2`, `IV`,
    /// `Season 2`, `2nd Season`, `2.ª Temporada`, `第2季`, `TV-1`.
    fn season_marker_before(&self, i: usize) -> Option<u32> {
        let p = self.prev(i)?;
        match self.class[p] {
            Class::SeasonShort(n) | Class::Roman(n) | Class::TvSeason(n) | Class::CjkSeason(n) => {
                return Some(n);
            }
            Class::SeasonWord if !self.season_word_takes_number(p) => {
                return self.ordinal_before_season_word(p);
            }
            Class::CjkSeasonCounter => {
                let n = self.prev(p)?;
                let o = self.prev(n)?;
                if self.class[o] == Class::CjkOrdinal {
                    return self.num(n).map(|(v, _, _)| v);
                }
            }
            _ => {}
        }
        if let Some((n, _, _)) = self.num(p)
            && let Some(w) = self.prev(p)
            && self.class[w] == Class::SeasonWord
        {
            return Some(n);
        }
        None
    }

    /// A season word that takes the number after it (`Season 2`), as
    /// opposed to one closing an ordinal (`2nd Season 12`, where 12 is
    /// the episode).
    fn season_word_takes_number(&self, w: usize) -> bool {
        self.class[w] == Class::SeasonWord && self.ordinal_before_season_word(w).is_none()
    }

    /// `2nd Season`, `2a temporada`, `2.ª Temporada`, `Second Season`.
    fn ordinal_before_season_word(&self, w: usize) -> Option<u32> {
        let o = self.prev(w)?;
        match self.class[o] {
            Class::Ordinal(n) if n > 0 => Some(n),
            Class::Ordinal(0) => self.prev(o).and_then(|n| self.num(n)).map(|(v, _, _)| v),
            Class::Plain => word_ordinal(&self.toks[o].lower),
            _ => None,
        }
    }

    fn claim(&self, first: u32, last: u32, season: Option<u32>, rule: ClaimRule) -> EpisodeClaim {
        EpisodeClaim {
            season: season.map(|s| s as i32),
            first: first as i32,
            last: last as i32,
            list: Vec::new(),
            rule,
            tight: true,
            glued: true,
            opens_before_dash: false,
        }
    }

    /// The episodes listed from number `k` on: `0045 + 0048 - 0053`,
    /// `27,69,76`, `145 & 155`. `None` for one number or range alone. A
    /// count of something else (`5 + 2 OVAs`) is no part of the list.
    fn episode_list(&self, k: usize) -> Option<Vec<u32>> {
        let mut list: Vec<u32> = Vec::new();
        let mut at = k;
        loop {
            let a = self.episode_num(at)?;
            let (b, end) = self.range_after(at, true).unwrap_or((a, at));
            if b - a > super::MAX_EXPANDED_RANGE as u32 {
                return None;
            }
            list.extend(a..=b);
            let further = self
                .next(end)
                .filter(|&j| matches!(self.toks[j].kind, Kind::Comma | Kind::Plus | Kind::Amp))
                .and_then(|j| self.next(j))
                .filter(|&n| self.episode_num(n).is_some_and(|v| v > b))
                .filter(|&n| {
                    !self.next(n).is_some_and(|c| {
                        matches!(
                            self.class[c],
                            Class::Special
                                | Class::Sp
                                | Class::Extra
                                | Class::Movie
                                | Class::Movies
                        )
                    })
                });
            match further {
                Some(n) => at = n,
                None => break,
            }
        }
        // More than the one number or range it opened with.
        (at != k).then_some(list)
    }

    /// `claim` for the episodes a title lists one by one.
    fn list_claim(&self, list: Vec<u32>, season: Option<u32>, rule: ClaimRule) -> EpisodeClaim {
        let first = list.first().copied().unwrap_or_default();
        let last = list.last().copied().unwrap_or(first);
        let mut claim = self.claim(first, last, season, rule);
        claim.list = list.into_iter().map(|n| n as i32).collect();
        claim
    }

    /// Whether the range starting at number `k` is written tight: the
    /// operator glued on both sides and two digits or more each side.
    fn tight_from(&self, k: usize) -> bool {
        let Some(op) = self.next(k) else { return false };
        let Some(r) = self.next(op) else { return false };
        let digits = |t: usize| self.num(t).map(|(_, d, _)| d).unwrap_or(0);
        self.glued_from(k) && digits(k) >= 2 && digits(r) >= 2
    }

    /// Whether the operator after number `k` is glued to both numbers.
    fn glued_from(&self, k: usize) -> bool {
        let Some(op) = self.next(k) else { return false };
        let Some(r) = self.next(op) else { return false };
        self.toks[op].kind == Kind::RangeOp
            && self.toks[op].sep == Sep::None
            && self.toks[r].sep == Sep::None
    }

    /// `claim` for a range read from number `k`.
    fn range_claim(
        &self,
        k: usize,
        first: u32,
        last: u32,
        season: Option<u32>,
        rule: ClaimRule,
    ) -> EpisodeClaim {
        let mut claim = self.claim(first, last, season, rule);
        claim.tight = first == last || self.tight_from(k);
        claim.glued = first == last || self.glued_from(k);
        claim
    }
}

/// The token after the season or part marker opening at token `i`:
/// `Season 2`, `2nd Season`, `The Final Season`, `S2`, `Part 2`, `第2期`.
fn after_season_marker(toks: &[Tok], i: usize) -> Option<usize> {
    let class = |k: usize| toks.get(k).map(classify);
    let lower = |k: usize| toks.get(k).map_or("", |t| t.lower.as_str());
    let season_word = |k: usize| matches!(class(k), Some(Class::SeasonWord | Class::PartWord));
    let i = if lower(i) == "the" { i + 1 } else { i };
    match class(i)? {
        Class::SeasonShort(_) | Class::TvSeason(_) | Class::CjkSeason(_) => Some(i + 1),
        Class::SeasonWord | Class::PartWord => {
            let numbered = toks.get(i + 1)?.num().is_some()
                || matches!(class(i + 1)?, Class::WordNumber(_) | Class::Roman(_));
            numbered.then_some(i + 2)
        }
        Class::CjkOrdinal => (toks.get(i + 1)?.num().is_some()
            && matches!(lower(i + 2), "期" | "季"))
        .then_some(i + 3),
        first => {
            let ordinal = matches!(first, Class::Ordinal(_))
                || lower(i) == "final"
                || word_ordinal(lower(i)).is_some();
            (ordinal && season_word(i + 1)).then_some(i + 2)
        }
    }
}

/// Whether `text` is season or part markers and nothing else (`Season 2`,
/// `Final Season Part 2`): it says which season, never which show.
pub(super) fn is_season_words(text: &str) -> bool {
    let toks = lex(&normalize(text).text).toks;
    let mut i = 0;
    while i < toks.len() {
        let Some(next) = after_season_marker(&toks, i) else {
            return false;
        };
        i = next;
    }
    i > 0
}

/// `[Oshi No Ko] Season 2 - S01E01`: the bracket's text, and the whole
/// with the bracket's two marks taken out, when the bracket is the show's
/// own name and not a group. It is the name when only season words or a
/// bracketed year stand between it and an `SxxEyy` tag, so nothing else can
/// be. One of those words or a ` - ` before the tag is needed (`[Group]
/// S01E05` stays a group), and so is the tag (`[Group] S2 - 05`, `[Group] -
/// 05`).
fn name_out_of_brackets(text: &str, lexed: &Lexed) -> Option<(String, String)> {
    let toks = &lexed.toks;
    let open = toks.first().filter(|t| t.kind == Kind::Open('['))?;
    let g = lexed.groups.iter().find(|g| g.id == open.group)?;
    let close = toks.get(g.close)?;
    if !toks[1..g.close]
        .iter()
        .any(|t| t.is_word() && classify(t) == Class::Plain && !is_crc(&t.text))
    {
        return None;
    }
    let mut i = g.close + 1;
    let mut season_words = false;
    let mut dash = false;
    while !matches!(classify(toks.get(i)?), Class::Tag { .. }) {
        if dash {
            return None;
        }
        if let Some(next) = after_season_marker(toks, i) {
            season_words = true;
            i = next;
        } else if toks[i].kind == Kind::SegDash {
            dash = true;
            i += 1;
        } else if matches!(toks[i].kind, Kind::Open(_))
            && matches!(toks.get(i + 2)?.kind, Kind::Close(_))
            && toks[i + 1].num().is_some_and(|(v, d, _)| is_year(v, d))
        {
            i += 3;
        } else {
            return None;
        }
    }
    if !season_words && !dash {
        return None;
    }
    let inner: String = text.chars().take(close.start).skip(open.end).collect();
    let rest: String = text.chars().skip(close.end).collect();
    // `【推しの子】第2期`: glued to the name, the marker would not read.
    let gap = if toks[g.close + 1].sep == Sep::None {
        " "
    } else {
        ""
    };
    let name = inner.trim().to_string();
    let whole = format!("{name}{gap}{rest}");
    Some((name, whole))
}

pub(super) fn parse(title: &str) -> ParsedTitle {
    let mut norm = normalize(title);
    let mut lexed = lex(&norm.text);
    let mut bracketed_name = None;
    if let Some((name, text)) = name_out_of_brackets(&norm.text, &lexed) {
        lexed = lex(&text);
        norm.text = text;
        bracketed_name = Some(name);
    }
    let text: Vec<char> = norm.text.chars().collect();
    let mut class: Vec<Class> = lexed.toks.iter().map(classify).collect();
    // `3x3 Eyes`: a one-digit `NxN` that runs on into title words is the
    // name, not a tag (`Series Title 1x1`, `- 2x4 -` stay tags).
    for (i, tok) in lexed.toks.iter().enumerate() {
        if matches!(class[i], Class::Tag { .. })
            && tok.lower.starts_with(|c: char| c.is_ascii_digit())
            && tok.lower.rsplit('x').next().is_some_and(|ep| ep.len() < 2)
            && lexed
                .toks
                .get(i + 1)
                .is_some_and(|n| n.depth == tok.depth && n.is_word() && classify(n) == Class::Plain)
        {
            class[i] = Class::Plain;
        }
        // `S01E24.9`: a recap between two episodes, as `S01E07.5` is a half
        // episode. Not `.0`, a clock time (`S01E04.2-45.PM`) or a dotted
        // run (`S02E03.0.21`).
        if let Class::Tag { season, .. } = class[i]
            && tok.lower.starts_with('s')
            && tok
                .lower
                .split_once('.')
                .is_some_and(|(_, f)| matches!(f.as_bytes(), [b'1'..=b'9']))
            && lexed.toks.get(i + 1).is_none_or(|n| {
                n.kind != Kind::RangeOp && !(n.sep == Sep::Dot && n.num().is_some())
            })
        {
            class[i] = Class::HalfTag(season);
        }
        // `S01E13 5 Recap`: `S01E13.5` with its dot written as a space. Only
        // before `Recap`: an episode's own title can open with a number
        // (`S01E06 3 Beers For Batali`).
        if let Class::Tag {
            season,
            first,
            last,
            ..
        } = class[i]
            && first == last
            && let [digit, recap, ..] = &lexed.toks[i + 1..]
            && matches!(digit.sep, Sep::Space | Sep::Underscore)
            && matches!(digit.num(), Some((1..=9, 1, None)))
            && recap.lower == "recap"
        {
            class[i] = Class::HalfTag(season);
        }
        // `S01E12.5v2`, `Ep16.5A`: with its fraction split off the mark
        // looks like a whole episode's.
        if split_fraction(&lexed.toks, i) {
            match class[i] {
                Class::Tag {
                    season,
                    first,
                    last,
                    ..
                } if first == last => class[i] = Class::HalfTag(season),
                Class::EpPrefix(first, last) if first == last => class[i] = Class::HalfPrefix,
                _ => {}
            }
        }
        // `5.1x2`, `7.1x2`: two tracks of that audio layout. The lexer
        // splits the decimal before the `x`, which leaves a `1x2` tag.
        if matches!(class[i], Class::Tag { .. })
            && tok.sep == Sep::Dot
            && i > 0
            && matches!(lexed.toks[i - 1].kind, Kind::Num { digits: 1, .. })
            && matches!(tok.lower.as_bytes(), [a, b'x', b] if a.is_ascii_digit() && b.is_ascii_digit())
        {
            class[i] = Class::Meta;
        }
        // `Koi wa 10 cm Datta`: a length in the name. A disc's `Vol.1 CM`
        // or `Show 01 CM` is a commercial.
        if tok.text == "cm"
            && let [.., before, number] = &lexed.toks[..i]
            && number.num().is_some()
            && !number.text.starts_with('0')
            && let Some(after) = lexed.toks.get(i + 1)
            && [before, number, after].iter().all(|t| t.depth == tok.depth)
            && [before, after]
                .iter()
                .all(|t| t.is_word() && classify(t) == Class::Plain)
        {
            class[i] = Class::Plain;
        }
        if dual_is_the_names(&lexed.toks, &class, i) {
            class[i] = Class::Plain;
        }
    }
    let mut ctx = Ctx {
        text: &text,
        toks: &lexed.toks,
        groups: &lexed.groups,
        class,
        skip: vec![false; lexed.toks.len()],
    };
    for g in ctx.groups {
        if g.kind == '{' {
            for i in g.open..=g.close.min(ctx.toks.len() - 1) {
                ctx.skip[i] = true;
            }
        }
    }

    let mut out = ParsedTitle {
        single_file: norm.single_file,
        bracketed_name,
        ..ParsedTitle::default()
    };
    out.group = leading_group(&mut ctx);
    out.revision = revision(title);
    // The highest the title names (`(720p + 1080p)`).
    out.resolution = (0..ctx.toks.len())
        .filter(|&i| !ctx.skip[i])
        .filter_map(|i| match ctx.class[i] {
            Class::Resolution(n) => Some(n),
            _ => None,
        })
        .max();
    out.year = (0..ctx.toks.len()).filter(|&i| !ctx.skip[i]).find_map(|i| {
        let (v, d, _) = ctx.num(i)?;
        is_year(v, d).then_some(v as i32)
    });
    out.year_range = year_range(&ctx);
    out.year_span = year_span(&ctx);
    if let Some(year) = name_year(&ctx) {
        out.name_year = Some(year.first);
        out.name_year_end = year.last;
        out.name_year_after_film = year.after_film;
    }
    out.hash = ctx
        .groups
        .iter()
        .filter(|g| g.kind == '[' || g.kind == '(')
        .filter_map(|g| {
            let content = ctx.content(g);
            match content.as_slice() {
                [only] if is_crc(&ctx.toks[*only].text) => {
                    Some(ctx.toks[*only].text.to_uppercase())
                }
                _ => None,
            }
        })
        .next_back();

    out.half_episode = half_episode(&ctx);
    // `Episode 23 - The Origin of Blind Obedience - 2`: past an episode mark
    // a dash's number is the episode title's, unless it is written like an
    // episode.
    let mut by_dash = dash_claim(&ctx, false)
        .filter(|(claim, k)| claim.first != claim.last || !ctx.is_a_volume_of_a_range(*k));
    let dash_number = by_dash.as_ref().map(|(_, k)| *k);
    let mut past_mark = None;
    let mut marks = Vec::new();
    if let Some((claim, k)) = &by_dash {
        marks.extend(
            ctx.episode_marks(*k)
                .filter(|m| m.at < *k && m.value != claim.first),
        );
        if marks.iter().any(|m| !ctx.outweighs(*k, m)) {
            past_mark = by_dash.take();
        }
    }
    out.episodes = if out.half_episode {
        None
    } else {
        episode_claim(&ctx, by_dash.map(|(claim, _)| claim))
    };
    // Beside anything else the release holds, an `Ep12.5` is a note about it
    // (`OVA 01 (Ep12.5)`, `S01 + Specials 1-5 + Extra (E5.5) [BATCH]`), and
    // for the rules below a word like any other.
    if out.episodes.is_none() && marked_half(&ctx) {
        out.half_episode = true;
    } else {
        for class in ctx.class.iter_mut().filter(|c| **c == Class::HalfPrefix) {
            *class = Class::Plain;
        }
    }
    out.extra = extra(&ctx);
    if out.extra {
        out.episodes = None;
    }
    let marked = out
        .episodes
        .as_ref()
        .is_some_and(|c| matches!(c.rule, ClaimRule::EpisodePrefix | ClaimRule::EpisodeWord));
    out.dash_past_mark = past_mark.filter(|_| marked).map(|(claim, _)| claim);
    let claimed = out.episodes.as_ref().and_then(|claim| {
        let by_dash = dash_number.or_else(|| dash_claim(&ctx, true).map(|(_, k)| k));
        claimed_number(&ctx, claim, by_dash)
    });
    if let (Some(claim), Some(k)) = (&out.episodes, claimed) {
        out.earlier_numbers = numbers_before(&ctx, k, claim);
    }
    if let (Some(claim), Some(k)) = (&out.dash_past_mark, dash_number) {
        out.numbers_before_dash = numbers_before(&ctx, k, claim);
    }
    out.seasons = seasons(&ctx);
    (out.final_season, out.final_season_part) = final_season(&ctx);
    out.includes_specials = includes_specials(&ctx);
    (out.special, out.special_from_title_word) = special(&ctx, out.episodes.as_ref(), &out.seasons);
    out.tagged_special = tagged_special(&ctx, out.episodes.as_ref());
    keywords(&ctx, &mut out);
    out.only_films = only_films(&ctx, &out);
    // `[Unofficial HorribleSubs Batch]`: a batch word in the group bracket.
    if out.group.as_deref().is_some_and(|g| {
        g.split(|c: char| !c.is_alphanumeric())
            .any(|w| w.eq_ignore_ascii_case("batch"))
    }) {
        out.batch_keyword = true;
    }
    if out.episodes.is_none() && !out.half_episode {
        out.ambiguous_number = ambiguous_number(&ctx);
    }
    if out.group.is_none() {
        out.group = trailing_group(&ctx);
    }
    if out.resolution.is_none() {
        out.resolution = bare_resolution(&ctx, out.episodes.as_ref());
    }
    out.title = primary_title(&ctx);
    let main = series_title(&ctx, out.episodes.as_ref());
    out.carried_on = main.as_ref().and_then(|zone| continued_name(&ctx, zone));
    out.name_notes = name_notes(
        &ctx,
        out.group.as_deref(),
        main.as_ref().map(|zone| zone.text.as_str()),
        out.carried_on.as_deref(),
    );
    if let Some(zone) = &main {
        out.beside_name = beside_name(&ctx, zone, claimed);
        out.alternates = alternates(&ctx, zone);
    }
    out.number_before_tag = main
        .as_ref()
        .and_then(|zone| zone.stopped_at)
        .filter(|&i| ctx.num(i).is_some())
        .filter(|&i| {
            ctx.next(i)
                .is_some_and(|n| lone_first_season_tag(&ctx) == Some(n))
        })
        .map(|i| ctx.toks[i].text.clone());
    out.series_title = main.map(|zone| zone.text);
    out.fraction = loose_fraction(&ctx);
    let slot = |k| episode_slot(&ctx, k, out.episodes.as_ref(), out.ambiguous_number);
    let leading = slot(0).and_then(|_| ctx.num(0));
    let words = title_words(
        ctx.toks,
        &ctx.skip,
        &ctx.class,
        |k| marks.iter().any(|m| m.at == k),
        claimed.filter(|_| marked),
        |k| slot(k) == Some(Slot::Contested),
        |k| ctx.in_a_sum(k),
    );
    out.leading_number = leading.map(|(value, ..)| value as i32);
    out.anchor_words = words;
    out
}

/// An airing span (`[1983-1984]`, `(2019-2021)`): two ascending years
/// joined by a range dash.
fn year_range(ctx: &Ctx) -> bool {
    (0..ctx.toks.len()).any(|i| {
        if ctx.skip[i] || ctx.toks[i].kind != Kind::RangeOp {
            return false;
        }
        let year = |at: Option<usize>| at.and_then(|k| ctx.num(k)).filter(|&(v, d, _)| is_year(v, d));
        matches!((year(ctx.prev(i)), year(ctx.next(i))), (Some((a, _, _)), Some((b, _, _))) if a < b)
    })
}

/// `ParsedTitle::year_span`. Unlike [`year_range`], which makes a title a
/// pack, it reads a spaced dash too (`(2016 - 2017)`).
fn year_span(ctx: &Ctx) -> Option<(i32, i32)> {
    let year = |k: usize| {
        ctx.num(k)
            .filter(|&(value, digits, _)| is_year(value, digits))
            .map(|(value, ..)| value as i32)
    };
    let said = || (0..ctx.toks.len()).filter(|&i| !ctx.skip[i]);
    let first = said()
        .filter(|&i| matches!(ctx.toks[i].kind, Kind::RangeOp | Kind::SegDash))
        .find_map(|i| {
            let (first, last) = (year(ctx.prev(i)?)?, year(ctx.next(i)?)?);
            (first < last).then_some(first)
        })?;
    Some((first, said().filter_map(year).max()?))
}

/// The year beside a title's name, as `ParsedTitle` has it.
struct NameYear {
    /// `name_year`.
    first: i32,
    /// `name_year_end`.
    last: Option<i32>,
    /// `name_year_after_film`.
    after_film: bool,
}

/// `ParsedTitle::name_year`, and the year a span beside the name ends in
/// (`name_year_end`): the first year that stands alone, in the open
/// or in its own bracket (a span counts, `[2017 - 2023]`), right after a
/// word or number of the name, with no metadata before it. An alternate
/// name starts afresh (`Show - 01 [1080p] | Other Name (2026)`), and so
/// does one inside a bracket (`Show - 01 1080p (Other Name (2026))`).
fn name_year(ctx: &Ctx) -> Option<NameYear> {
    let year = |k: usize| {
        ctx.num(k)
            .filter(|&(value, digits, _)| is_year(value, digits))
            .map(|(value, ..)| value as i32)
    };
    let is_name = |k: usize| {
        let tok = &ctx.toks[k];
        match ctx.class[k] {
            Class::Batch | Class::Collection | Class::Extra => false,
            class if class.is_meta() => false,
            _ => tok.is_word() || tok.num().is_some() || matches!(tok.kind, Kind::Decimal { .. }),
        }
    };
    (0..ctx.toks.len()).filter(|&i| !ctx.skip[i]).find_map(|i| {
        let found = year(i)?;
        let tok = &ctx.toks[i];
        let (from, span) = match ctx.group(tok.group) {
            Some(g) => {
                let content = ctx.content(g);
                let alone = content.iter().all(|&k| {
                    year(k).is_some() || matches!(ctx.toks[k].kind, Kind::RangeOp | Kind::SegDash)
                });
                if !alone {
                    return None;
                }
                (g.open, content.len() > 1)
            }
            None => {
                // `Cyberpunk 2077 Edgerunners`, `1979.04.03`: a word of
                // the name, a date.
                let next = ctx.toks.get(i + 1);
                let goes_on = next.is_some_and(|n| {
                    n.is_word() && ctx.class[i + 1] == Class::Plain
                        || n.kind == Kind::RangeOp && year(i + 2).is_none()
                        || n.sep == Sep::Dot && n.num().is_some_and(|(_, digits, _)| digits <= 2)
                });
                if goes_on {
                    return None;
                }
                let dash = next.is_some_and(|n| matches!(n.kind, Kind::RangeOp | Kind::SegDash));
                (i, dash && year(i + 2).is_some())
            }
        };
        let inside = ctx
            .groups
            .iter()
            .filter(|g| g.open < from && from < g.close)
            .map(|g| g.open + 1)
            .max()
            .unwrap_or(0);
        let before: Vec<usize> = (inside..from)
            .rev()
            .filter(|&k| !ctx.skip[k])
            .take_while(|&k| ctx.toks[k].kind != Kind::Alt)
            .filter(|&k| {
                !matches!(
                    ctx.toks[k].kind,
                    Kind::Open(_) | Kind::Close(_) | Kind::Other
                )
            })
            .collect();
        let named = before.first().is_some_and(|&k| is_name(k))
            && !before.iter().any(|&k| ctx.class[k].is_meta());
        // What the pack holds, the last piece first.
        let mut listed = before.iter().filter_map(|&k| match ctx.class[k] {
            Class::Movie | Class::Movies => Some(true),
            Class::SeasonWord
            | Class::SeasonShort(_)
            | Class::SeasonRange(..)
            | Class::TvSeason(_)
            | Class::CjkSeason(_)
            | Class::Tag { .. }
            | Class::EpPrefix(..) => Some(false),
            _ => (ctx.toks[k].kind == Kind::RangeOp).then_some(false),
        });
        // A span starts with the first season's year (`S1-S4 + Movie 3
        // (2015-2024)`).
        let after_film = !span && listed.next() == Some(true) && listed.any(|film| !film);
        named.then_some(())?;
        let until = ctx
            .next(i)
            .filter(|&k| matches!(ctx.toks[k].kind, Kind::RangeOp | Kind::SegDash))
            .and_then(|k| ctx.next(k))
            .and_then(year)
            .filter(|last| *last > found);
        Some(NameYear {
            first: found,
            last: until,
            after_film,
        })
    })
}

/// The shared revision grammar (`media::parse_release_revision`), plus a
/// `v2` glued to a closing bracket (`[Eng-Subs]v2`), which it misses.
fn revision(title: &str) -> super::ReleaseRevision {
    let mut rev = super::file_mode::parse_release_revision(title);
    if rev.version == 1 {
        let lower = title.to_lowercase();
        // Every `]v` / `)v`, not just the first: `[Group]Vinland ... [1080p]v2`.
        let found = lower
            .match_indices("]v")
            .chain(lower.match_indices(")v"))
            .find_map(|(at, _)| {
                let rest = &lower[at + 2..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                let after = rest[digits.len()..].chars().next();
                ((1..=2).contains(&digits.len())
                    && after.is_none_or(|c| c.is_whitespace() || "._-)]".contains(c)))
                .then(|| digits.parse::<u32>().ok())
                .flatten()
            });
        if let Some(v) = found {
            rev.version = v;
        }
    }
    rev
}

// ── Group ──────────────────────────────────────────────────────────────

/// The first leading bracket that is not metadata, a number, a date or a
/// CRC: `[SubsPlease]`, `(Wonder-Subs)`, `[Naruto-Kun.Hu - UraharaShop]`.
/// Metadata brackets before it (`[BD][1080p]`, `【BDMV】`) are skipped.
fn leading_group(ctx: &mut Ctx) -> Option<String> {
    // `[BDMV][Mob Psycho 100 II][...][1080p][Vol.1-Vol.6 Fin][U2娘@Share]`:
    // a title that is all brackets and opens with a metadata one has no
    // leading group: the first bracket that is not metadata is the show's
    // name there.
    let bracket_only = ctx
        .toks
        .iter()
        .all(|t| t.depth > 0 || matches!(t.kind, Kind::Open(_) | Kind::Close(_)));
    let mut metadata_first = false;
    let mut i = 0;
    while i < ctx.toks.len() {
        let tok = &ctx.toks[i];
        let Kind::Open(kind) = tok.kind else {
            return None;
        };
        if kind == '{' {
            return None;
        }
        let g = ctx.group(tok.group)?.clone();
        if g.close >= ctx.toks.len() {
            // `[unclosed group rest`: not a group.
            return None;
        }
        let content = ctx.content(&g);
        let inner = ctx.inner_text(&g).to_lowercase();
        if is_website(&inner) {
            for j in g.open..=g.close.min(ctx.toks.len() - 1) {
                ctx.skip[j] = true;
            }
            i = g.close + 1;
            continue;
        }
        let has_word = content.iter().any(|&c| ctx.toks[c].is_word());
        let is_group = match content.first() {
            None => !ctx.inner_text(&g).is_empty(),
            Some(_) if !has_word => {
                !content
                    .iter()
                    .any(|&c| matches!(ctx.toks[c].kind, Kind::Num { .. }))
                    && !ctx.inner_text(&g).is_empty()
            }
            Some(&first) => {
                let tok = &ctx.toks[first];
                let numeric_first = matches!(tok.kind, Kind::Num { .. } | Kind::Decimal { .. });
                let all_meta = content.iter().all(|&c| {
                    !ctx.toks[c].is_word()
                        || matches!(
                            ctx.class[c],
                            Class::Resolution(_)
                                | Class::Meta
                                | Class::Movie
                                | Class::Special
                                | Class::Extra
                                | Class::Batch
                                | Class::End
                                | Class::Version(_)
                                // `[Vol.1-8 Fin]`: the discs a set holds.
                                | Class::VolWord
                        )
                });
                let crc = content.len() == 1 && is_crc(&tok.text);
                !numeric_first && !all_meta && !crc
            }
        };
        if is_group {
            if bracket_only && metadata_first {
                return None;
            }
            for j in g.open..=g.close.min(ctx.toks.len() - 1) {
                ctx.skip[j] = true;
            }
            return Some(ctx.inner_text(&g));
        }
        metadata_first = true;
        i = g.close + 1;
    }
    None
}

/// `www.Torrenting.com`, `高清剧集网发布 www.DDHDTV.com`, `TorrentS.pl`.
fn is_website(inner: &str) -> bool {
    // A group name may carry a domain (`Lilith-Raws x WitEx.io`); only a
    // `www.` or a bracket holding nothing but a domain is a website.
    inner.contains("www.")
        || (!inner.contains(char::is_whitespace)
            && inner.rsplit_once('.').is_some_and(|(name, tld)| {
                !name.is_empty()
                    && matches!(
                        tld,
                        "com"
                            | "net"
                            | "org"
                            | "pl"
                            | "tv"
                            | "io"
                            | "cc"
                            | "me"
                            | "to"
                            | "xyz"
                            | "info"
                            | "ru"
                    )
            }))
}

/// A scene-style group at the end: `x265-YURASUKA`, `H.264-VARYG`,
/// `AC3-KuroNeko`, ` -Báleygr`, `[1080p]-RTX`.
fn trailing_group(ctx: &Ctx) -> Option<String> {
    let mut found = None;
    for i in 0..ctx.toks.len() {
        let tok = &ctx.toks[i];
        if ctx.skip[i] || tok.depth > 0 {
            continue;
        }
        // `H.264-VARYG`, `WEB-DL-GROUP`, `x264-Tsundere-Raws`: the group
        // follows the longest metadata head.
        if tok.is_word() && ctx.class[i] == Class::Plain && tok.text.contains('-') {
            let split = tok
                .text
                .match_indices('-')
                .map(|(at, _)| (&tok.text[..at], &tok.text[at + 1..]))
                .rfind(|(head, _)| {
                    let head_lower = head.to_lowercase();
                    // `H.264-VARYG`, and a channel layout (`DTS-HD.MA.5.1-NAN0`).
                    matches!(
                        head_lower.as_str(),
                        "264" | "265" | "1.0" | "2.0" | "2.1" | "5.1" | "6.1" | "7.1"
                    ) || matches!(
                        classify_word(&head_lower),
                        Class::Meta | Class::Resolution(_)
                    )
                });
            // A one-letter tail is no group (`2.0-E.N.D` names `E.N.D`).
            if let Some((_, tail)) = split
                && tail.chars().count() > 1
                && classify_word(&tail.to_lowercase()) == Class::Plain
                // `DVD-Rip`, `BD-Rip`: one source word, no group.
                && !tail.eq_ignore_ascii_case("rip")
            {
                // `DVD-Rip-Group`: the group follows the source word.
                let tail = tail
                    .get(..4)
                    .filter(|head| head.eq_ignore_ascii_case("rip-"))
                    .map_or(tail, |_| &tail[4..]);
                found = Some(tail.to_string());
            }
        }
        // ` -Báleygr`, and ` -Tsundere-Raws (AMZN) (...)`, ` -NanDesuKa (CR)`:
        // only notes may follow the group.
        if tok.kind == Kind::LeadDash
            && let Some(n) = ctx.next(i)
            && ctx.toks[n].is_word()
            && ctx.class[n] == Class::Plain
            && only_brackets_after(ctx, n)
        {
            found = Some(ctx.toks[n].text.clone());
        }
    }
    if found.is_none() {
        // `DTS-HD.MA.5.1-BLURANiUM`, `..._[1080p,BluRay,x264]_-_THORA`: one
        // plain word ending the title after a dash that follows metadata.
        let last_word = (0..ctx.toks.len()).rev().find(|&j| {
            !ctx.skip[j]
                && ctx.toks[j].depth == 0
                && !matches!(ctx.toks[j].kind, Kind::Open(_) | Kind::Close(_))
        });
        if let Some(w) = last_word
            && ctx.toks[w].is_word()
            && ctx.class[w] == Class::Plain
            && only_brackets_after(ctx, w)
            && let Some(d) = ctx.prev(w)
            && (matches!(
                ctx.toks[d].kind,
                Kind::RangeOp | Kind::SegDash | Kind::LeadDash
            ) || ctx.toks[d].text == "-")
            && let Some(before) = ctx.prev(d)
        {
            let glued_to_metadata = ctx.toks[w].sep == Sep::None
                && (matches!(ctx.toks[before].kind, Kind::Decimal { .. })
                    || ctx.class[before].is_meta());
            let after_metadata_bracket = ctx.toks[d].kind == Kind::SegDash
                && matches!(ctx.toks[before].kind, Kind::Close(_))
                && ctx
                    .group(ctx.toks[before].group)
                    .is_some_and(|g| ctx.content(g).iter().any(|&c| ctx.class[c].is_meta()));
            if glued_to_metadata || after_metadata_bracket {
                found = Some(ctx.toks[w].text.clone());
            }
        }
    }
    if found.is_none() {
        // `Title - 031 - Episode Title [Lunar]`: a one-word group in the
        // last bracket; two words (`(Dual Audio)[MICO XD]`) only right
        // after another bracket. A round one (`_(BD_720p)_(Kametsu)`)
        // only right after another bracket too.
        let last = ctx.toks.len().checked_sub(1)?;
        // `[Orange-Flash]`, `(ReinForce-Tactical)`: a hyphen joins plain
        // parts, never metadata ones (`Multi-Subs`, `Dual-Audio`).
        let plain = |t: usize| {
            let text = &ctx.toks[t].text;
            ctx.toks[t].is_word()
                && ctx.class[t] == Class::Plain
                && !is_crc(text)
                && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && text.split('-').all(|part| {
                    !part.is_empty() && classify_word(&part.to_lowercase()) == Class::Plain
                })
        };
        if let Kind::Close(close @ (']' | ')')) = ctx.toks[last].kind
            && let Some(g) = ctx.group(ctx.toks[last].group)
        {
            let content = ctx.content(g);
            let after_bracket = ctx
                .prev(g.open)
                .is_some_and(|p| matches!(ctx.toks[p].kind, Kind::Close(_)));
            match content.as_slice() {
                [only]
                    if plain(*only)
                        && (close == ']'
                            || after_bracket && !is_round_note(&ctx.toks[*only].lower)) =>
                {
                    found = Some(ctx.toks[*only].text.clone())
                }
                [a, b]
                    if close == ']'
                        && after_bracket
                        && plain(*a)
                        && plain(*b)
                        && ctx.toks[*b].sep == Sep::Space =>
                {
                    found = Some(format!("{} {}", ctx.toks[*a].text, ctx.toks[*b].text));
                }
                _ => {}
            }
        }
    }
    if found.is_none() {
        found = group_before_alternate_title(ctx);
    }
    found
}

/// Whether every token after `i` is inside a bracket (notes such as
/// `(AMZN)` or `(VOSTFR, Multi-Subs)`) or there are none.
fn only_brackets_after(ctx: &Ctx, i: usize) -> bool {
    (i + 1..ctx.toks.len()).all(|j| {
        ctx.skip[j]
            || ctx.toks[j].depth > 0
            || matches!(ctx.toks[j].kind, Kind::Open(_) | Kind::Close(_))
    })
}

/// A language or edition note in a round bracket (`(Japanese)`,
/// `(Uncut)`), never a trailing group.
fn is_round_note(lower: &str) -> bool {
    matches!(
        lower,
        "japanese"
            | "english"
            | "latino"
            | "spanish"
            | "french"
            | "german"
            | "italian"
            | "portuguese"
            | "chinese"
            | "korean"
            | "russian"
            | "arabic"
            | "uncut"
            | "uncensored"
            | "censored"
            | "repack"
            | "remastered"
            | "remaster"
            | "dubbed"
            | "subbed"
            | "dub"
            | "sub"
            | "raw"
            | "final"
            | "complete"
    )
}

/// `... (1080p TVer Web-DL) [Lord Karasuma] / Detective Conan ...`: one or
/// two plain words in a square bracket that follows a metadata bracket
/// and comes right before an alternate title (` / `, ` | `).
fn group_before_alternate_title(ctx: &Ctx) -> Option<String> {
    ctx.groups.iter().filter(|g| g.kind == '[').find_map(|g| {
        let content = ctx.content(g);
        let words_ok = (1..=2).contains(&content.len())
            && content.iter().all(|&t| {
                ctx.toks[t].is_word()
                    && ctx.class[t] == Class::Plain
                    && !is_crc(&ctx.toks[t].text)
                    && ctx.toks[t].text.chars().all(|c| c.is_ascii_alphanumeric())
            });
        let after_meta = ctx.prev(g.open).is_some_and(|p| {
            matches!(ctx.toks[p].kind, Kind::Close(_))
                && ctx
                    .group(ctx.toks[p].group)
                    .is_some_and(|m| ctx.content(m).iter().any(|&t| ctx.class[t].is_meta()))
        });
        let before_alt = g.close < ctx.toks.len()
            && ctx
                .next(g.close)
                .is_some_and(|n| ctx.toks[n].kind == Kind::Alt);
        (words_ok && after_meta && before_alt).then(|| {
            content
                .iter()
                .map(|&t| ctx.toks[t].text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
    })
}

/// Whether a lone `Dual` is a word of the name (`Armitage III Dual Matrix`):
/// the name is still running before it (not in `FLAC 2.0 Dual Kira`), and
/// goes on after it ([`dual_names`]). Read as metadata it ends the name, and
/// what is left is another entry's.
fn dual_is_the_names(toks: &[Tok], class: &[Class], i: usize) -> bool {
    toks[i].lower == "dual"
        && toks[i].depth == 0
        && toks[..i].iter().zip(class).all(|(tok, class)| {
            tok.depth > 0
                || !matches!(tok.kind, Kind::Num { .. } | Kind::Decimal { .. })
                    && matches!(
                        class,
                        Class::Plain | Class::Roman(_) | Class::Of | Class::WordNumber(_)
                    )
        })
        // `Dual! Parallel Trouble Adventure`.
        && toks[i + 1..]
            .iter()
            .find(|tok| !matches!(tok.kind, Kind::Other | Kind::Colon))
            .is_some_and(|next| next.depth == 0 && next.is_word() && dual_names(&next.text))
}

/// Whether `Dual` before the word `next` is a word of a name (`Dual Matrix`)
/// and not the audio's (`Dual Audio`, `Dual Áudio`, `DUAL AAC2.0`, `DUAL
/// x264-GROUP`, `DUAL H.264`).
pub fn dual_names(next: &str) -> bool {
    let next = fold(next);
    next.starts_with(char::is_alphabetic)
        && next.chars().nth(1).is_some()
        && classify_word(&next) == Class::Plain
        && !next.split('-').any(is_metadata)
}

pub(super) fn classify_word(lower: &str) -> Class {
    lex(lower)
        .toks
        .first()
        .map(classify)
        .unwrap_or(Class::Plain)
}

// ── Episode claim ──────────────────────────────────────────────────────

fn episode_claim(ctx: &Ctx, by_dash: Option<EpisodeClaim>) -> Option<EpisodeClaim> {
    tag_claim(ctx)
        .or(by_dash)
        .or_else(|| prefix_claim(ctx))
        .or_else(|| episode_word_claim(ctx))
        .or_else(|| special_number_claim(ctx))
        .or_else(|| bracket_claim(ctx))
        .or_else(|| bare_range_claim(ctx))
        .or_else(|| marker_number_claim(ctx))
        .or_else(|| dash_claim(ctx, true).map(|(claim, _)| claim))
}

/// Whether a tag's episode run (`S01E05-06`, `S01E01E02E03`, a glued
/// `S01E05` `-06`) has two digits or more in every number.
fn tag_run_is_tight(lower: &str, ctx: &Ctx, i: usize) -> bool {
    let run = lower
        .split_once('e')
        .map(|(_, rest)| rest.trim_start_matches('p'))
        .unwrap_or_default();
    // The run ends at the first part that is not a number (`-1080p`).
    let inner = run
        .split(['-', 'e'])
        .filter(|p| !p.is_empty())
        .map(|p| p.split('v').next().unwrap_or(p))
        .take_while(|p| p.bytes().all(|b| b.is_ascii_digit()))
        .all(|p| p.len() >= 2);
    let glued = match ctx.next(i) {
        Some(op) if ctx.toks[op].kind == Kind::RangeOp && ctx.toks[op].sep == Sep::None => ctx
            .next(op)
            .and_then(|r| ctx.num(r))
            .is_none_or(|(_, d, _)| d >= 2),
        _ => true,
    };
    inner && glued
}

/// `(S01E17 S01E18 S01E19)`: a disc volume listing what it holds, one tag
/// for each episode. Read from the first tag, which ends at token `end`,
/// for as long as the next tag follows directly, names the same season and
/// counts up. A tag further on, in a bracket of its own or of another
/// season is another numbering of the same episode.
fn listed_tags(ctx: &Ctx, end: usize, season: u32, first: u32, last: u32) -> Option<Vec<u32>> {
    let mut list: Vec<u32> = (first..=last).collect();
    let mut top = last;
    let mut at = end;
    while let Some(mut n) = ctx.next(at) {
        if matches!(ctx.toks[n].kind, Kind::Comma | Kind::Plus | Kind::Amp) {
            let Some(after) = ctx.next(n) else { break };
            n = after;
        }
        match ctx.class[n] {
            Class::Tag {
                season: s,
                first: a,
                last: b,
                ..
            } if s == season && a > top => {
                let (b, tail) = ctx.extend_glued(b, n);
                list.extend(a..=b);
                top = b;
                at = tail;
            }
            _ => break,
        }
    }
    (top > last).then_some(list)
}

/// `S01 (hchcsen fixed E21)`, `(Season 1,2,3 & Fixed S03E05,S03E06)`,
/// `01-08 END (Corrected ep 7)`: an episode a pack's note says was mended.
/// It names no episode of its own: the season or range before it is what
/// the release holds.
fn mended_episode(ctx: &Ctx, i: usize) -> bool {
    if ctx.toks[i].depth == 0 {
        return false;
    }
    let mut at = i;
    while let Some(p) = ctx.prev(at) {
        let listed = matches!(
            ctx.class[p],
            Class::Tag { .. } | Class::EpPrefix(..) | Class::EpisodeWord
        ) || matches!(ctx.toks[p].kind, Kind::Comma | Kind::Plus | Kind::Amp);
        if !listed {
            let mended = matches!(
                ctx.toks[p].lower.as_str(),
                "fixed" | "fix" | "corrected" | "patched"
            );
            let a_pack = |k: usize| match ctx.class[k] {
                Class::Batch => true,
                Class::SeasonShort(_)
                | Class::SeasonRange(..)
                | Class::SeasonWord
                | Class::CjkSeason(_) => k < p,
                _ => false,
            };
            return mended
                && ((0..ctx.toks.len()).any(|k| !ctx.skip[k] && a_pack(k))
                    || bracket_claim(ctx)
                        .or_else(|| bare_range_claim(ctx))
                        .is_some_and(|c| c.spans_several()));
        }
        at = p;
    }
    false
}

fn tag_claim(ctx: &Ctx) -> Option<EpisodeClaim> {
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] || mended_episode(ctx, i) {
            continue;
        }
        match ctx.class[i] {
            Class::Tag {
                season,
                first,
                last,
                ..
            } => {
                let (last, end) = ctx.extend_glued(last, i);
                if let Some(list) = listed_tags(ctx, end, season, first, last) {
                    return Some(ctx.list_claim(list, Some(season), ClaimRule::Tag));
                }
                let mut claim = ctx.claim(first, last, Some(season), ClaimRule::Tag);
                claim.tight = first == last || tag_run_is_tight(&ctx.toks[i].lower, ctx, i);
                return Some(claim);
            }
            // `S01 E05`, `S01 E27-E51`, `S6.E1-E2`, `S01.E.01`.
            Class::SeasonShort(season) => {
                if let Some(n) = ctx.next(i)
                    && matches!(ctx.toks[n].sep, Sep::Space | Sep::Dot)
                {
                    if let Class::EpPrefix(first, last) = ctx.class[n] {
                        let (last, _) = ctx.extend_glued(last, n);
                        return Some(ctx.claim(first, last, Some(season), ClaimRule::Tag));
                    }
                    if matches!(ctx.toks[n].lower.as_str(), "e" | "ep")
                        && let Some(k) = ctx.next(n)
                        && let Some(a) = ctx.episode_num(k)
                    {
                        // `Qin's Moon S6 ep 1-6`.
                        let last = ctx
                            .range_after(k, false)
                            .or_else(|| ctx.to_range(k))
                            .map_or(a, |(b, _)| b);
                        return Some(ctx.range_claim(k, a, last, Some(season), ClaimRule::Tag));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether the title text before a padded number can end at token `w`, so
/// that the number opens a range (`Show 01 - 12`): a word, a bracket or
/// mark that closes the name (`Show (TV) 01 - 26`, `K-On!! 01 - 26`), or
/// the number of a name or a marker (`Season 2 01 - 12`). Not a word that
/// takes the number itself (`Season 02 - 05`).
fn ends_before_a_range(ctx: &Ctx, w: usize) -> bool {
    match ctx.toks[w].kind {
        Kind::Word => match ctx.class[w] {
            Class::SeasonWord => !ctx.season_word_takes_number(w),
            Class::PartWord | Class::VolWord | Class::EpisodeWord => false,
            _ => true,
        },
        Kind::Num { .. } | Kind::Close(_) | Kind::Other => true,
        _ => false,
    }
}

/// The number after a ` - `, or (`glued`) after the hyphen of
/// `Series_Title-01`, and its token. A glued one is the episode only when
/// nothing else in the title is: `ep08 PG-13` is 8, `1080p CRF-16` names
/// none.
fn dash_claim(ctx: &Ctx, glued: bool) -> Option<(EpisodeClaim, usize)> {
    for d in 0..ctx.toks.len() {
        // `Hunter X hunter 1999 -02- Encounter`: a number between two glued
        // dashes is the dash's episode.
        if !glued
            && !ctx.skip[d]
            && ctx.toks[d].kind == Kind::LeadDash
            && ctx.toks[d].depth == 0
            && let Some(k) = ctx.next(d)
            && ctx.toks[k].sep == Sep::None
            && let Some(a) = ctx.episode_num(k)
            && let Some(c) = ctx.next(k)
            && ctx.toks[c].text == "-"
            && ctx.toks[c].sep == Sep::None
            && ctx.next(c).is_none_or(|w| ctx.toks[w].sep != Sep::None)
        {
            return Some((
                ctx.claim(a, a, ctx.season_marker_before(d), ClaimRule::Dash),
                k,
            ));
        }
        if ctx.skip[d] || ctx.toks[d].kind != Kind::SegDash || ctx.toks[d].depth > 0 {
            continue;
        }
        let Some(k) = ctx.next(d) else { continue };
        let word_before = ctx.toks[d].sep == Sep::None
            && ctx.toks[k].sep == Sep::None
            && ctx.prev(d).is_some_and(|p| ctx.toks[p].is_word());
        if word_before != glued || glued && ctx.prev(d).is_some_and(|p| ctx.class[p].is_meta()) {
            continue;
        }
        // `Epi 1 - 4`, `OVA 01 - 04`: the right end of a marked range, not a
        // dash episode.
        if let Some(p) = ctx.prev(d)
            && ctx.num(p).is_some()
            && let Some(w) = ctx.prev(p)
            && (ctx.class[w] == Class::EpisodeWord || special_range(ctx, w, p, k))
        {
            continue;
        }
        let Some(a) = ctx.episode_num(k) else {
            continue;
        };
        let season = ctx.season_marker_before(d);
        if let Some((b, m)) = ctx.range_after(k, true)
            && (ctx.boundary_after(m)
                || ctx.tight_from(k)
                    && ctx
                        .next(m)
                        .is_some_and(|w| ctx.toks[w].is_word() && ctx.class[w] == Class::Plain))
        {
            // `Show - 1-5 - 07 Title`: a digit pair in the episode title;
            // the next dash holds the episode.
            // `- 01-13 - 2 Cours` is a range: the later number needs a
            // boundary or two digits.
            let later_episode = ctx
                .next(m)
                .filter(|&d2| ctx.toks[d2].kind == Kind::SegDash)
                .and_then(|d2| ctx.next(d2))
                .filter(|&e| {
                    ctx.boundary_after(e) || ctx.num(e).is_some_and(|(_, digits, _)| digits >= 2)
                })
                .and_then(|e| ctx.episode_num(e));
            if let Some(e) = later_episode {
                return Some((ctx.claim(e, e, season, ClaimRule::Dash), k));
            }
            // `- 05-06 The Title`: a range written tight is one even
            // before episode-title words.
            return Some((ctx.range_claim(k, a, b, season, ClaimRule::Dash), k));
        }
        // `Vol 01 - 06`: volumes, not an episode.
        if ctx
            .prev(d)
            .and_then(|p| ctx.prev(p))
            .is_some_and(|w| ctx.class[w] == Class::VolWord)
        {
            continue;
        }
        // `Chihayafuru S3 - 23 Like a Boatsman Adrift`: after a season
        // marker the dash's number is the episode, before its title too.
        let marked_slot = season.is_some() && ctx.num(k).is_some_and(|(_, digits, _)| digits >= 2);
        if ctx.boundary_after(k) || marked_slot {
            // `Show 01 - 119 [Batch]`: a zero-padded number before the
            // dash opens a range (a title's own `2` or `100` never does).
            // `Digimon Adventure 02 - 25` reads as one too, until the
            // series' names are asked (`ParsedTitle::is_one_episode_of`).
            if let Some(p) = ctx.prev(d)
                && let Some((left, digits, _)) = ctx.num(p)
                && digits >= 2
                && ctx.toks[p].text.starts_with('0')
                && left >= 1
                && left < a
                // `Cyborg 009 - 12`: a padded title number is wider than
                // the episode after it.
                && ctx.num(k).is_some_and(|(_, a_digits, _)| digits <= a_digits)
                && ctx.prev(p).is_some_and(|w| ends_before_a_range(ctx, w))
            {
                let mut claim = ctx.claim(left, a, season, ClaimRule::Dash);
                claim.tight = false;
                claim.glued = false;
                claim.opens_before_dash = true;
                return Some((claim, k));
            }
            return Some((ctx.claim(a, a, season, ClaimRule::Dash), k));
        }
    }
    None
}

/// Whether the special marker `w` numbers a range from `left` to `right`
/// across a spaced dash (`OVA 01 - 04`). `Special 7 - 08` is a show and its
/// episode, so the widths match or the left number is padded.
fn special_range(ctx: &Ctx, w: usize, left: usize, right: usize) -> bool {
    matches!(ctx.class[w], Class::Special | Class::Sp)
        && !after_plus(ctx, w)
        && ctx.toks[w].depth == ctx.toks[left].depth
        && matches!((ctx.num(left), ctx.num(right)), (Some((a, a_digits, _)), Some((b, b_digits, _)))
            if a < b && (a_digits == b_digits || ctx.toks[left].text.starts_with('0')))
}

fn prefix_claim(ctx: &Ctx) -> Option<EpisodeClaim> {
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] || bonus_episode(ctx, i) || mended_episode(ctx, i) {
            continue;
        }
        if let Class::EpPrefix(first, last) = ctx.class[i] {
            let (last, _) = ctx.extend_glued(last, i);
            return Some(ctx.claim(
                first,
                last,
                ctx.season_marker_before(i),
                ClaimRule::EpisodePrefix,
            ));
        }
        if ctx.class[i] == Class::EpisodeWord
            && matches!(ctx.toks[i].lower.as_str(), "ep" | "epi" | "eps")
        {
            let mut k = ctx.next(i)?;
            // `Ep: 05`, `Ep-04 Blood Line Fever`.
            if ctx.toks[k].kind == Kind::Colon
                || ctx.toks[k].kind == Kind::SegDash && ctx.toks[k].sep == Sep::None
            {
                k = ctx.next(k)?;
            }
            if let Some(a) = ctx.episode_num(k) {
                if let Some(list) = ctx.episode_list(k) {
                    return Some(ctx.list_claim(
                        list,
                        ctx.season_marker_before(i),
                        ClaimRule::EpisodePrefix,
                    ));
                }
                let last = ctx
                    .range_after(k, true)
                    .or_else(|| ctx.to_range(k))
                    .map_or(a, |(b, _)| b);
                return Some(ctx.range_claim(
                    k,
                    a,
                    last,
                    ctx.season_marker_before(i),
                    ClaimRule::EpisodePrefix,
                ));
            }
        }
    }
    None
}

fn episode_word_claim(ctx: &Ctx) -> Option<EpisodeClaim> {
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        let tok = &ctx.toks[i];
        if ctx.class[i] == Class::EpisodeWord && !matches!(tok.lower.as_str(), "ep" | "epi" | "eps")
        {
            if bonus_episode(ctx, i) || mended_episode(ctx, i) {
                continue;
            }
            // `OVA 03 - Strong World Episode 0`: an earlier special's number
            // is the release's.
            if (0..i).any(|j| {
                !ctx.skip[j]
                    && (matches!(ctx.class[j], Class::SpecialNum(_))
                        || matches!(ctx.class[j], Class::Special | Class::Sp)
                            && ctx.next(j).is_some_and(|n| ctx.num(n).is_some()))
            }) {
                continue;
            }
            let Some(k) = ctx.next(i) else { continue };
            let Some(a) = ctx.episode_num(k) else {
                continue;
            };
            if let Some(list) = ctx.episode_list(k) {
                return Some(ctx.list_claim(
                    list,
                    ctx.season_marker_before(i),
                    ClaimRule::EpisodeWord,
                ));
            }
            let last = ctx
                .range_after(k, true)
                .or_else(|| ctx.to_range(k))
                .map_or(a, |(b, _)| b);
            return Some(ctx.range_claim(
                k,
                a,
                last,
                ctx.season_marker_before(i),
                ClaimRule::EpisodeWord,
            ));
        }
        // `#957`.
        if tok.kind == Kind::Hash
            && let Some(k) = ctx.next(i)
            && ctx.toks[k].sep == Sep::None
            && let Some(a) = ctx.episode_num(k)
        {
            return Some(ctx.claim(a, a, None, ClaimRule::EpisodeWord));
        }
        // `第05话`, `第01-12话`.
        if ctx.class[i] == Class::CjkOrdinal
            && let Some(k) = ctx.next(i)
            && let Some(a) = ctx.episode_num(k)
        {
            let (last, end) = ctx.range_after(k, true).unwrap_or((a, k));
            if ctx
                .next(end)
                .is_some_and(|c| ctx.class[c] == Class::CjkEpisode)
            {
                return Some(ctx.range_claim(k, a, last, None, ClaimRule::EpisodeWord));
            }
        }
        // `04 of 12`.
        if let Some(a) = ctx.episode_num(i)
            && let Some(o) = ctx.next(i)
            && ctx.class[o] == Class::Of
            && ctx.next(o).is_some_and(|n| ctx.num(n).is_some())
        {
            let season = ctx
                .group(tok.group)
                .and_then(|g| ctx.season_marker_before(g.open));
            return Some(ctx.claim(a, a, season, ClaimRule::EpisodeWord));
        }
    }
    None
}

fn special_number_claim(ctx: &Ctx) -> Option<EpisodeClaim> {
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        if let Class::SpecialNum(n) = ctx.class[i] {
            return Some(ctx.claim(n, n, None, ClaimRule::SpecialNumber));
        }
        // `[...Miller's Report][SP][01]`: a bracket holding only the marker,
        // then one holding only the number.
        if matches!(ctx.class[i], Class::Special | Class::Sp)
            && ctx.toks[i].depth > 0
            && let Some(g) = ctx.group(ctx.toks[i].group)
            && ctx.content(g) == [i]
            && let Some(o) = ctx.toks.get(g.close + 1)
            && matches!(o.kind, Kind::Open('['))
            && o.sep == Sep::None
            && let Some(g2) = ctx.group(o.group)
            && let [k] = ctx.content(g2)[..]
            && let Some(a) = ctx.episode_num(k)
        {
            return Some(ctx.claim(a, a, None, ClaimRule::SpecialNumber));
        }
        if matches!(ctx.class[i], Class::Special | Class::Sp)
            && !ctx.prev(i).is_some_and(|p| ctx.toks[p].kind == Kind::Plus)
            && let Some(k) = ctx.next(i)
            && let Some(a) = ctx.episode_num(k)
            && ctx.toks[k].depth == ctx.toks[i].depth
        {
            let (last, end) = ctx.range_after(k, true).unwrap_or((a, k));
            if ctx.boundary_after(end) {
                return Some(ctx.range_claim(k, a, last, None, ClaimRule::SpecialNumber));
            }
        }
    }
    None
}

/// `[03]`, `[08v2]`, `[12END]`, `[01-12 Fin]`, `(01-12)`, `[第01-12话]`,
/// `[04 of 12]`, `[001-293TV全集]`. A single number needs square
/// brackets; `(86)` beside a title is an alternate title. It is no episode
/// where it reads as a picture height (`lone_height`), or where it counts
/// something of a pack whose range the title wrote before
/// (`a_range_came_first`).
fn bracket_claim(ctx: &Ctx) -> Option<EpisodeClaim> {
    for g in ctx.groups {
        // `[224] Title`: a numeric tag opening the title is not an episode.
        if g.kind == '{' || g.open == 0 || ctx.skip.get(g.open).copied().unwrap_or(true) {
            continue;
        }
        let content = ctx.content(g);
        let mut iter = content.iter().copied();
        let Some(mut first) = iter.next() else {
            continue;
        };
        if ctx.class[first] == Class::CjkOrdinal {
            match iter.next() {
                Some(n) => first = n,
                None => continue,
            }
        }
        let Some(a) = ctx.episode_num(first) else {
            continue;
        };
        // A date (`[2019.12.03]`) starts with a year and is skipped above;
        // `[2026]` too.
        let season = ctx.season_marker_before(g.open);
        if let Some((b, _)) = ctx.range_after(first, true) {
            return Some(ctx.range_claim(first, a, b, season, ClaimRule::Bracket));
        }
        // `[12 完]`: a note in Chinese or Japanese beside the episode.
        // Before any title word the same shape is the show's own name
        // (`[BDMV][2021][86 不存在的战区]...`, `[Group][86 不存在的战区][07]`).
        let named = (0..g.open).any(|i| {
            !ctx.skip[i]
                && ctx.toks[i].is_word()
                && ctx.class[i] == Class::Plain
                && !is_crc(&ctx.toks[i].text)
        });
        let rest_ok = content
            .iter()
            .skip_while(|&&c| c != first)
            .skip(1)
            .all(|&c| {
                let tok = &ctx.toks[c];
                matches!(
                    ctx.class[c],
                    Class::End | Class::Version(_) | Class::CjkEpisode | Class::Batch
                ) || (named
                    && tok.is_word()
                    && tok.text.chars().all(|ch| !ch.is_ascii())
                    && tok.sep != Sep::None)
            });
        if ctx.next(first).is_some_and(|o| ctx.class[o] == Class::Of) {
            return Some(ctx.claim(a, a, season, ClaimRule::Bracket));
        }
        if g.kind == '[' && rest_ok {
            if lone_height(ctx, g).is_some() || a_range_came_first(ctx, g) {
                continue;
            }
            return Some(ctx.claim(a, a, season, ClaimRule::Bracket));
        }
    }
    None
}

/// The bracket right before or after `g`.
fn beside(ctx: &Ctx, g: &Group) -> [Option<usize>; 2] {
    let of = |t: Option<usize>, close: bool| {
        t.filter(|&t| match ctx.toks[t].kind {
            Kind::Open(_) => !close,
            Kind::Close(_) => close,
            _ => false,
        })
        .and_then(|t| ctx.groups.iter().position(|o| o.id == ctx.toks[t].group))
    };
    [of(ctx.prev(g.open), true), of(ctx.next(g.close), false)]
}

/// `1-64 [Multi-Audio][7][Multi-Subs][22]`: a number in a bracket among the
/// metadata, after a range in the title text, counts something else. Right
/// after the range it is the episode: the range is then part of the show's
/// name (`Tatsuki Fujimoto 17-26 [01]`).
fn a_range_came_first(ctx: &Ctx, g: &Group) -> bool {
    beside(ctx, g)[0].is_some() && bare_range_before(ctx, g.open).is_some()
}

/// `[1080][Dual-Audio]`, `[480] [Unofficial Batch]`, `01 ~ 24 [720]`: a
/// picture height that lost its `p`, alone in its bracket beside one of
/// metadata or a batch word, or after a range of episodes it is outside of.
/// Only in a title that states no other height (`[One Piece][1080][1080P]`
/// is episode 1080) and writes its name outside the brackets: a title of
/// brackets alone has its episode in one (`[One Piece][480][BIG5]`).
fn lone_height(ctx: &Ctx, g: &Group) -> Option<u32> {
    let [k] = ctx.content(g)[..] else {
        return None;
    };
    let (value, _, None) = ctx.num(k)? else {
        return None;
    };
    if g.kind != '[' || !matches!(value, 480 | 576 | 720 | 1080 | 2160) {
        return None;
    }
    let states_one = |i: usize| !ctx.skip[i] && matches!(ctx.class[i], Class::Resolution(_));
    let named_outside = (0..g.open).any(|i| {
        !ctx.skip[i]
            && ctx.toks[i].depth == 0
            && ctx.toks[i].is_word()
            && ctx.class[i] == Class::Plain
    });
    if !named_outside || (0..ctx.toks.len()).any(states_one) {
        return None;
    }
    let among_metadata = beside(ctx, g).into_iter().flatten().any(|o| {
        ctx.content(&ctx.groups[o])
            .iter()
            .any(|&i| ctx.class[i].is_meta() || ctx.class[i] == Class::Batch)
    });
    let after_a_range = bare_range_before(ctx, g.open)
        .is_some_and(|c| !(c.first..=c.last).contains(&(value as i32)));
    (among_metadata || after_a_range).then_some(value)
}

fn bare_range_claim(ctx: &Ctx) -> Option<EpisodeClaim> {
    bare_range_before(ctx, ctx.toks.len())
}

/// The first bare range the title text writes before token `end`.
fn bare_range_before(ctx: &Ctx, end: usize) -> Option<EpisodeClaim> {
    for k in 0..end {
        if ctx.skip[k] || ctx.toks[k].depth > 0 {
            continue;
        }
        let Some(a) = ctx.episode_num(k) else {
            continue;
        };
        if ctx.prev(k).is_some_and(|p| {
            ctx.season_word_takes_number(p)
                || matches!(
                    ctx.class[p],
                    Class::PartWord | Class::VolWord | Class::EpisodeWord
                )
        }) {
            continue;
        }
        // `Inuyasha 1-167 old fansubs`: a run of three or more ending in two
        // digits or more is a range before title words too.
        if let Some((b, m)) = ctx.range_after(k, false)
            && (ctx.boundary_after(m)
                || b >= a + 2 && ctx.num(m).is_some_and(|(_, digits, _)| digits >= 2))
        {
            return Some(ctx.range_claim(k, a, b, None, ClaimRule::BareRange));
        }
    }
    None
}

/// `S2 05`, `Season 2 05v2`, `2nd Season 05`, `4th 04`, `II 05`.
fn marker_number_claim(ctx: &Ctx) -> Option<EpisodeClaim> {
    for k in 0..ctx.toks.len() {
        if ctx.skip[k] {
            continue;
        }
        let Some((value, digits, _)) = ctx.num(k) else {
            continue;
        };
        if !(2..=3).contains(&digits) {
            continue;
        }
        let season = match ctx.prev(k) {
            Some(p)
                if matches!(ctx.class[p], Class::Ordinal(n) if n > 0)
                    && english_ordinal(&ctx.toks[p].lower) =>
            {
                match ctx.class[p] {
                    Class::Ordinal(n) => Some(n),
                    _ => None,
                }
            }
            _ => ctx.season_marker_before(k),
        };
        let Some(season) = season else { continue };
        // `Season 2 05`: the marker's own number is `prev(k)`; make sure
        // `k` is not that number.
        if ctx.prev(k).is_some_and(|p| ctx.season_word_takes_number(p)) {
            continue;
        }
        let mut end = k;
        if let Some(v) = ctx.next(k)
            && matches!(ctx.class[v], Class::Version(_))
        {
            end = v;
        }
        if ctx.boundary_after(end) {
            return Some(ctx.claim(value, value, Some(season), ClaimRule::MarkerNumber));
        }
    }
    None
}

// ── Gates ──────────────────────────────────────────────────────────────

/// `- 07.5`, `_-_12.5_`, `ep 13.5`, `S01E07.5`, `(12.5)`, `Title 12.5 [`.
fn half_episode(ctx: &Ctx) -> bool {
    let in_slot = |prev: Option<usize>| {
        prev.is_some_and(|p| {
            ctx.toks[p].kind == Kind::SegDash
                || ctx.class[p] == Class::EpisodeWord
                || matches!(ctx.toks[p].kind, Kind::Open(_))
        })
    };
    let before_meta = |i: usize| {
        ctx.next(i).is_none_or(|n| {
            matches!(
                ctx.toks[n].kind,
                Kind::Open(_) | Kind::Close(_) | Kind::SegDash
            ) || matches!(ctx.class[n], Class::Special | Class::End)
        })
    };
    // `- S01E05 - Chapter 7.5`: past a marked episode a decimal is the
    // episode title's or metadata's, even in a dash's or `Episode`'s
    // slot (`- S01E24 - 2.5 Dimensional Ririsa`, `- 23 [1080p
    // VMAF-93.5]`). Only a claim before the slot counts: `Fairy Tail -
    // 100 Years Quest - 13.5` is still a half episode. A tag anywhere is
    // the episode, so a decimal before it is the name's
    // (`2.5-jigen no Ririsa - 2.5 Dimensional Seduction - S01E05`).
    let tag_anywhere =
        (0..ctx.toks.len()).any(|j| !ctx.skip[j] && matches!(ctx.class[j], Class::Tag { .. }));
    let claimed_before_slot = |prev: Option<usize>| {
        tag_anywhere
            || (0..prev.unwrap_or(0)).any(|j| {
                !ctx.skip[j]
                    && (matches!(
                        ctx.class[j],
                        Class::Tag { .. } | Class::EpPrefix(..) | Class::SpecialNum(_)
                    ) || matches!(ctx.class[j], Class::EpisodeWord)
                        && ctx.next(j).is_some_and(|n| ctx.num(n).is_some())
                        || ctx.toks[j].kind == Kind::SegDash
                            && ctx
                                .next(j)
                                .is_some_and(|n| ctx.num(n).is_some() && ctx.boundary_after(n)))
            })
    };
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        if matches!(ctx.class[i], Class::HalfTag(_)) {
            return true;
        }
        let Kind::Decimal { half, digits, .. } = ctx.toks[i].kind else {
            // `07_5`: a number, an underscore, and a lone 5.
            if let Some((_, d, _)) = ctx.num(i)
                && d >= 2
                && let Some(n) = ctx.next(i)
                && ctx.toks[n].sep == Sep::Underscore
                && ctx.num(n).is_some_and(|(v, d, _)| v == 5 && d == 1)
                && ctx
                    .prev(i)
                    .is_some_and(|p| ctx.toks[p].kind == Kind::SegDash)
            {
                return true;
            }
            // `- 16.5A OAD6`: a half episode in two parts. The lexer reads
            // no decimal before a letter.
            if ctx.num(i).is_some_and(|(_, d, _)| d >= 2)
                && ctx.episode_num(i).is_some()
                && let Some(n) = ctx.next(i)
                && ctx.toks[n].sep == Sep::Dot
                && matches!(ctx.toks[n].lower.as_bytes(), [b'5', b'a'..=b'd'])
                && in_slot(ctx.prev(i))
                && !claimed_before_slot(ctx.prev(i))
            {
                return true;
            }
            // `- 24.9v2`, `- 13.25`: a fraction the lexer split off, since
            // a version or a second digit follows it.
            if ctx.num(i).is_some_and(|(_, _, v)| v.is_none())
                && ctx.episode_num(i).is_some()
                && let Some(n) = ctx.next(i)
                && ctx.toks[n].sep == Sep::Dot
                && ctx.num(n).is_some_and(|(_, d, _)| d <= 2)
                && in_slot(ctx.prev(i))
                && ctx.boundary_after(n)
                && !claimed_before_slot(ctx.prev(i))
            {
                return true;
            }
            continue;
        };
        // Any fraction in an episode's slot is no episode (`- 24.9`, a
        // recap between two seasons). Only `.5` counts outside one, and a
        // one-digit whole part or `.0` is a name's (`Evangelion - 3.0`).
        if digits > 4 || !half && (digits < 2 || ctx.toks[i].lower.ends_with(".0")) {
            continue;
        }
        let prev = ctx.prev(i);
        let marked_before = (0..i).any(|j| !ctx.skip[j] && ctx.marks_episode(j));
        if in_slot(prev) && !claimed_before_slot(prev) && (half || before_meta(i))
            || (half && ctx.toks[i].depth == 0 && before_meta(i) && i > 0 && !marked_before)
        {
            return true;
        }
    }
    false
}

/// Whether a version or a part's letter follows the fraction of token `i`
/// (`Ep12.5v2`, `S01E16.5A`): the lexer reads no decimal there and leaves
/// the fraction to the next token. `3v3` is a contest in the episode's title.
fn split_fraction(toks: &[Tok], i: usize) -> bool {
    toks.get(i + 1).is_some_and(|n| {
        n.sep == Sep::Dot
            && (matches!(n.num(), Some((digit @ 1..=9, 1, Some(version))) if digit != version)
                || matches!(n.lower.as_bytes(), [b'5', b'a'..=b'd']))
    })
}

/// `Show Ep12.5`, `Show - E12.5v2`, `Show (E12.5)`: a half episode marked by
/// a glued `E` or `Ep`. Not a pack that lists one (`Season 2 + Season 1
/// Recap E24.9`), and in a bracket only one that opens it (not `(S1 Recap
/// E24.9)`) and says no more of an OVA than its place (`OVA (Ep14.5)`). In
/// a dotted name the digit can open what follows (`E02.5.1Ch`,
/// `E06.3.Beers.For.Batali`), so only metadata may.
fn marked_half(ctx: &Ctx) -> bool {
    let is_half = |i: usize| {
        let end = i + usize::from(split_fraction(ctx.toks, i));
        if ctx.toks[i].depth == 0 {
            return ctx.boundary_after(end)
                || ctx
                    .next(end)
                    .is_some_and(|n| ctx.toks[n].is_word() && ctx.toks[n].sep != Sep::Dot);
        }
        let opens = ctx
            .prev(i)
            .filter(|&p| matches!(ctx.toks[p].kind, Kind::Open(_)));
        ctx.boundary_after(end)
            && opens.is_some_and(|p| {
                ctx.prev(p)
                    .is_none_or(|label| ctx.class[label] != Class::Special)
            })
    };
    (0..ctx.toks.len())
        .filter(|&i| !ctx.skip[i])
        .take_while(|&i| ctx.toks[i].kind != Kind::Plus)
        .any(|i| ctx.class[i] == Class::HalfPrefix && is_half(i))
        && !ctx.class.contains(&Class::Batch)
        && seasons(ctx).numbers.len() < 2
}

/// NCOP / NCED / creditless anywhere; OP / ED / PV / CM / preview /
/// trailer / menu after the first title word when nothing structural came
/// before it, or followed by a boundary when an episode did (`- 05 -
/// Opening Night` is an episode title). A keyword after `+` means the
/// pack includes extras, not that it is one.
fn extra(ctx: &Ctx) -> bool {
    let mut first_word_seen = false;
    let mut structure_before = false;
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        let tok = &ctx.toks[i];
        let class = ctx.class[i];
        if ctx.marks_episode(i) {
            structure_before = true;
        }
        // `Episode 6 Bonus Clip`: a disc's bonus footage.
        if tok.lower == "bonus"
            && !after_plus(ctx, i)
            && ctx
                .next(i)
                .is_some_and(|n| matches!(ctx.toks[n].lower.as_str(), "clip" | "clips"))
        {
            return true;
        }
        if class == Class::Extra {
            if after_plus(ctx, i) {
                continue;
            }
            let lower = tok.lower.as_str();
            if matches!(
                lower,
                "ncop" | "nced" | "ncoped" | "creditless" | "textless"
            ) {
                return true;
            }
            if release_note_word(ctx, i) {
                continue;
            }
            // `Preview 01.mkv`, `Previews 02 [1080p]`: a name that is only
            // the label and its number (an extras folder's files).
            if !first_word_seen
                && !structure_before
                && tok.depth == 0
                && let Some(k) = ctx.next(i)
                && ctx.num(k).is_some()
                && ctx.toks[k].depth == 0
                && ctx.next(k).is_none_or(|w| {
                    !(ctx.toks[w].is_word() && matches!(ctx.class[w], Class::Plain | Class::Of))
                })
            {
                return true;
            }
            // `Opening Theme 01`, `Ending Song 02`, `Preview Clip`.
            if ctx.next(i).is_some_and(|n| {
                matches!(
                    ctx.toks[n].lower.as_str(),
                    "theme" | "themes" | "song" | "songs" | "clip" | "clips" | "video" | "mv"
                )
            }) {
                return true;
            }
            // Inside a phrase of title words the word is the name or the
            // episode title, not an extras label: before any episode mark
            // when more words follow (`Today's Menu for the Emiya Family -
            // S01E05`), after one when the phrase opens a segment of its
            // own (`- S01E05 - Happy Ending`). `- 12 Minute Preview` is a
            // label.
            let title_word = |j: usize| {
                ctx.toks[j].depth == tok.depth
                    && ctx.toks[j].is_word()
                    && matches!(ctx.class[j], Class::Plain | Class::Of)
            };
            let mut start = i;
            while let Some(p) = ctx.prev(start).filter(|&p| title_word(p)) {
                start = p;
            }
            // `Clean Opening`, `Non-Credit Ending`, `Next Preview`,
            // `Character PV`: a qualifier makes the phrase a label.
            let qualified = (start..i).any(|j| {
                matches!(
                    ctx.toks[j].lower.as_str(),
                    "clean"
                        | "non-credit"
                        | "noncredit"
                        | "non"
                        | "credit"
                        | "credits"
                        | "next"
                        | "character"
                )
            });
            let in_phrase = start < i && !qualified;
            // `Show - S01E05 - Preview.mkv` (Ryokan's own naming): after a
            // tag, a segment that is only the word is the episode's title.
            if start == i
                && ctx
                    .prev(i)
                    .is_some_and(|p| ctx.toks[p].kind == Kind::SegDash)
                && ctx
                    .next(i)
                    .is_none_or(|n| matches!(ctx.toks[n].kind, Kind::Open(_)))
                && (0..i).any(|j| !ctx.skip[j] && matches!(ctx.class[j], Class::Tag { .. }))
            {
                continue;
            }
            let opens_segment = ctx
                .prev(start)
                .is_some_and(|p| ctx.toks[p].kind == Kind::SegDash);
            if in_phrase
                && if structure_before {
                    opens_segment
                } else {
                    ctx.next(i).is_some_and(title_word)
                }
            {
                continue;
            }
            let bracketed = tok.depth > 0;
            if (bracketed || first_word_seen) && (!structure_before || ctx.boundary_after(i)) {
                return true;
            }
        }
        if tok.is_word() && tok.depth == 0 {
            first_word_seen = true;
        }
    }
    false
}

/// Whether the extras word `i` is part of a note about the release, in a
/// bracket past its season or tag: an alternate name that ends in the word,
/// before the metadata (`S01E05 ... (Kimi wa Houkago Insomnia PV,
/// Dual-Audio)`), or a `Custom ED`. `(Special Preview)`, `[Web Preview 02]`
/// and `(BD Menu 1080p)` are labels.
fn release_note_word(ctx: &Ctx, i: usize) -> bool {
    let Some(g) = ctx.group(ctx.toks[i].group) else {
        return false;
    };
    let tagged = (0..g.open)
        .any(|j| !ctx.skip[j] && matches!(ctx.class[j], Class::Tag { .. } | Class::SeasonShort(_)));
    if !tagged {
        return false;
    }
    let content = ctx.content(g);
    let (before, after): (Vec<usize>, Vec<usize>) = content
        .into_iter()
        .filter(|&c| c != i)
        .partition(|&c| c < i);
    let names = before.len() >= 3
        && before
            .iter()
            .all(|&c| ctx.toks[c].is_word() && ctx.class[c] == Class::Plain)
        && matches!(after[..], [comma, meta, ..]
            if ctx.toks[comma].kind == Kind::Comma && ctx.class[meta].is_meta());
    names
        || before
            .last()
            .is_some_and(|&p| ctx.toks[p].lower == "custom")
}

/// `S1 + Ep. 0`, `(Series + Episode 0)`: an episode added to a season
/// pack, not the release's own episode.
fn bonus_episode(ctx: &Ctx, i: usize) -> bool {
    matches!(ctx.class[i], Class::EpPrefix(..) | Class::EpisodeWord)
        && after_plus(ctx, i)
        && (0..i).any(|k| {
            !ctx.skip[k]
                && (matches!(ctx.class[k], Class::SeasonShort(_) | Class::SeasonWord)
                    || series_and_more(ctx, k))
        })
}

/// `(Series + OVAs)`, `(Series + Episode 0)`: the whole series and what
/// comes with it.
fn series_and_more(ctx: &Ctx, k: usize) -> bool {
    ctx.toks[k].lower == "series"
        && ctx.toks[k].depth > 0
        && ctx.next(k).is_some_and(|p| ctx.toks[p].kind == Kind::Plus)
}

/// Whether token `i` is joined to the previous one by `+` (directly, or
/// through `&` / `and` in a run like `+ NCOP & NCED`).
fn after_plus(ctx: &Ctx, i: usize) -> bool {
    let mut at = i;
    while let Some(p) = ctx.prev(at) {
        match ctx.toks[p].kind {
            Kind::Plus => return true,
            // `+ NCOP & NCED`, `+ NCOP/NCED`, `+ NCOP, NCED`, `+ 2 OVAs`,
            // `+ TV Special`.
            Kind::Amp | Kind::Alt | Kind::Comma | Kind::Num { .. } => at = p,
            Kind::Word
                if matches!(ctx.class[p], Class::Extra | Class::Special | Class::Sp)
                    || matches!(ctx.toks[p].lower.as_str(), "and" | "tv") =>
            {
                at = p
            }
            _ => return false,
        }
    }
    false
}

// ── Seasons ────────────────────────────────────────────────────────────

fn seasons(ctx: &Ctx) -> Seasons {
    let mut tag: Option<u32> = None;
    let mut explicit: Vec<u32> = Vec::new();
    let mut part: Option<u32> = None;
    let mut parts: Vec<i32> = Vec::new();
    let mut marker_seen = false;
    let mut hint_only = false;
    let mut part_pack = false;
    let mut part_is_volume = false;
    let added_tag = lone_first_season_tag(ctx);
    let mut names_later = false;
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        let known = explicit.len();
        match ctx.class[i] {
            Class::Tag { .. } if mended_episode(ctx, i) => {}
            Class::Tag { season, .. } | Class::HalfTag(season) => {
                tag.get_or_insert(season);
            }
            Class::SeasonRange(a, b) => explicit.extend(a..=b),
            // Settled below, by what else the title says.
            Class::SeasonShort(_) if added_tag == Some(i) => marker_seen = true,
            Class::SeasonShort(n) => {
                explicit.push(n);
                if let Some(b) = season_range_end(ctx, i, n) {
                    explicit.extend(n + 1..=b);
                }
            }
            Class::TvSeason(n) | Class::CjkSeason(n) => explicit.push(n),
            Class::SeasonWord => match ctx.ordinal_before_season_word(i) {
                // `2nd Season 12`: the number after is the episode.
                Some(n) => explicit.push(n),
                // `The Final Season 1-28` is one season, not 28.
                None if is_final_season(ctx, i)
                    && ctx
                        .next(i)
                        .is_some_and(|k| ctx.range_after(k, false).is_some()) => {}
                None => season_word_numbers(ctx, i, &mut explicit),
            },
            Class::CjkOrdinal => {
                if let Some(k) = ctx.next(i)
                    && let Some((n, _, _)) = ctx.num(k)
                    && ctx
                        .next(k)
                        .is_some_and(|c| ctx.class[c] == Class::CjkSeasonCounter)
                {
                    explicit.push(n);
                }
            }
            // A bare English ordinal before an episode number or range
            // (`4th 04`, `2nd 01-12`); `1a` alone is not one.
            Class::Ordinal(n) if n > 0 && english_ordinal(&ctx.toks[i].lower) => {
                if let Some(k) = ctx.next(i)
                    && ctx.num(k).is_some()
                {
                    explicit.push(n);
                }
            }
            Class::Roman(n) => {
                if roman_is_marker(ctx, i) {
                    explicit.push(n);
                }
            }
            Class::PartWord => {
                if let Some(k) = ctx.next(i) {
                    let n = match (ctx.num(k), ctx.class[k]) {
                        (Some((n, _, _)), _) => Some(n),
                        (None, Class::Roman(n)) => Some(n),
                        _ => None,
                    };
                    if parts.is_empty()
                        && let Some(n) = n
                    {
                        parts = part_list(ctx, k, n);
                    }
                    if part.is_none()
                        && let Some(n) = n
                    {
                        part = Some(n);
                        // Kaizoku's `Series Cour 2 (WEB 1080p)`: a top-level
                        // part marker right before a bracket is a pack.
                        // `86 Part 2 | 86 Eighty-Six Part 2 [...]` and a title
                        // ending in it name the part's pack too.
                        part_pack = ctx.toks[i].depth == 0
                            && ctx.next(k).is_none_or(|b| {
                                matches!(ctx.toks[b].kind, Kind::Open(_) | Kind::Alt)
                            });
                    }
                }
            }
            Class::PartShort(n) => {
                // `S3 P2`, `S3 - P2`.
                let at = ctx
                    .prev(i)
                    .filter(|&p| ctx.toks[p].kind == Kind::SegDash)
                    .unwrap_or(i);
                if ctx.season_marker_before(at).is_some() {
                    part = part.or(Some(n));
                }
            }
            Class::VolWord => {
                if marker_seen
                    && let Some(k) = ctx.next(i)
                    && let Some((n, _, _)) = ctx.num(k)
                    && part.is_none()
                {
                    part = Some(n);
                    part_is_volume = true;
                }
            }
            _ => {}
        }
        marker_seen |= !explicit.is_empty();
        // A bracket after the tag can hold another name of the entry that
        // counts otherwise (`Baki Hanma S01 (..., Baki Saison 3)`), unless
        // it repeats the name's own number (`Show 2 S01 (第二季)`), and `S01 -
        // Part II` is a part of the season.
        let of_the_name = added_tag.is_some_and(|at| {
            let own = ctx.prev(at).and_then(|p| ctx.num(p));
            i < at || own.is_some_and(|(n, _, _)| explicit[known..] == [n])
        }) || ctx.toks[i].depth == 0
            && ctx.prev(i).is_none_or(|p| ctx.class[p] != Class::PartWord);
        names_later |= of_the_name && explicit[known..].iter().any(|&n| n > 1);
    }
    // Beside a later season's marker in the name it is no second season.
    if added_tag.is_some() && !names_later {
        explicit.insert(0, 1);
    }
    let numbers: Vec<i32> = if let Some(t) = tag {
        vec![t as i32]
    } else if !explicit.is_empty() {
        let mut uniq: Vec<u32> = explicit.clone();
        uniq.sort_unstable();
        uniq.dedup();
        if uniq.len() > 1 {
            uniq.iter().map(|&n| n as i32).collect()
        } else {
            vec![explicit[0] as i32]
        }
    } else if let Some(p) = part.filter(|p| *p >= 2) {
        hint_only = true;
        vec![p as i32]
    } else {
        Vec::new()
    };
    Seasons {
        numbers,
        part: part.map(|p| p as i32),
        noted_part: noted_part(ctx).map(|p| p as i32),
        parts,
        part_is_volume,
        hint_only,
        part_pack,
        loose_first: added_tag.is_some_and(|i| ctx.toks[i].depth == 0),
    }
}

/// The one `S01` of a title that writes no other `S` tag and does not list
/// it with another season (`S1 + 2nd Season`; `S01 + OVA` lists no season).
/// Prowlarr's and Jackett's Nyaa put it after any name they read no season
/// in, so `Mob Psycho 100 II S01` is the second season's pack and not one
/// of two seasons.
fn lone_first_season_tag(ctx: &Ctx) -> Option<usize> {
    let mut tags = (0..ctx.toks.len()).filter(|&i| {
        !ctx.skip[i] && matches!(ctx.class[i], Class::SeasonShort(_) | Class::SeasonRange(..))
    });
    let at = tags.next()?;
    let listed = |j: Option<usize>| {
        j.is_some_and(|j| {
            matches!(
                ctx.toks[j].kind,
                Kind::Plus | Kind::Amp | Kind::Comma | Kind::RangeOp
            )
        })
    };
    (matches!(ctx.class[at], Class::SeasonShort(1))
        && tags.next().is_none()
        && !listed(ctx.prev(at))
        && ctx.next(at).is_none_or(|j| {
            !listed(Some(j)) || lists_extras(ctx, j) && !extras_before_season(ctx, j)
        }))
    .then_some(at)
}

/// Whether the `+`, `&` or comma at `i` adds extras (`+ OVA`, `& 2
/// Specials`, `+Movie`), and no season or film by its name (`+0 Movie`).
fn lists_extras(ctx: &Ctx, i: usize) -> bool {
    if !matches!(ctx.toks[i].kind, Kind::Plus | Kind::Amp | Kind::Comma) {
        return false;
    }
    let Some(what) = ctx.next(i) else {
        return false;
    };
    let special = |k: usize| matches!(ctx.class[k], Class::Special | Class::Sp);
    is_extras_word(ctx, what) || ctx.num(what).is_some() && ctx.next(what).is_some_and(special)
}

/// Whether token `i` opens a list of extras that a season follows. One a plus
/// opens between the name and its season tag (`Show 2 + OVA & Specials
/// S01`) hides nothing: what is before it ends the name as it would right
/// before the tag.
fn extras_before_season(ctx: &Ctx, i: usize) -> bool {
    lists_extras(ctx, i)
        && std::iter::successors(ctx.next(i), |&j| ctx.next(j))
            .find(|&j| !in_extras_list(ctx, j))
            .is_some_and(|j| names_season(ctx, j))
}

/// Whether a season's name starts at `i` (`S01`, `Season 2`, `2nd Season`).
fn names_season(ctx: &Ctx, i: usize) -> bool {
    matches!(
        ctx.class[i],
        Class::SeasonShort(_) | Class::SeasonRange(..) | Class::SeasonWord
    ) || ctx.next(i).is_some_and(|word| {
        ctx.class[word] == Class::SeasonWord && ctx.ordinal_before_season_word(word).is_some()
    })
}

/// Whether token `i` can stand in a list of extras (`+ OVA & 2 Specials`).
fn in_extras_list(ctx: &Ctx, i: usize) -> bool {
    matches!(
        ctx.toks[i].kind,
        Kind::Plus | Kind::Amp | Kind::Comma | Kind::Num { .. }
    ) || ctx.toks[i].lower == "and"
        || is_extras_word(ctx, i)
}

/// A word for what a pack holds beside its episodes (`OVA`, `Movies`,
/// `NCED`, `Extras`). `Extra` alone opens names (`Extra Edition`).
fn is_extras_word(ctx: &Ctx, i: usize) -> bool {
    matches!(
        ctx.class[i],
        Class::Special | Class::Sp | Class::Movie | Class::Movies | Class::Extra
    ) || ctx.toks[i].lower == "extras"
}

fn is_final_season(ctx: &Ctx, i: usize) -> bool {
    ctx.class[i] == Class::SeasonWord && ctx.prev(i).is_some_and(|p| ctx.toks[p].lower == "final")
        || is_cjk_final_season(&ctx.toks[i].lower)
}

/// `The Final Season` / `最终季` in the name or in brackets, and the part
/// of it: the one written right after (`(The Final Season) - Part 1`), or
/// after the number the season also has (`(Season 4) Part 2`). Not in an
/// episode's own title (`Show - S01E12 - The Final Season`).
fn final_season(ctx: &Ctx) -> (bool, Option<i32>) {
    let mut past_episode = false;
    let named: Vec<usize> = (0..ctx.toks.len())
        .filter(|&i| !ctx.skip[i])
        .filter(|&i| {
            let top = ctx.toks[i].depth == 0;
            past_episode |= top && ctx.marks_episode(i);
            is_final_season(ctx, i) && !(top && past_episode)
        })
        .collect();
    if named.is_empty() {
        return (false, None);
    }
    let part = named.iter().find_map(|&i| part_after(ctx, i)).or_else(|| {
        (0..ctx.toks.len())
            .filter(|&i| !ctx.skip[i] && ctx.season_marker_before(i).is_some())
            .find_map(|i| part_after(ctx, ctx.prev(i)?))
    });
    (true, part)
}

/// The part named next after token `i`, a dash or brackets between them or
/// not: `Final Season Part 2`, `(Final Season) - Part 2`, `Final Season
/// [Part Two]`.
fn part_after(ctx: &Ctx, i: usize) -> Option<i32> {
    let mut at = ctx.next(i)?;
    while matches!(
        ctx.toks[at].kind,
        Kind::Open(_) | Kind::Close(_) | Kind::SegDash | Kind::LeadDash
    ) {
        at = ctx.next(at)?;
    }
    if ctx.class[at] != Class::PartWord {
        return None;
    }
    let n = ctx.next(at)?;
    let part = match ctx.class[n] {
        Class::Roman(n) | Class::WordNumber(n) => n,
        _ => ctx.num(n)?.0,
    };
    i32::try_from(part).ok()
}

/// [`Seasons::noted_part`].
fn noted_part(ctx: &Ctx) -> Option<u32> {
    let mut noted: Option<u32> = None;
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] || ctx.toks[i].depth == 0 || ctx.class[i] != Class::PartWord {
            continue;
        }
        let Some(k) = ctx.next(i) else { continue };
        let part = match (ctx.num(k), ctx.class[k]) {
            (Some((n, _, _)), _) | (None, Class::Roman(n)) => n,
            _ => continue,
        };
        // `Season 1 | Part 02`, `Season 2 - Part 1`.
        let joint = ctx
            .prev(i)
            .filter(|&p| matches!(ctx.toks[p].kind, Kind::Alt | Kind::Comma | Kind::SegDash))
            .unwrap_or(i);
        let of_a_season = ctx.season_marker_before(joint).is_some()
            && ctx
                .prev(joint)
                .is_some_and(|m| ctx.toks[m].group == ctx.toks[i].group);
        if !of_a_season {
            continue;
        }
        // `Part 1 + 2`, `Part 03+04`, `Part 1 & Part 2`, `Part 1-2`.
        let one_of_several = ctx.next(k).is_some_and(|j| {
            matches!(
                ctx.toks[j].kind,
                Kind::Plus | Kind::Amp | Kind::Comma | Kind::RangeOp
            ) && ctx
                .next(j)
                .is_some_and(|m| ctx.num(m).is_some() || ctx.class[m] == Class::PartWord)
        });
        if one_of_several || noted.is_some_and(|n| n != part) {
            return None;
        }
        noted = Some(part);
    }
    noted
}

/// The parts a list starting with part `first` (token `k`) names, in order:
/// `Part 1+2+3`, `Part 1 & Part 2`, `[Part 01+Part 02]`. Empty when nothing
/// goes on from it. A number that is not the next one is something else, and
/// so is one counting what comes with the part (`Part 1 + 2 OVAs`).
fn part_list(ctx: &Ctx, k: usize, first: u32) -> Vec<i32> {
    let mut last = (k, first);
    let mut parts = vec![first as i32];
    while let Some(joint) = ctx.next(last.0)
        && (matches!(ctx.toks[joint].kind, Kind::Plus | Kind::Amp)
            || ctx.toks[joint].lower == "and")
        && let Some(after) = ctx.next(joint)
        && let Some(at) = if ctx.class[after] == Class::PartWord {
            ctx.next(after)
        } else {
            Some(after)
        }
        && let Some((n, _, None)) = ctx.num(at)
        && n == last.1 + 1
        && ctx
            .next(at)
            .is_none_or(|w| !matches!(ctx.class[w], Class::Special | Class::Sp | Class::Extra))
    {
        parts.push(n as i32);
        last = (at, n);
    }
    if parts.len() > 1 { parts } else { Vec::new() }
}

/// The end of a season range starting at `S01` (token `i`): `S01-04`,
/// `S01 - S07`, `S01 S04` (two adjacent markers, as Sonarr reads them).
fn season_range_end(ctx: &Ctx, i: usize, start: u32) -> Option<u32> {
    let mut j = ctx.next(i)?;
    let op = ctx.toks[j].kind.clone();
    if matches!(op, Kind::RangeOp | Kind::SegDash) {
        j = ctx.next(j)?;
        // `S01-04` takes a bare number; `S3 - 05` is an episode, so a
        // spaced dash needs a second marker (`S01 - S07`).
        if op == Kind::RangeOp
            && let Some((b, _, _)) = ctx.num(j)
        {
            return (b > start && b <= MAX_SEASON).then_some(b);
        }
    }
    // Exactly two markers: a third (`S01 S03 S04`) makes it a list.
    let lone =
        |at: Option<usize>| !at.is_some_and(|a| matches!(ctx.class[a], Class::SeasonShort(_)));
    match ctx.class[j] {
        Class::SeasonShort(b)
            if b > start
                && ctx.toks[j].depth == ctx.toks[i].depth
                && lone(ctx.prev(i))
                && lone(ctx.next(j)) =>
        {
            Some(b)
        }
        _ => None,
    }
}

/// Numbers after a season word: `Season 2`, `Seasons 1-3`, `Season 1,2,3`,
/// `Saisons 1/2/3`, `Saison 1 & 2`, `Season 01+Season 02`, `Season One`,
/// `Season S2` (the `S2` is read on its own).
fn season_word_numbers(ctx: &Ctx, i: usize, out: &mut Vec<u32>) {
    let Some(mut k) = ctx.next(i) else { return };
    if let Class::WordNumber(n) = ctx.class[k] {
        out.push(n);
        return;
    }
    let Some((mut n, _, _)) = ctx.num(k) else {
        return;
    };
    out.push(n);
    loop {
        let Some(op) = ctx.next(k) else { return };
        let Some(m) = ctx.next(op) else { return };
        // `Season 01 - Season 07`.
        if ctx.toks[op].kind == Kind::SegDash && ctx.class[m] == Class::SeasonWord {
            if let Some(e) = ctx.next(m)
                && let Some((v, _, _)) = ctx.num(e)
                && v > n
                && v <= MAX_SEASON
            {
                out.extend(n + 1..=v);
            }
            return;
        }
        let Some((v, _, _)) = ctx.num(m) else { return };
        match ctx.toks[op].kind {
            Kind::RangeOp if v > n && v <= MAX_SEASON => out.extend(n + 1..=v),
            // `Season 3 + 2 OVAs S01`.
            Kind::Plus if extras_before_season(ctx, op) => return,
            Kind::Comma | Kind::Alt | Kind::Amp | Kind::Plus => out.push(v),
            _ => return,
        }
        n = v;
        k = m;
    }
}

/// A Roman numeral `IV` or above ending a series name before a subtitle
/// colon (`DanMachi IV: Fuka Shou`), the season of an AniList name. Not
/// read in release titles, and never `II` / `III`, which open subtitles
/// as names (`Lupin III: Cagliostro no Shiro`, `Kizumonogatari II:
/// Nekketsu-hen`); `Lupin III: Part 6` is season 6 by its part.
pub(super) fn roman_before_colon(name: &str) -> Option<u32> {
    let norm = normalize(name);
    let lexed = lex(&norm.text);
    let toks = &lexed.toks;
    (1..toks.len().saturating_sub(1)).find_map(|i| {
        let Class::Roman(n) = classify(&toks[i]) else {
            return None;
        };
        (n >= 4
            && toks[i].depth == 0
            && toks[i - 1].is_word()
            && toks[i + 1].kind == Kind::Colon
            && toks
                .get(i + 2)
                .is_none_or(|t| classify(t) != Class::PartWord))
        .then_some(n)
    })
}

/// An uppercase `II`..`IX` is a season marker when it ends the title (a
/// bracket, dash, `|`, the end, metadata, or a volume's or disc's number
/// follows) or is followed by an episode number, never mid-title (`Lupin
/// III vs`, `Lupin III: The Castle`, `Date A Live IV x DanMachi`), and
/// never the number of a volume or disc itself (`Vol. II`).
fn roman_is_marker(ctx: &Ctx, i: usize) -> bool {
    // `Lupin III - Part 6 - 05`, `Lupin III: Part 6`: the part after the
    // dash or colon is the season and the numeral is the name.
    if let Some(d) = ctx.next(i)
        && matches!(ctx.toks[d].kind, Kind::SegDash | Kind::Colon)
        && ctx.next(d).is_some_and(|w| ctx.class[w] == Class::PartWord)
    {
        return false;
    }
    // Inside a note (`(..., The Legend of Hei II)`) it is an alternate
    // title; only top level or a bracket of its own (`[II]`) counts.
    if ctx.toks[i].depth > 0
        && !ctx
            .group(ctx.toks[i].group)
            .is_some_and(|g| ctx.content(g).len() == 1)
    {
        return false;
    }
    let Some(p) = ctx.prev(i) else { return false };
    if !(ctx.toks[p].is_word()
        || matches!(
            ctx.toks[p].kind,
            Kind::Comma | Kind::Open(_) | Kind::Num { .. } | Kind::Other
        ))
    {
        return false;
    }
    // `Lupin III` is the character's name, never a season (`Lupin III -
    // Daisuke Jigen's Gravestone` would otherwise conflict with every
    // Lupin movie's season).
    if ctx.toks[p].lower == "lupin" || names_a_volume(ctx, p) {
        return false;
    }
    let Some(n) = ctx.next(i) else { return true };
    // `V` is a letter too often: only `DanMachi V - 13`, or with a
    // first-season tag between (`DanMachi V S01 - 01~15`).
    if matches!(ctx.class[i], Class::Roman(5)) {
        let dash = if matches!(ctx.class[n], Class::SeasonShort(1)) {
            ctx.next(n)
        } else {
            Some(n)
        };
        return dash.is_some_and(|d| {
            ctx.toks[d].kind == Kind::SegDash
                && ctx
                    .next(d)
                    .is_some_and(|w| ctx.episode_num(w).is_some() || ctx.toks[w].text == "第")
        });
    }
    match ctx.toks[n].kind {
        Kind::Open(_)
        | Kind::Close(_)
        | Kind::SegDash
        | Kind::Alt
        | Kind::Comma
        | Kind::LeadDash => true,
        Kind::Num { .. } => true,
        Kind::Plus => extras_before_season(ctx, n),
        Kind::Word => {
            ctx.class[n].is_meta()
                || matches!(
                    ctx.class[n],
                    Class::Batch | Class::End | Class::SeasonShort(1)
                )
                || numbers_a_volume(ctx, n)
        }
        _ => false,
    }
}

/// Whether the word at `i` is one a volume, disc or box is numbered after:
/// `Vol`, `Disc`, `BD-BOX`, and `BOX` after metadata (`Blu-ray BOX`), since
/// alone it is a title word (`Blue Box II`).
fn names_a_volume(ctx: &Ctx, i: usize) -> bool {
    ctx.class[i] == Class::VolWord
        || match ctx.toks[i].lower.as_str() {
            "disc" | "disk" | "bd-box" | "bdbox" | "dvd-box" | "dvdbox" => true,
            "box" => ctx.prev(i).is_some_and(|p| ctx.class[p].is_meta()),
            _ => false,
        }
}

/// Whether a volume's or disc's number starts at token `i`: `Vol.1`, `Disc
/// 2`, `Disc2`, `BD1`, `D1`.
fn numbers_a_volume(ctx: &Ctx, i: usize) -> bool {
    let lower = ctx.toks[i].lower.as_str();
    let glued_to = lower.trim_end_matches(|c: char| c.is_ascii_digit());
    if glued_to.len() < lower.len() {
        return is_volume_label(glued_to);
    }
    names_a_volume(ctx, i) && ctx.next(i).is_some_and(|k| ctx.num(k).is_some())
}

/// A word a volume's or disc's number is glued to: `Vol1`, `Disc2`, `D1`.
fn is_volume_label(word: &str) -> bool {
    matches!(
        word,
        "vol" | "volume" | "disc" | "disk" | "d" | "bd" | "dvd"
    )
}

/// What `name` writes behind its first `S02E05` tag, or `S02 E05`:
/// [`super::BesideTag`].
pub(super) fn beside_tag(name: &str) -> super::BesideTag {
    let norm = normalize(name);
    let toks = lex(&norm.text).toks;
    let tag_ends_at = |at: usize| match classify(&toks[at]) {
        Class::Tag { .. } => Some(at + 1),
        Class::SeasonShort(_) => {
            let number = toks.get(at + 1).map(classify);
            matches!(number, Some(Class::EpPrefix(..))).then_some(at + 2)
        }
        _ => None,
    };
    let Some(end) = (0..toks.len()).find_map(tag_ends_at) else {
        return super::BesideTag::default();
    };
    let behind = &toks[end..];

    // `(052)`, or the first of `(052-053)`.
    let bracket = match behind {
        [open, number, rest @ ..] if matches!(open.kind, Kind::Open(_)) => match rest {
            [end, ..] if matches!(end.kind, Kind::Close(_)) => number.num(),
            [to, last, end, ..]
                if to.kind == Kind::RangeOp
                    && last.num().is_some()
                    && matches!(end.kind, Kind::Close(_)) =>
            {
                number.num()
            }
            _ => None,
        },
        _ => None,
    };
    let number = bracket
        .filter(|(value, digits, _)| {
            let padded = value.checked_ilog10().map_or(1, |log| log + 1) < u32::from(*digits);
            // A year, or a picture's height. More digits are a checksum's.
            let other = matches!(value, 1900..=2099)
                || matches!(value, 480 | 540 | 576 | 720 | 1080 | 1440 | 2160);
            (2..=4).contains(digits) && (padded || !other)
        })
        .map(|(value, ..)| value as i32);

    let ends_the_title = |tok: &Tok| {
        matches!(tok.kind, Kind::Open(_) | Kind::Close(_) | Kind::Alt) || classify(tok).is_meta()
    };
    let title: Vec<&Tok> = behind
        .iter()
        .take_while(|tok| !ends_the_title(tok))
        .collect();
    let title = match (title.first(), title.last()) {
        (Some(first), Some(last)) => norm
            .text
            .chars()
            .skip(first.start)
            .take(last.end - first.start)
            .collect(),
        _ => String::new(),
    };
    super::BesideTag { number, title }
}

/// The seasons a disc's or box's name gives that no release rule reads: a
/// disc tag's (`S02D01`, `S01D01-S02D04`) and the bare numbers after a
/// season's (`S01+02`, `Season 1 and 2`). Not a count: `S01 + 2 OVAs`.
pub(super) fn disc_seasons(name: &str) -> Vec<u32> {
    let norm = normalize(name);
    let lexed = lex(&norm.text);
    let toks = &lexed.toks;
    let joins = |i: usize| {
        toks.get(i)
            .is_some_and(|t| matches!(t.kind, Kind::Plus | Kind::Amp) || t.lower == "and")
    };
    let counts = |i: usize| {
        toks.get(i).is_some_and(|t| {
            t.lower.ends_with('s') && matches!(classify(t), Class::Special | Class::Movies)
        })
    };
    let mut found = Vec::new();
    for (i, tok) in toks.iter().enumerate() {
        found.extend(disc_tags(&tok.lower));
        let mut op = match classify(tok) {
            Class::SeasonShort(_) => i + 1,
            Class::SeasonWord => i + 2,
            _ => continue,
        };
        while joins(op)
            && let Some((n, ..)) = toks.get(op + 1).and_then(Tok::num)
            && n <= MAX_SEASON
            && !counts(op + 2)
        {
            found.push(n);
            op += 2;
        }
    }
    found
}

/// The seasons of the disc tags in a word: `s02d01`, `s2disc1`, `s02-d01`,
/// `s01d01-s02d04`.
fn disc_tags(word: &str) -> impl Iterator<Item = u32> {
    word.match_indices('s').filter_map(move |(at, _)| {
        if at > 0 && !word[..at].ends_with('-') {
            return None;
        }
        let rest = &word[at + 1..];
        let (season, disc) = rest.split_at(rest.find(|c: char| !c.is_ascii_digit())?);
        let disc = disc.strip_prefix('-').unwrap_or(disc);
        let (label, number) = disc.split_at(disc.find(|c: char| !c.is_ascii_alphabetic())?);
        let season = season.parse().ok().filter(|n| *n <= MAX_SEASON)?;
        (is_volume_label(label) && number.starts_with(|c: char| c.is_ascii_digit()))
            .then_some(season)
    })
}

// ── Specials ───────────────────────────────────────────────────────────

/// A special marker inside a pack: after `+` (`+ OVA`, `+OVAs`, `+ Sp`),
/// in a bracket that also holds a `+`, or after a season in a list
/// (`S1, S2, S2 OVA, S3`).
fn includes_specials(ctx: &Ctx) -> bool {
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        if bonus_episode(ctx, i) {
            return true;
        }
        if !matches!(ctx.class[i], Class::Special | Class::Sp) {
            continue;
        }
        if after_plus(ctx, i) {
            return true;
        }
        if ctx.toks[i].depth > 0
            && let Some(g) = ctx.group(ctx.toks[i].group)
            && ctx
                .content(g)
                .iter()
                .any(|&c| ctx.toks[c].kind == Kind::Plus)
        {
            return true;
        }
        if let Some(p) = ctx.prev(i)
            && matches!(ctx.class[p], Class::SeasonShort(_))
            && ctx.prev(p).is_some_and(|q| ctx.toks[q].kind == Kind::Comma)
        {
            return true;
        }
    }
    false
}

/// Whether the title text ends before token `at`: a bracket, a dash, a
/// `|` or the end of the title.
fn ends_title(ctx: &Ctx, at: Option<usize>) -> bool {
    at.is_none_or(|n| {
        matches!(
            ctx.toks[n].kind,
            Kind::Open(_) | Kind::Close(_) | Kind::SegDash | Kind::Alt
        )
    })
}

/// Whether the title text ends in a special marker and a bare `S01`:
/// `OAD S01 - 01 ~ 08`, `Specials S01 (01-05)`, `OVA S01 [BD]`. Prowlarr
/// and Jackett write that `S01`, and no other number, after a name that
/// states no season, for Sonarr.
fn tagged_special(ctx: &Ctx, claim: Option<&EpisodeClaim>) -> bool {
    // `S01E05` is the release's own word on its season.
    if claim.is_some_and(|c| c.rule == ClaimRule::Tag) {
        return false;
    }
    let mut metadata_seen = false;
    (0..ctx.toks.len()).filter(|&i| !ctx.skip[i]).any(|i| {
        metadata_seen |= ctx.class[i].is_meta();
        // `Show + Specials S01` is the season with its specials.
        if ctx.class[i] != Class::Special || after_plus(ctx, i) {
            return false;
        }
        let depth = ctx.toks[i].depth;
        let tagged = ctx.next(i).is_some_and(|tag| {
            ctx.class[tag] == Class::SeasonShort(1)
                && ctx.toks[tag].depth == depth
                && ends_title(ctx, ctx.next(tag))
        });
        // Where `special` reads the marker with no tag behind it: after a
        // dash or a number, or as the title's last word.
        tagged
            && ctx.prev(i).is_some_and(|p| {
                matches!(
                    ctx.toks[p].kind,
                    Kind::SegDash | Kind::Num { .. } | Kind::Decimal { .. }
                ) || (depth == 0
                    && !metadata_seen
                    && !(claim.is_some() && (0..i).any(|j| !ctx.skip[j] && ctx.marks_episode(j))))
            })
    })
}

/// `(special, from a title word)`. The second is set when the only
/// evidence is a marker ending the title text (`... Kekkon Special - 01`),
/// which a series named that way (`A Returner's Magic Should Be Special`)
/// can veto.
fn special(ctx: &Ctx, claim: Option<&EpisodeClaim>, seasons: &Seasons) -> (bool, bool) {
    if claim.is_some_and(|c| c.rule == ClaimRule::SpecialNumber || c.season == Some(0))
        || seasons.numbers == [0]
    {
        return (true, false);
    }
    // A tag naming a real season (`S02E03`) is a regular episode.
    let real_season = claim.is_some_and(|c| c.season.is_some_and(|s| s > 0));
    let mut metadata_seen = false;
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        let tok = &ctx.toks[i];
        if ctx.class[i].is_meta() {
            metadata_seen = true;
        }
        if !matches!(ctx.class[i], Class::Special | Class::Sp) || after_plus(ctx, i) {
            continue;
        }
        let prev = ctx.prev(i);
        let next = ctx.next(i);
        // `OVA Episode 02`, `OAD Ep 8`, `SP/OVA Episode 02`, `Special #01`,
        // `OVA E01`: the episode mark right after the marker numbers the
        // special. Also for a name that ends in the marker: the safe side.
        if !real_season
            && let Some(c) = claim
            && let Some(n) = next.filter(|&n| ctx.toks[n].depth == tok.depth)
            && ctx.number_after_mark(n) == Some(c.first as u32)
        {
            return (true, false);
        }
        if ctx.class[i] != Class::Special {
            continue;
        }
        // `(OVA)`, `[Special]`: a bracket holding only the marker.
        if tok.depth > 0
            && let Some(g) = ctx.group(tok.group)
            && ctx.content(g).len() == 1
        {
            return (true, false);
        }
        // ` - OVA`, `- 01 - Special`, `13.5 OVA`, `05 Special`, `E02 OVA`.
        let ends = ends_title(ctx, next);
        if prev.is_some_and(|p| {
            ctx.toks[p].kind == Kind::SegDash
                || matches!(ctx.toks[p].kind, Kind::Num { .. } | Kind::Decimal { .. })
                || matches!(ctx.class[p], Class::EpPrefix(..) | Class::HalfPrefix)
        }) && ends
        {
            return (true, false);
        }
        // `Show OVA-01`: a marker glued to its number is a special's.
        if let Some(d) = next
            && ctx.toks[d].kind == Kind::SegDash
            && ctx.toks[d].sep == Sep::None
            && ctx
                .next(d)
                .is_some_and(|n| ctx.toks[n].sep == Sep::None && ctx.num(n).is_some())
        {
            return (true, false);
        }
        // `- 05 - Something Special`: past an episode's dash the marker
        // ends the episode title.
        let past_episode_dash =
            claim.is_some() && (0..i).any(|j| !ctx.skip[j] && ctx.marks_episode(j));
        // `R.O.D (Read or Die) OVA (BD`, `Mob Psycho 100 Specials (BD`,
        // `... Kekkon Special - 01 ~ 03`: a marker ending the title text.
        if tok.depth == 0
            && !metadata_seen
            && ends
            && prev.is_some()
            && !real_season
            && !past_episode_dash
        {
            return (true, true);
        }
    }
    (false, false)
}

// ── Keywords ───────────────────────────────────────────────────────────

/// The number beside the movie word `i`: right after it (`Movie 02`, `Movie
/// #3`, `Movie No. 3`, `Movie II`), alone in the bracket after it (`Movie
/// (3)`), or as an ordinal (`3rd Movie`, `The Movie 2nd`). Never a bit depth
/// or a frame rate (`Movie 10 bit`, `Movie 60 FPS`).
fn film_number(ctx: &Ctx, i: usize) -> Option<i32> {
    let depth = ctx.toks[i].depth;
    let ordinal = |k: usize| match ctx.class[k] {
        Class::Ordinal(n) if n > 0 && english_ordinal(&ctx.toks[k].lower) => {
            (ctx.toks[k].depth == depth).then_some(n as i32)
        }
        _ => None,
    };
    if let Some(p) = ctx.prev(i)
        && let Some(n) = ordinal(p)
    {
        // `Show S1 + 2nd Movie` is a pack's extra film.
        let extra = ctx.prev(p).is_some_and(|b| ctx.toks[b].kind == Kind::Plus);
        return (!extra).then_some(n);
    }
    let mut k = ctx.next(i)?;
    if let Kind::Open(_) = ctx.toks[k].kind {
        let [only] = ctx.content(ctx.group(ctx.toks[k].group)?)[..] else {
            return None;
        };
        k = only;
    } else {
        if ctx.toks[k].kind == Kind::Hash || ctx.toks[k].lower == "no" {
            k = ctx.next(k)?;
        }
        if ctx.toks[k].depth != depth {
            return None;
        }
    }
    if let Class::Roman(n) = ctx.class[k] {
        return Some(n as i32);
    }
    if let Some(n) = ordinal(k) {
        return Some(n);
    }
    let (value, digits, _) = ctx.num(k)?;
    let measures = ctx
        .next(k)
        .is_some_and(|n| matches!(ctx.toks[n].lower.as_str(), "bit" | "bits" | "fps"));
    (value > 0 && digits <= 2 && !measures).then_some(value as i32)
}

/// `ParsedTitle::only_films`. A series is in the pack when the films are
/// joined to something (`+ 4 Movies`, `1-3 and films`), when the title says
/// so (`Series`, `TV`, a season), or when its episodes are not the films'
/// numbers (`1-51, Movies`).
fn only_films(ctx: &Ctx, out: &ParsedTitle) -> bool {
    let is = |i: usize, classes: &[Class]| classes.contains(&ctx.class[i]);
    let joined = |i: usize| {
        let before_and = ctx
            .prev(i)
            .filter(|&p| ctx.toks[p].kind == Kind::Amp || ctx.toks[p].lower == "and")
            .and_then(|p| ctx.prev(p));
        after_plus(ctx, i)
            || before_and.is_some_and(|p| !is(p, &[Class::Special, Class::Sp, Class::Extra]))
    };
    // `Movie 1~3`, `Movie Collection`. One film can be posted as a batch.
    let several = |i: usize| {
        let of_films = |n: usize| {
            let word = ctx.toks[n].lower.as_str();
            matches!(word, "collection" | "pack" | "trilogy" | "batch")
        };
        out.episodes
            .as_ref()
            .is_some_and(EpisodeClaim::spans_several)
            || ctx.next(i).is_some_and(of_films)
    };
    let films =
        |i: usize| (is(i, &[Class::Movies]) || is(i, &[Class::Movie]) && several(i)) && !joined(i);
    let says_the_series = |i: usize| match ctx.toks[i].lower.as_str() {
        "series" => true,
        // `TV Specials` are no series.
        "tv" => !ctx
            .next(i)
            .is_some_and(|n| is(n, &[Class::Special, Class::Sp, Class::Movie, Class::Movies])),
        _ => is(i, &[Class::SeasonWord]),
    };
    let read = || (0..ctx.toks.len()).filter(|&i| !ctx.skip[i]);
    let counts_films = (out.episodes.as_ref()).is_none_or(|claim| out.film == Some(claim.first));
    out.seasons.numbers.is_empty()
        && counts_films
        && read().any(films)
        && !read().any(says_the_series)
}

fn keywords(ctx: &Ctx, out: &mut ParsedTitle) {
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        let tok = &ctx.toks[i];
        let plus = ctx.prev(i).is_some_and(|p| ctx.toks[p].kind == Kind::Plus);
        match ctx.class[i] {
            Class::Batch => out.batch_keyword = true,
            Class::Collection => {
                let compound = ctx.prev(i).is_some_and(|p| {
                    matches!(
                        ctx.toks[p].lower.as_str(),
                        "complete"
                            | "ultimate"
                            | "perfect"
                            | "movie"
                            | "movies"
                            | "series"
                            | "bd"
                            | "blu-ray"
                            | "box"
                    )
                });
                let alone = tok.depth > 0
                    && ctx
                        .group(tok.group)
                        .is_some_and(|g| ctx.content(g).len() == 1);
                if compound || alone {
                    out.batch_keyword = true;
                }
            }
            Class::Movies if !plus => {
                out.batch_keyword = true;
                out.film = out.film.or_else(|| film_number(ctx, i));
            }
            Class::Movie if !plus => {
                out.movie = true;
                out.film = out.film.or_else(|| film_number(ctx, i));
            }
            Class::End => {
                out.end_marker = true;
                if tok.depth > 0 {
                    out.bracketed_end = true;
                }
            }
            Class::VolWord => {
                if let Some(k) = ctx.next(i)
                    && ctx.range_after(k, true).is_some()
                {
                    out.volume_range = true;
                }
                // `DanMachi - Vol. 5 (BD ...)`: one disc volume holds several
                // episodes.
                if tok.depth == 0
                    && ctx.next(i).is_some_and(|k| ctx.num(k).is_some())
                    && (0..ctx.toks.len()).any(|j| {
                        matches!(
                            ctx.toks[j].lower.as_str(),
                            "bd" | "bdrip" | "bluray" | "blu-ray" | "dvd" | "dvdrip" | "bdmv"
                        )
                    })
                {
                    out.volume_range = true;
                }
            }
            _ => {}
        }
        if series_and_more(ctx, i) {
            out.batch_keyword = true;
        }
        // `Season Pack`, `Full Season`, `Mini Batch`.
        if let Some(n) = ctx.next(i) {
            let pair = (tok.lower.as_str(), ctx.toks[n].lower.as_str());
            if matches!(
                pair,
                ("season", "pack") | ("full", "season") | ("complete", "series")
            ) {
                out.batch_keyword = true;
            }
        }
    }
}

// ── Ambiguous trailing number ──────────────────────────────────────────

/// Whether the number at `k` is a further volume of a list (`Vol.1 & 2`,
/// `Vol 1, 2 and 3`): the disc's number, as the first one is.
fn lists_a_volume(ctx: &Ctx, k: usize) -> bool {
    let mut at = k;
    loop {
        let before = ctx.prev(at).filter(|&joint| {
            matches!(ctx.toks[joint].kind, Kind::Amp | Kind::Comma)
                || ctx.toks[joint].lower == "and"
        });
        let Some(number) = before
            .and_then(|joint| ctx.prev(joint))
            .filter(|&n| ctx.num(n).is_some())
        else {
            return false;
        };
        if ctx
            .prev(number)
            .is_some_and(|w| ctx.class[w] == Class::VolWord)
        {
            return true;
        }
        at = number;
    }
}

/// A bare number after the title that no rule placed: before a subtitle
/// dash (`86 - Eighty Six`, `Cyborg 009 - Legend`), before a bracket
/// (`Mob Psycho 100 (BD)`, `Dark_Gathering_24_[`), at the very end
/// (`MAX 13`), before metadata (`Dragon.Ball.043.480p`) or an end marker
/// (`Dark_Gathering_25_Final_`), or before an episode title (`Show 23
/// 'Title'`, `Show 095 Title Words`).
fn ambiguous_number(ctx: &Ctx) -> Option<i32> {
    // The last bare number before the metadata, as Sonarr's bare absolute
    // pattern reads it: `Show 99 (extra) 12 (1080p)` is 12.
    let mut found = None;
    let mut found_at = 0;
    for k in 0..ctx.toks.len() {
        if ctx.skip[k] || ctx.toks[k].depth > 0 {
            continue;
        }
        // Past the title: metadata at top level ends the search
        // (`1080p NF WEB-DL AAC2.0 H.264 (Japanese Sub)` has no title number).
        if ctx.class[k].is_meta() {
            return found;
        }
        // `Show 2 (2023) - 05 The Title`: a number after a later dash is
        // the episode, so one before it is the title's.
        if ctx.toks[k].kind == Kind::SegDash && ctx.next(k).is_some_and(|n| ctx.num(n).is_some()) {
            found = None;
            continue;
        }
        let Some((value, digits, _)) = ctx.num(k) else {
            continue;
        };
        if digits > 4 || is_year(value, digits) {
            continue;
        }
        // `H.264` split by mixed delimiters: the codec's number (`Beyblade
        // X 136` is the title's).
        if ctx.toks[k].sep == Sep::Dot
            && matches!(value, 264 | 265)
            && ctx
                .prev(k)
                .is_some_and(|p| matches!(ctx.toks[p].lower.as_str(), "h" | "x"))
        {
            continue;
        }
        // A marked number (`+ Ep. 0`, `#5`, `Part 2`, `Season 2`, `Vol 3`)
        // or the right side of a pair (`06-05`) is not the title's. After
        // a season already named (`The Final Season 05`, `2nd Season 05`)
        // the number is the episode, as `title_zone` reads it.
        if ctx.prev(k).is_some_and(|p| {
            let named_season = ctx.class[p] == Class::SeasonWord
                && ctx.prev(p).is_some_and(|q| {
                    matches!(ctx.class[q], Class::Ordinal(_) | Class::WordNumber(_))
                        || ctx.toks[q].lower == "final"
                });
            !named_season
                && matches!(
                    ctx.class[p],
                    Class::EpisodeWord
                        | Class::PartWord
                        | Class::SeasonWord
                        | Class::VolWord
                        | Class::Batch
                )
                || matches!(ctx.toks[p].kind, Kind::Hash | Kind::Plus | Kind::RangeOp)
        }) {
            continue;
        }
        if lists_a_volume(ctx, k) || resolution_after_year(ctx, k) || ctx.in_a_sum(k) {
            continue;
        }
        // `Doraemon - 1986.07.18 (0875)`: a date's parts.
        if ctx.toks[k].sep == Sep::Dot
            && ctx.prev(k).is_some_and(|p| {
                ctx.toks[p].sep == Sep::Dot
                    && ctx
                        .prev(p)
                        .is_some_and(|y| ctx.num(y).is_some_and(|(v, d, _)| is_year(v, d)))
            })
        {
            continue;
        }
        let mut n = ctx.next(k);
        if let Some(v) = n
            && matches!(ctx.class[v], Class::Version(_))
        {
            n = ctx.next(v);
        }
        let hit = match n {
            // A number ending the name only when no bracketed one came
            // before it, or only a bracketed year stands between them:
            // `Cyborg 009 (1979) 31` is the name, its year and the episode.
            None => {
                digits >= 2 && (found.is_none() || only_bracketed_years_between(ctx, found_at, k))
            }
            Some(j) => match ctx.toks[j].kind {
                Kind::Open(_) => true,
                // `Stand By Me Doraemon 2 - Movie`: the number is the title's,
                // and so it is before an episode written with a mark
                // (`Steins;Gate 0 - 23β`). `Bleach 207 - 12th Division's New
                // Captain` and `One Piece 160 - 10% Survival Rate!` are
                // episode titles, `Gundam 00 - 2nd Season` a season.
                Kind::SegDash => ctx.next(j).is_some_and(|w| {
                    ctx.is_figure(w)
                        || ctx.toks[w].is_word()
                            && ctx.class[w] != Class::Movie
                            && (!ctx.toks[w].text.starts_with(|c: char| c.is_ascii_digit())
                                || digits >= 2
                                    && value > 0
                                    && matches!(ctx.class[w], Class::Ordinal(1..))
                                    && ctx.next(w).is_some_and(|t| ctx.class[t] == Class::Plain))
                }),
                // Scene names put metadata right after it:
                // `Dragon.Ball.043.V2.480p.DBox`; an episode title follows a
                // quote (`Fullmetal Alchemist 23 'Heart of Steel'`) or a
                // zero-padded number (`Holo no Graffiti 095 Going Wild`,
                // never a 4-digit title number such as `Gundam 0083`).
                _ => {
                    // Before an episode title the number follows a plain
                    // title word: not a title opening with its own number
                    // (`009 Re-Cyborg`), not a movie's (`Detective Conan
                    // Movie 02 The Fourteenth Target`), not a group of
                    // `80,000`. `00` and `00N` are a title's (`Gundam 00
                    // the Movie`, `Cyborg 009 Call of Justice`).
                    let after_title_word = ctx.prev(k).is_some_and(|p| {
                        ctx.toks[p].is_word()
                            && ctx.toks[p].depth == 0
                            && matches!(ctx.class[p], Class::Plain | Class::Of)
                    }) && ctx.toks[k].sep != Sep::None
                        && value > 0;
                    // `[EA]Dark_Gathering_25_Final_`: a pack's last
                    // episode, marked as the end.
                    digits >= 2
                        && (ctx.class[j].is_meta()
                            || ctx.class[j] == Class::End
                            || after_title_word
                                && (matches!(ctx.toks[j].text.as_str(), "'" | "\"")
                                    || digits <= 3
                                        && (digits == 2 || value >= 10)
                                        && ctx.toks[k].text.starts_with('0')
                                        && ctx.toks[j].is_word()
                                        && ctx.class[j] == Class::Plain))
                }
            },
        };
        if hit {
            // `Show 05 - Ghost 13 [1080p]`: a number before ` - <words>`
            // is the episode before an episode title; nothing after counts.
            if n.is_some_and(|j| ctx.toks[j].kind == Kind::SegDash) {
                return Some(value as i32);
            }
            found = Some(value as i32);
            found_at = k;
        }
    }
    found
}

/// A number where a library file's name writes its episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// The rules read another number, or could.
    Contested,
    /// No other number is in question.
    Alone,
}

/// Whether number `k` stands where a person's own library writes the
/// episode, and any other number is its title's: before a dash (`1075 - 20
/// Years Worth of Prayers!`, `Show 23 - The Origin of Blind Obedience -
/// 2`) or, opening the name, before a dot (`23. Title`). A later number is
/// the episode after all when it is zero-padded (`86 - Eighty Six - 05`), or
/// follows a dash or ends its part of the name and is as wide as this one:
/// this one may be the show's (`86 - Eighty Six - 12`), a season's or a
/// sequel's (`02 - 10 Title`, `Digimon Adventure 02 - 13 His Master's
/// Voice`). No season or sequel has three digits, so before a title that
/// goes on such a number stands (`151 - 100 Million Man!`). Whether a number
/// that opens the name or follows the show's is itself the show's, only the
/// series' names can say.
fn episode_slot(
    ctx: &Ctx,
    k: usize,
    claim: Option<&EpisodeClaim>,
    ambiguous: Option<i32>,
) -> Option<Slot> {
    ctx.episode_num(k)?;
    let (_, digits, _) = ctx.num(k)?;
    if ctx.skip[k] || ctx.toks[k].depth > 0 {
        return None;
    }
    let n = ctx.next(k)?;
    let dashed = ctx.toks[n].kind == Kind::SegDash && ctx.toks[n].sep != Sep::None;
    let end = ctx.toks[k].end;
    let dotted = k == 0
        && ctx.text.get(end) == Some(&'.')
        && ctx.text.get(end + 1).is_some_and(|c| c.is_whitespace());
    if !dashed && !dotted {
        return None;
    }
    // The number the rules read: a dash's or `#2`, a bare one, or none (a
    // dash's number before more title words, which a file name still reads).
    let after = |kinds: &[Kind], value: Option<i32>| {
        (k + 1..ctx.toks.len()).find(|&j| {
            !ctx.skip[j]
                && ctx.toks[j].depth == 0
                && ctx
                    .num(j)
                    .is_some_and(|(v, ..)| value.is_none_or(|value| v as i32 == value))
                && (kinds.is_empty()
                    || ctx
                        .prev(j)
                        .is_some_and(|p| kinds.contains(&ctx.toks[p].kind)))
        })
    };
    let other = match (claim, ambiguous) {
        (Some(c), _) => {
            let one_number = c.first == c.last && c.list.is_empty();
            let unmarked = matches!(c.rule, ClaimRule::Dash | ClaimRule::EpisodeWord);
            if !one_number || !unmarked {
                return None;
            }
            Some(after(&[Kind::SegDash, Kind::Hash], Some(c.first))?)
        }
        (None, Some(bare)) => Some(after(&[], Some(bare))?),
        (None, None) => after(&[Kind::SegDash], None),
    };
    let first_title_token = if dashed { ctx.next(n) } else { Some(n) };
    let Some(j) = other else {
        let named = first_title_token.is_some_and(|w| ctx.class[w] != Class::Movie);
        return (k == 0 && named && (dashed || digits >= 2)).then_some(Slot::Alone);
    };
    let (_, other_digits, _) = ctx.num(j)?;
    let title_goes_on = !ctx.boundary_after(j);
    // `86 - 5`: two numbers and nothing else say nothing about which.
    let has_title = title_goes_on || first_title_token != Some(j);
    let after_dash = ctx
        .prev(j)
        .is_some_and(|p| ctx.toks[p].kind == Kind::SegDash);
    let wins = has_title && other_digits < digits || title_goes_on && (digits >= 3 || !after_dash);
    (wins && !ctx.zero_padded(j)).then_some(Slot::Contested)
}

/// A number written before the one a claim reads ([`numbers_before`]).
#[derive(Debug, Clone)]
pub(super) struct EarlierNumber {
    pub value: i32,
    /// Its token, as in `anchors::Word::token`.
    pub token: usize,
    /// Its value and digits when it is zero-padded, as an episode's is.
    pub padded: Option<(u32, u8)>,
    /// A dash comes before it.
    pub set_off: bool,
    /// No other word or number comes between it and the claim's.
    pub ends_the_name: bool,
}

/// The numbers other than the claim's written before token `end`, where its
/// own is: each may be the episode, and the claim's its title's. In the open
/// or alone in a bracket. A year is none, and neither is a season's, a part's
/// or a volume's number.
fn numbers_before(ctx: &Ctx, end: usize, claim: &EpisodeClaim) -> Vec<EarlierNumber> {
    let class_before = |i: usize| ctx.prev(i).map(|p| ctx.class[p]);
    let alone = |i: usize| {
        ctx.prev(i)
            .is_some_and(|p| matches!(ctx.toks[p].kind, Kind::Open(_)))
            && ctx
                .next(i)
                .is_some_and(|n| matches!(ctx.toks[n].kind, Kind::Close(_)))
    };
    let is_bracket = |k: usize| matches!(ctx.toks[k].kind, Kind::Open(_) | Kind::Close(_));
    let set_off = |i: usize| {
        let mut before = (0..i).rev().filter(|&k| !ctx.skip[k] && !is_bracket(k));
        before
            .next()
            .is_some_and(|k| matches!(ctx.toks[k].kind, Kind::SegDash | Kind::LeadDash))
    };
    let ends_the_name = |i: usize| {
        (i + 1..end).filter(|&k| !ctx.skip[k]).all(|k| {
            ctx.episode_num(k).is_none() && !(ctx.toks[k].is_word() && ctx.class[k] == Class::Plain)
        })
    };
    (0..end)
        .filter(|&i| !ctx.skip[i] && (ctx.toks[i].depth == 0 || alone(i)))
        .filter(|&i| {
            !matches!(
                class_before(i),
                Some(Class::SeasonWord | Class::PartWord | Class::VolWord)
            )
        })
        .filter_map(|i| {
            let value = ctx.episode_num(i)?;
            Some(EarlierNumber {
                value: value as i32,
                token: i,
                padded: ctx
                    .num(i)
                    .filter(|_| ctx.zero_padded(i))
                    .map(|(v, d, _)| (v, d)),
                set_off: set_off(i),
                ends_the_name: ends_the_name(i),
            })
        })
        .filter(|n| n.value > 0 && !(claim.first..=claim.last).contains(&n.value))
        .collect()
}

/// The token of the number `claim` reads. Where several tokens write it, the
/// last: a wrong one only finds more numbers before it.
fn claimed_number(ctx: &Ctx, claim: &EpisodeClaim, by_dash: Option<usize>) -> Option<usize> {
    if claim.rule == ClaimRule::Dash {
        return by_dash;
    }
    let first = claim.first as u32;
    (0..ctx.toks.len()).rev().find(|&i| {
        !ctx.skip[i]
            && (ctx.num(i).is_some_and(|(v, ..)| v == first)
                || matches!(ctx.class[i], Class::EpPrefix(v, _) if v == first))
    })
}

/// Whether the tokens strictly between `from` and `to` are bracketed years
/// and nothing else (`(1979)`).
fn only_bracketed_years_between(ctx: &Ctx, from: usize, to: usize) -> bool {
    to > from + 1
        && (from + 1..to).all(|j| {
            let tok = &ctx.toks[j];
            matches!(tok.kind, Kind::Open(_) | Kind::Close(_))
                || tok.depth > 0 && ctx.num(j).is_some_and(|(v, d, _)| is_year(v, d))
        })
}

/// A standard height written without its `p`.
fn is_bare_height(value: u32) -> bool {
    matches!(value, 480 | 576 | 720 | 1080 | 2160)
}

/// `Violet.Evergarden.Gaiden.2019.1080..Dual.Audio`: a height between the
/// name's year and the metadata is the resolution, no episode, unless the
/// title writes another (`One.Piece.1999.1080.WEB.720p`).
fn resolution_after_year(ctx: &Ctx, k: usize) -> bool {
    ctx.num(k).is_some_and(|(value, ..)| is_bare_height(value))
        && !ctx
            .class
            .iter()
            .any(|class| matches!(class, Class::Resolution(_)))
        && ctx
            .prev(k)
            .and_then(|p| ctx.num(p))
            .is_some_and(|(value, digits, _)| is_year(value, digits))
        && ctx.next(k).is_some_and(|n| ctx.class[n].is_meta())
}

/// A standard height written without `p` (`10-bit 1080 BluRay`), read
/// as a resolution only beside metadata and only when it is not the
/// episode (One Piece's `- 1080` is claimed first).
fn bare_resolution(ctx: &Ctx, claim: Option<&EpisodeClaim>) -> Option<u32> {
    if let Some(value) = ctx.groups.iter().find_map(|g| lone_height(ctx, g))
        && claim.is_none_or(|c| c.first != value as i32 && c.last != value as i32)
    {
        return Some(value);
    }
    for k in 0..ctx.toks.len() {
        if ctx.skip[k] {
            continue;
        }
        let Some((value, _, _)) = ctx.num(k) else {
            continue;
        };
        if !is_bare_height(value)
            || claim.is_some_and(|c| c.first == value as i32 || c.last == value as i32)
        {
            continue;
        }
        let beside_meta = [ctx.prev(k), ctx.next(k)]
            .into_iter()
            .flatten()
            .any(|n| ctx.class[n].is_meta());
        if beside_meta {
            return Some(value);
        }
    }
    None
}

// ── Title ──────────────────────────────────────────────────────────────

/// Everything the title says about which show it is, up to the episode or
/// the metadata: season and part markers, ` - ` subtitles and ` / `
/// alternates kept (`Mob Psycho 100 II`, `Kimetsu no Yaiba - Yuukaku-hen`,
/// `FX战士久留美 / FX Senshi Kurumi-chan`), round-bracket notes and a bare
/// number ending the zone left out (`Mob Psycho 100 (BD)` is `Mob
/// Psycho`). A title written only in brackets
/// (`[Airota][Yuru Camp Season 3][01]`) is read from the first bracket
/// holding a title word, and the number it ends in stays when the episode
/// has a bracket of its own (`[Mob Psycho 100][07]`).
fn series_title(ctx: &Ctx, claim: Option<&EpisodeClaim>) -> Option<TitleZone> {
    let top = top_level(ctx);
    if top
        .iter()
        .any(|&i| ctx.toks[i].is_word() || ctx.num(i).is_some())
    {
        return title_zone(ctx, &top, false);
    }
    let episode_apart =
        claim.is_some_and(|c| matches!(c.rule, ClaimRule::Bracket | ClaimRule::Tag));
    // Bracket-only: the title brackets before the first bracket that is
    // not one (`[2019]`, `[01]`, `[1080P]`); the first with Latin letters
    // when several (`[GM-Team][国漫][Anime Title]`, `[SweetSub][冰之城墙][Koori
    // no Jouheki]`).
    let mut titles: Vec<TitleZone> = Vec::new();
    for g in ctx.groups {
        let content: Vec<usize> = ctx
            .content(g)
            .into_iter()
            .filter(|&i| !ctx.skip[i])
            .collect();
        if content.is_empty() {
            continue;
        }
        // `[10月新番]`, `[国漫]`: a fansub's season or genre note.
        let note = {
            let text = ctx.inner_text(g);
            text.contains("新番") || matches!(text.as_str(), "国漫" | "國漫")
        };
        let titled = !note
            && content.iter().any(|&i| {
                ctx.toks[i].is_word() && ctx.class[i] == Class::Plain && !is_crc(&ctx.toks[i].text)
            });
        match titled
            .then(|| title_zone(ctx, &content, episode_apart))
            .flatten()
        {
            Some(title) => titles.push(title),
            None if !titles.is_empty() => break,
            None => {}
        }
    }
    let latin = titles
        .iter()
        .position(|t| t.text.chars().any(|c| c.is_ascii_alphabetic()));
    latin
        .or((!titles.is_empty()).then_some(0))
        .map(|at| titles.swap_remove(at))
}

/// A fraction written where a name ends or an episode goes, before the
/// metadata (`Burn the Witch - #0.8 (1080p)`, `Burn the Witch 0.8 -
/// Special`, `[BURN THE WITCH][0.8]`). Not an episode, and
/// [`series_title`] leaves it out: only the names of a franchise can say
/// whether it is a part of one. The `S01` an indexer adds goes right behind
/// the name (`Evangelion 1.0 S01 (1.11)`), so the name ends before it too.
fn loose_fraction(ctx: &Ctx) -> Option<String> {
    let added_tag = lone_first_season_tag(ctx).filter(|&i| ctx.toks[i].depth == 0);
    let mut named = false;
    for i in (0..ctx.toks.len()).filter(|&i| !ctx.skip[i]) {
        let tok = &ctx.toks[i];
        if !named {
            named = tok.is_word() && !ctx.class[i].is_meta();
            continue;
        }
        if tok.depth == 0 && ctx.class[i].is_meta() {
            return None;
        }
        let alone = tok.depth == 0
            || ctx
                .group(tok.group)
                .is_some_and(|g| ctx.content(g).iter().all(|&c| c == i));
        let ends = ctx.next(i).is_none_or(|n| {
            added_tag == Some(n)
                || matches!(
                    ctx.toks[n].kind,
                    Kind::Open(_) | Kind::Close(_) | Kind::SegDash
                )
        });
        if alone && ends {
            if matches!(tok.kind, Kind::Decimal { .. }) {
                return Some(tok.lower.clone());
            }
            if ctx.class[i] == Class::HalfPrefix && tok.lower.contains('.') {
                let number = tok.lower.trim_start_matches(char::is_alphabetic);
                return Some(number.to_string());
            }
        }
    }
    None
}

/// Alternate names the title writes beside its main name, for
/// `ParsedTitle::name_zones`: a bracket holding only title words
/// (`Kimetsu no Yaiba (Demon Slayer) - 05`, the other title brackets of
/// `[SweetSub][冰之城墙][Koori no Jouheki][18]`), the words a name goes on
/// with past such a bracket (`continued_name`), and a ` | ` tail after
/// the metadata (`Show - 01 (1080p) | Alt Title`). The leading group, the
/// group and the main name itself are never notes.
fn name_notes(
    ctx: &Ctx,
    group: Option<&str>,
    main: Option<&str>,
    carried_on: Option<&str>,
) -> Vec<String> {
    let is_main = |text: &str| main.is_some_and(|m| m.eq_ignore_ascii_case(text));
    let is_group = |text: &str| group.is_some_and(|g| g.eq_ignore_ascii_case(text));
    let mut notes: Vec<String> = Vec::new();
    let push = |text: String, notes: &mut Vec<String>| {
        if !text.is_empty()
            && !is_main(&text)
            && !is_group(&text)
            && !notes.iter().any(|n| n.eq_ignore_ascii_case(&text))
        {
            notes.push(text);
        }
    };
    for g in ctx.groups.iter().filter(|g| holds_a_name(ctx, g)) {
        push(ctx.inner_text(g), &mut notes);
    }
    if let Some(text) = carried_on {
        push(text.to_string(), &mut notes);
    }
    // A ` | ` / ` / ` tail at top level, past the main name.
    let top = top_level(ctx);
    if let Some(at) = top
        .iter()
        .rposition(|&i| ctx.toks[i].kind == Kind::Alt && ctx.toks[i].sep != Sep::None)
    {
        let mut words: Vec<&str> = Vec::new();
        for &i in &top[at + 1..] {
            let tok = &ctx.toks[i];
            let title_word = tok.is_word() && matches!(ctx.class[i], Class::Plain | Class::Of);
            if !(title_word || tok.num().is_some()) {
                if words.is_empty() {
                    continue;
                }
                break;
            }
            words.push(&tok.text);
        }
        let text = words.join(" ");
        let inside_main = main.is_some_and(|m| m.to_lowercase().contains(&text.to_lowercase()));
        if words
            .iter()
            .any(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 2)
            && !inside_main
        {
            push(text, &mut notes);
        }
    }
    notes
}

/// The tokens outside every bracket.
fn top_level(ctx: &Ctx) -> Vec<usize> {
    (0..ctx.toks.len())
        .filter(|&i| !ctx.skip[i] && ctx.toks[i].depth == 0)
        .collect()
}

/// Whether a bracket holds title words and nothing else: an alternate name.
fn holds_a_name(ctx: &Ctx, g: &Group) -> bool {
    if g.kind == '{' {
        return false;
    }
    let content = ctx.content(g);
    let titled = content.iter().any(|&i| {
        ctx.toks[i].is_word()
            && ctx.class[i] == Class::Plain
            && ctx.toks[i]
                .text
                .chars()
                .filter(|c| c.is_alphabetic())
                .count()
                >= 2
            && !is_crc(&ctx.toks[i].text)
    });
    titled
        && content.iter().all(|&i| match ctx.toks[i].kind {
            Kind::Word => matches!(ctx.class[i], Class::Plain | Class::Of),
            Kind::Num { .. } => true,
            Kind::Other | Kind::Amp | Kind::Comma | Kind::Colon | Kind::LeadDash => true,
            Kind::SegDash | Kind::Alt => true,
            _ => false,
        })
}

/// What a name goes on with after the bracketed alternate name it stopped
/// at: `Full Diamond & Pearl` of `Pocket Monsters (Pokemon) - Full Diamond
/// & Pearl (Eps 1-193 + ...)`. A note and no part of the main name, since
/// it may as well be an arc (`- Indigo League`) or the release's own words
/// (`- Full Original Series`). Only right after the bracket and a dash, and
/// only from a title word on: a number there is the episode (`- 0127c -`).
fn continued_name(ctx: &Ctx, main: &TitleZone) -> Option<String> {
    let open = main.stopped_at?;
    let Kind::Open(_) = ctx.toks[open].kind else {
        return None;
    };
    let g = ctx
        .group(ctx.toks[open].group)
        .filter(|g| holds_a_name(ctx, g))?;
    let top = top_level(ctx);
    let past = top.iter().position(|&i| i > g.close)?;
    let (&dash, rest) = top[past..].split_first()?;
    let first = *rest.first()?;
    let goes_on = ctx.toks[dash].kind == Kind::SegDash
        && ctx.toks[first].text.starts_with(char::is_alphabetic)
        && matches!(ctx.class[first], Class::Plain | Class::Of);
    if !goes_on {
        return None;
    }
    title_zone(ctx, rest, false).map(|zone| zone.text)
}

/// `ParsedTitle::beside_name`: what stands where the name stopped, a dash, a
/// year and a bracketed alternate name aside. `claimed`: the episode's
/// number.
fn beside_name(ctx: &Ctx, name: &TitleZone, claimed: Option<usize>) -> Option<BesideName> {
    let top = top_level(ctx);
    let past = |end: usize| top.iter().copied().find(|&i| i > end);
    let mut at = name.stopped_at?;
    // `Show 2.0 1080p`: the zone reads past a decimal it doesn't keep.
    let decimal = |i: usize| matches!(ctx.toks[i].kind, Kind::Decimal { .. });
    if ctx
        .prev(at)
        .is_some_and(|p| ctx.toks[p].depth == 0 && decimal(p))
    {
        return Some(BesideName::Words);
    }
    loop {
        let end = match ctx.toks[at].kind {
            Kind::Open(_) => {
                let g = ctx.group(ctx.toks[at].group)?;
                let only = match ctx.content(g)[..] {
                    [only] => Some(only),
                    _ => None,
                };
                // `Show (2)`.
                if let Some(number) = only.and_then(|i| ctx.episode_num(i)) {
                    return (claimed != only).then_some(BesideName::Number(number as i32));
                }
                let year = only
                    .and_then(|i| ctx.num(i))
                    .is_some_and(|(value, digits, _)| is_year(value, digits));
                if !year && !holds_a_name(ctx, g) {
                    return None;
                }
                g.close
            }
            Kind::SegDash | Kind::LeadDash | Kind::Hash => at,
            _ => match ctx.num(at) {
                Some((value, digits, _)) if is_year(value, digits) => at,
                // `01-12`: a pack's episodes.
                Some(_)
                    if ctx
                        .next(at)
                        .is_some_and(|n| ctx.toks[n].kind == Kind::RangeOp) =>
                {
                    return None;
                }
                Some((value, ..)) => {
                    return (claimed != Some(at)).then_some(BesideName::Number(value as i32));
                }
                None => {
                    let word = ctx.toks[at].is_word()
                        && matches!(ctx.class[at], Class::Plain | Class::Of | Class::Roman(_));
                    return (word || decimal(at)).then_some(BesideName::Words);
                }
            },
        };
        at = past(end)?;
    }
}

/// `ParsedTitle::alternates`.
fn alternates(ctx: &Ctx, name: &TitleZone) -> Vec<String> {
    let bars: Vec<usize> = top_level(ctx)
        .into_iter()
        .filter(|&i| {
            name.stopped_at.is_some_and(|end| i > end)
                && ctx.toks[i].kind == Kind::Alt
                && ctx.toks[i].sep != Sep::None
        })
        .collect();
    let ends = bars.iter().skip(1).map(|&i| ctx.toks[i].start);
    bars.iter()
        .zip(ends.chain([ctx.text.len()]))
        .map(|(&bar, end)| ctx.text[ctx.toks[bar].end..end].iter().collect::<String>())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .collect()
}

/// Whether a bracket opens at `open` and starts with a range of episodes
/// (`(01-12)`, `[01-12 Fin]`), as [`bracket_claim`] reads one.
fn opens_a_range(ctx: &Ctx, open: usize) -> bool {
    matches!(ctx.toks[open].kind, Kind::Open(_))
        && ctx.group(ctx.toks[open].group).is_some_and(|g| {
            g.kind != '{'
                && ctx.content(g).first().is_some_and(|&first| {
                    ctx.episode_num(first).is_some() && ctx.range_after(first, true).is_some()
                })
        })
}

/// The words [`title_zone`] read, and the token it stopped at (`None` at
/// the end of the run).
struct TitleZone {
    text: String,
    stopped_at: Option<usize>,
}

/// The title words of one run of tokens (top level, or one bracket's
/// content), up to the first token that opens the episode or the
/// metadata. `last_number_is_name`: the episode is somewhere else, so a
/// number ending the run is not its place.
fn title_zone(ctx: &Ctx, run: &[usize], last_number_is_name: bool) -> Option<TitleZone> {
    // A word that can follow a title number and keep the title going
    // (`Mob Psycho 100 III`, `100 Season 1`, `Kaiju No. 8 Specials`), unlike
    // metadata, a version, `Final` / `END`, or an episode mark.
    let title_word = |j: usize| {
        ctx.toks[j].is_word()
            && !ctx.class[j].is_meta()
            && !matches!(
                ctx.class[j],
                Class::Tag { .. }
                    | Class::EpPrefix(..)
                    | Class::SpecialNum(_)
                    | Class::HalfTag(_)
                    | Class::HalfPrefix
                    | Class::Version(_)
                    | Class::Batch
                    | Class::End
                    | Class::Extra
                    | Class::CjkEpisode
            )
    };
    let mut out = String::new();
    // What joins the next piece: the dash or slash read just before it,
    // else its own separator (glued pieces stay glued: `Sound!`, `Let's`,
    // `喜歡你的100個`).
    let mut sep: Option<&str> = None;
    let push = |out: &mut String, sep: &mut Option<&str>, tok: &super::lexer::Tok| {
        let joiner = sep.take().unwrap_or(match tok.sep {
            Sep::None | Sep::Start => "",
            _ => " ",
        });
        if !out.is_empty() {
            out.push_str(joiner);
        }
        out.push_str(&tok.text);
    };
    // Where trailing punctuation began (`Master Mosquiton \`99`), cut at
    // the end; a word or number clears it.
    let mut punct_from: Option<usize> = None;
    let mut inner_bracket = false;
    let mut stopped_at: Option<usize> = None;
    let mut in_extras = false;
    for (at, &i) in run.iter().enumerate() {
        let tok = &ctx.toks[i];
        let next = run.get(at + 1).copied();
        let next_num = next.is_some_and(|n| ctx.num(n).is_some());
        if inner_bracket {
            // The `】` of a bracket inside a word, already read.
            inner_bracket = false;
            continue;
        }
        if let Kind::Open(_) = tok.kind
            && !out.is_empty()
            && tok.sep == Sep::None
            && let Some(g) = ctx.group(tok.group)
            && ctx
                .toks
                .get(g.close + 1)
                .is_some_and(|t| t.sep == Sep::None && t.is_word())
        {
            // `用【循環利息】強制收回借出的魔力`: a bracket glued inside a
            // word is part of it.
            out.push('[');
            out.push_str(&ctx.inner_text(g));
            out.push(']');
            inner_bracket = true;
            punct_from = None;
            continue;
        }
        if let Kind::Open(_) = tok.kind
            && !out.is_empty()
            && let Some(g) = ctx.group(tok.group)
            && ctx
                .content(g)
                .iter()
                .all(|&c| ctx.toks[c].is_word() && matches!(ctx.class[c], Class::Plain | Class::Of))
            && ctx.toks.get(g.close + 1).is_some_and(|t| {
                t.depth == 0 && title_word(g.close + 1) && ctx.class[g.close + 1] == Class::Plain
            })
        {
            // `Kimetsu no Yaiba (Demon Slayer) Mugen Ressha-hen - 05`: a note
            // inside the name; the name goes on after it.
            inner_bracket = true;
            continue;
        }
        if matches!(tok.kind, Kind::Open(_) | Kind::Close(_)) {
            if out.is_empty() {
                continue;
            }
            stopped_at = Some(i);
            break;
        }
        // `U-17`, `Ranma 1/2`: a dash glued to a word and a number, or a
        // slash glued between two numbers, is part of the name.
        let prev_num = at > 0 && ctx.num(run[at - 1]).is_some();
        let glued = tok.sep == Sep::None
            && !out.is_empty()
            && next.is_some_and(|n| ctx.toks[n].sep == Sep::None && next_num);
        let glued_dash = glued && tok.kind == Kind::SegDash;
        let glued_slash = glued && tok.kind == Kind::Alt && prev_num;
        let cjk_episode = tok.text == "第"
            && run
                .get(at + 2)
                .is_some_and(|&c| ctx.class[c] == Class::CjkEpisode);
        let episode_mark = matches!(
            ctx.class[i],
            Class::Tag { .. }
                | Class::EpPrefix(..)
                | Class::SpecialNum(_)
                | Class::HalfTag(_)
                | Class::HalfPrefix
                | Class::CjkEpisode
        ) || cjk_episode
            || (ctx.class[i] == Class::EpisodeWord
                && next.is_some_and(|n| {
                    ctx.num(n).is_some() || matches!(ctx.toks[n].kind, Kind::Decimal { .. })
                }))
            || (matches!(tok.kind, Kind::SegDash | Kind::Hash) && next_num && !glued_dash);
        let metadata =
            ctx.class[i].is_meta() || matches!(ctx.class[i], Class::Version(_) | Class::Batch);
        if episode_mark || metadata {
            // Metadata before the title is skipped (`REPACK Show.S01E01`);
            // a name that opens with its episode names no show
            // (`S02E04E05.720p.BluRay-FUTV`: the rest is metadata or the
            // episode's own title).
            if out.is_empty() && metadata {
                continue;
            }
            stopped_at = Some(i);
            break;
        }
        // `[Group]  S01 [BDMV] Show`: a season tag before the brackets
        // before the name.
        if out.is_empty()
            && matches!(ctx.class[i], Class::SeasonShort(_))
            && ctx
                .toks
                .get(i + 1)
                .is_some_and(|t| matches!(t.kind, Kind::Open(_)))
        {
            continue;
        }
        // Extras a pack lists beside its season are no part of the name
        // (`Show - S01+OVA`, `Show + 2 Specials S01`). It goes on with the
        // season, or behind a dash or a ` | ` (`Show S01 + OVA | Alternate
        // Title`).
        if in_extras {
            let season = names_season(ctx, i);
            let more = matches!(tok.kind, Kind::SegDash | Kind::Alt)
                && tok.sep != Sep::None
                && next.is_some_and(|n| !is_extras_word(ctx, n));
            if !season && !more {
                continue;
            }
            in_extras = false;
            sep = season.then_some(" ");
        }
        let word = tok.is_word();
        let number = ctx.num(i);
        match tok.kind {
            Kind::SegDash if glued_dash => sep = Some("-"),
            Kind::Alt if glued_slash => sep = Some("/"),
            Kind::SegDash if !out.is_empty() => sep = Some(" - "),
            Kind::Alt if !out.is_empty() => sep = Some(" / "),
            // `KIZUMONOGATARI -Koyomi Vamp-`.
            Kind::LeadDash if !out.is_empty() => sep = Some(" "),
            Kind::Plus if !out.is_empty() && lists_extras(ctx, i) => {
                in_extras =
                    run[..at].iter().any(|&j| names_season(ctx, j)) || extras_before_season(ctx, i);
            }
            // In-title punctuation (`Sound!`, `Let's & Go!!`, `Diamond no
            // Ace: Act II`, `Tensei Kizoku, Kantei Skill`).
            Kind::Other | Kind::Amp | Kind::Comma | Kind::Colon if !out.is_empty() => {
                let start = out.len();
                push(&mut out, &mut sep, tok);
                if !matches!(tok.text.as_str(), "!" | "?") {
                    punct_from.get_or_insert(start);
                }
            }
            // `2.5 Dimensional Seduction`, `Evangelion 1.0 You Are (Not)
            // Alone`: a decimal before a title word is the name's.
            Kind::Decimal { .. }
                if (out.is_empty() || tok.sep != Sep::None)
                    && next.is_some_and(|n| {
                        ctx.toks[n].depth == tok.depth
                            && title_word(n)
                            && ctx.class[n] == Class::Plain
                    }) =>
            {
                push(&mut out, &mut sep, tok);
                punct_from = None;
            }
            _ if word || number.is_some() => {
                if let Some((value, digits, _)) = number {
                    // A number ending the zone (`Mob Psycho 100 (BD)`, `Show
                    // 05 [1080p]`), opening a range (`01-25`) or a padded
                    // one before more words (`Title 01 Episode Name`) is the
                    // episode's place, unless a season, part or volume word
                    // marks it; a title never opens with its episode (`86
                    // (Eighty Six)`).
                    // `Season 2`, `Part 3`, `Vol 1`, `Movie 02` keep their
                    // number; after `2nd Season` / `Final Season` the season
                    // is already named and the number is the episode
                    // (`Oshi_no_Ko_2nd_Season_12_`).
                    let marked = run[..at].last().is_some_and(|&p| {
                        let named_before = ctx.class[p] == Class::SeasonWord
                            && run[..at].iter().rev().nth(1).is_some_and(|&q| {
                                matches!(ctx.class[q], Class::Ordinal(_) | Class::WordNumber(_))
                                    || ctx.toks[q].lower == "final"
                            });
                        let year = digits == 4 && is_year(value, digits);
                        !named_before
                            && matches!(
                                ctx.class[p],
                                Class::SeasonWord | Class::PartWord | Class::VolWord
                            )
                            || ctx.class[p] == Class::Movie && !year
                    });
                    // Before an episode mark the number is the title's (`Log
                    // Horizon 2 Ep11`, `Series at Age 29 S01E03`).
                    let continues = next.is_some_and(|n| {
                        title_word(n)
                            || ctx.num(n).is_some()
                            || matches!(ctx.toks[n].kind, Kind::SegDash | Kind::Alt)
                            || ctx.toks[n].kind == Kind::Plus && extras_before_season(ctx, n)
                            // `Saving 80,000 Gold`.
                            || ctx.toks[n].kind == Kind::Comma
                                && ctx.toks[n].sep == Sep::None
                                // A group above the number before it
                                // (`101,102`) is a list.
                                && run.get(at + 2).is_some_and(|&m| {
                                    ctx.num(m).is_some_and(|(v, d, _)| d == 3 && v <= value)
                                        && ctx.toks[m].sep == Sep::None
                                })
                            || matches!(
                                ctx.class[n],
                                Class::Tag { .. }
                                    | Class::EpPrefix(..)
                                    | Class::HalfTag(_)
                                    | Class::HalfPrefix
                                    | Class::EpisodeWord
                            )
                    });
                    // A range belongs to the episodes or the pack, whatever
                    // marks it (`2nd Season 01-12`).
                    let opens_range = next.is_some_and(|n| ctx.toks[n].kind == Kind::RangeOp);
                    // `00` / `00N` before more words is the name's (`Cyborg
                    // 009 Call of Justice`), as in `ambiguous_number`.
                    // So is a padded 4-digit number (`Gundam 0083 Stardust
                    // Memory`): no group pads an episode that far before
                    // its title.
                    let padded = digits >= 2
                        && digits != 4
                        && tok.text.starts_with('0')
                        && value > 0
                        && (digits == 2 || value >= 10);
                    // The `000` of `80,000` goes on the number before it.
                    let thousands = digits == 3
                        && tok.sep == Sep::None
                        && at >= 2
                        && ctx.toks[run[at - 1]].kind == Kind::Comma
                        && ctx
                            .num(run[at - 2])
                            .is_some_and(|(before, _, _)| value <= before);
                    // `Steins;Gate 0 (01-23)`: the bracket has the episodes,
                    // so the number is the name's. `Show 1 (01-12)` is the
                    // show's own first season.
                    let before_its_pack = value != 1
                        && !is_year(value, digits)
                        && next.is_some_and(|n| opens_a_range(ctx, n));
                    let ends_name = last_number_is_name && next.is_none() || before_its_pack;
                    let episode_like = !continues && !ends_name
                        || padded && next.is_some_and(|n| ctx.toks[n].is_word());
                    if (episode_like && !marked && !thousands || opens_range)
                        && !out.is_empty()
                        && !matches!(sep, Some("-" | "/"))
                    {
                        stopped_at = Some(i);
                        break;
                    }
                }
                push(&mut out, &mut sep, tok);
                punct_from = None;
            }
            _ => {}
        }
    }
    // Punctuation the zone stopped behind (`Title:`, `Title,`) is not the
    // title's.
    if let Some(at) = punct_from {
        out.truncate(at);
    }
    let out = out
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | '&' | '-' | '~'))
        .trim()
        .to_string();
    (!out.is_empty()).then_some(TitleZone {
        text: out,
        stopped_at,
    })
}

fn primary_title(ctx: &Ctx) -> Option<String> {
    let mut words: Vec<&str> = Vec::new();
    for i in 0..ctx.toks.len() {
        if ctx.skip[i] {
            continue;
        }
        let tok = &ctx.toks[i];
        if tok.depth > 0 || matches!(tok.kind, Kind::Open(_)) {
            if words.is_empty() {
                continue;
            }
            break;
        }
        let stop = !matches!(
            ctx.class[i],
            Class::Plain | Class::Roman(_) | Class::Collection | Class::Of | Class::WordNumber(_)
        ) || tok.kind == Kind::SegDash
            && ctx.next(i).is_some_and(|n| ctx.num(n).is_some())
            || tok.kind == Kind::Alt;
        if stop && !words.is_empty() {
            break;
        }
        if tok.is_word() || tok.num().is_some() {
            words.push(&tok.text);
        }
    }
    (!words.is_empty()).then(|| words.join(" "))
}
