//! Series-aware reading of a bare number after the title.
//!
//! A bare number right after a title can be the title's own (`Mob Psycho
//! 100`, `Steins;Gate 0`) or the episode (`[EA]Dark_Gathering_24_`). The
//! title alone cannot say which, so `parse` records it as ambiguous and
//! this module settles it with the series' aliases: the longest alias
//! found word for word in the title is the anchor, and only a number
//! right after it is read. A number inside the alias stays the title's.
//! Two to four digits, as in Sonarr's bare absolute patterns (one digit
//! after a name is a sequel number); a year, or a number followed by a
//! lone `.5` / `_5`, is not an episode.

use super::lexer::{Kind, lex};
use super::normalize::{fold, normalize};
use super::rules::EarlierNumber;
use super::vocab::{Class, EXTRA_LABELS, LABELS_AFTER_A_NUMBER, classify, name_says_sequel};

/// One word of the title text the anchors are matched against.
#[derive(Debug, Clone)]
pub(super) struct Word {
    pub text: String,
    /// The token it was read off.
    pub token: usize,
    pub num: Option<(u32, u8)>,
    /// A season marker (`S2`, `II`, `4th`), skipped between the name and
    /// the episode.
    pub season_marker: bool,
    /// A number before a dash, where the rules read a later one that looks
    /// like the episode title's (`rules::episode_slot`).
    pub contested_slot: bool,
    /// The number of an episode mark (`E23`, `Episode 23`, `#23`) before a
    /// dash whose number names another episode.
    pub mark: bool,
    /// The number of the episode mark the title is read by.
    pub claimed_mark: bool,
    /// A number of a sum (`0+2=1`), the title's whatever it is.
    pub in_a_sum: bool,
}

/// Aliases of one series, normalized once and reused for every title.
#[derive(Debug, Clone, Default)]
pub struct SeriesAnchors {
    seqs: Vec<Vec<String>>,
    /// The names that end in a zero-padded number (`Digimon Adventure
    /// 02`), each with that number's digits ([`padded_ending`]).
    padded: Vec<(Vec<String>, u8)>,
    /// Every zero-padded number the names write, with its digits.
    padded_numbers: Vec<(u32, u8)>,
    /// The series is not a TV entry (OVA, ONA, special, movie): a special
    /// marker is part of its name, so `OVA 01` is its episode 1.
    specials_are_episodes: bool,
    /// One of the names says "sequel" and not which
    /// (`vocab::name_says_sequel`).
    says_sequel: bool,
}

/// What a name says about its number counting a disc's extras and not the
/// show's episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtraNumber {
    No,
    /// An extras label sits before the number, but the files can be the
    /// series' episodes all the same.
    Doubtful,
    Certain,
}

impl SeriesAnchors {
    pub fn new<S: AsRef<str>>(aliases: &[S]) -> Self {
        let mut seqs: Vec<Vec<String>> = Vec::new();
        let mut padded = Vec::new();
        let mut padded_numbers = Vec::new();
        for alias in aliases {
            let words: Vec<String> = alias_words(alias.as_ref());
            if words.is_empty() {
                continue;
            }
            padded_numbers.extend(numbers_written_padded(alias.as_ref()));
            if let Some(digits) = padded_ending(alias.as_ref()) {
                padded.push((words.clone(), digits));
            }
            // `... 4th Season`: EternalAnimes drops the word Season.
            if words.len() > 2
                && words.last().is_some_and(|w| w == "season")
                && matches!(
                    classify_text(&words[words.len() - 2]),
                    Class::Ordinal(n) if n > 0
                )
            {
                seqs.push(words[..words.len() - 1].to_vec());
            }
            seqs.push(words);
        }
        seqs.sort();
        seqs.dedup();
        Self {
            seqs,
            padded,
            padded_numbers,
            specials_are_episodes: false,
            says_sequel: aliases.iter().any(|a| name_says_sequel(a.as_ref())),
        }
    }

    /// For a series whose format is not TV (`!media::is_tv_format`): its
    /// specials are its episodes.
    pub fn with_specials_as_episodes(mut self, yes: bool) -> Self {
        self.specials_are_episodes = yes;
        self
    }

    pub fn specials_are_episodes(&self) -> bool {
        self.specials_are_episodes
    }

    pub fn is_empty(&self) -> bool {
        self.seqs.is_empty()
    }

    /// Whether these are the names of a known series AniList lists as TV.
    pub fn name_a_tv_series(&self) -> bool {
        !self.is_empty() && !self.specials_are_episodes
    }

    pub(super) fn say_sequel(&self) -> bool {
        self.says_sequel
    }

    /// Whether an alias found in `words` ends in a special marker word
    /// (`A Returner's Magic Should Be Special`), so a trailing `Special` in
    /// the title is the name, not a special.
    pub(super) fn name_ends_in_marker(&self, words: &[Word]) -> bool {
        self.seqs.iter().any(|seq| {
            seq.last().is_some_and(|w| {
                matches!(w.as_str(), "special" | "specials" | "ova" | "oad" | "ovas")
            }) && words
                .windows(seq.len())
                .any(|win| win.iter().zip(seq).all(|(a, b)| &a.text == b))
        })
    }

    /// Whether every number in `nums` is the name's: each is written in
    /// the title only inside aliases found there (`Tatsuki Fujimoto
    /// 17-26`, `Mob Psycho 100`). One written again past the name is not
    /// (`[EA]Vinland_Saga_Season_2_02_` for "Vinland Saga Season 2").
    pub(super) fn name_holds_numbers(&self, words: &[Word], nums: &[i32]) -> bool {
        let mut inside = vec![false; words.len()];
        for seq in &self.seqs {
            if seq.len() > words.len() {
                continue;
            }
            for (start, win) in words.windows(seq.len()).enumerate() {
                if win.iter().zip(seq).all(|(a, b)| &a.text == b) {
                    inside[start..start + seq.len()].fill(true);
                }
            }
        }
        nums.iter().all(|&n| {
            let mut at = words
                .iter()
                .enumerate()
                .filter(|(_, w)| !w.in_a_sum)
                .filter(|(_, w)| w.num.is_some_and(|(v, _)| v as i64 == i64::from(n)))
                .map(|(i, _)| inside[i])
                .peekable();
            at.peek().is_some() && at.all(|held| held)
        })
    }

    /// Whether a name that ends in a padded number is written in the title
    /// right before the number `episode`, with its `number` padded the same
    /// (`Digimon Adventure 02 - 25`).
    pub(super) fn padded_name_before(&self, words: &[Word], number: i32, episode: i32) -> bool {
        let is = |word: &Word, n: i32| word.num.is_some_and(|(v, _)| i64::from(v) == i64::from(n));
        self.padded.iter().any(|(name, digits)| {
            words.windows(name.len() + 1).any(|win| {
                let (episode_word, title) = win.split_last().expect("one word or more");
                let last = title.last().expect("a name has words");
                is(episode_word, episode)
                    && is(last, number)
                    && last.num.is_some_and(|(_, d)| d == *digits)
                    && title.iter().zip(name).all(|(a, b)| &a.text == b)
            })
        })
    }

    /// Whether every word of a show name read off a title
    /// (`ParsedTitle::series_title`) is a word of one of the series' names.
    /// Season markers (`S2`, `2nd`, `II`, `Season 2`, `Part 2`) are left
    /// to the caller: they are a season, not a name; so is a special
    /// marker for a series whose specials are its episodes. `Code Geass
    /// R2` is not Code Geass's; `Kaguya-sama wa Kokurasetai` is the longer
    /// name's.
    pub fn knows_every_word_of(&self, show_name: &str) -> bool {
        let known = self.seqs.iter().flatten().map(String::as_str).collect();
        self.only_markers_besides(&said_words(show_name), &known)
    }

    /// Whether a show name read off a title is one of the series' names in
    /// full, with nothing after it but season markers (as above): `Mob
    /// Psycho 100 III` is Mob Psycho 100's, and `Code Geass` is not Code
    /// Geass R2's.
    pub fn is_one_in_full(&self, show_name: &str) -> bool {
        let said = said_words(show_name);
        self.seqs.iter().any(|seq| {
            let mut rest = said.iter();
            seq.iter()
                .filter(|w| is_written_word(w))
                .all(|w| rest.next() == Some(w))
                && self.only_markers_besides(rest.as_slice(), &Default::default())
        })
    }

    /// Whether every word is `known` or a season marker.
    fn only_markers_besides(
        &self,
        words: &[String],
        known: &std::collections::HashSet<&str>,
    ) -> bool {
        let mut after_marker_word = false;
        words.iter().all(|w| {
            let class = classify_text(w);
            let numbered = after_marker_word && w.bytes().all(|b| b.is_ascii_digit());
            after_marker_word = matches!(class, Class::SeasonWord | Class::PartWord);
            let marker = numbered
                || after_marker_word
                || matches!(class, Class::SeasonShort(_) | Class::Ordinal(1..))
                || (self.specials_are_episodes && matches!(class, Class::Special))
                || super::roman_value(w).is_some_and(|n| (2..=9).contains(&n));
            marker || known.contains(w.as_str())
        })
    }

    /// Whether the number `n` in `words` counts a disc's extras: an
    /// extra's label sits right before it (`Interview 4`, `Omake 01`).
    /// `last` looks at the last `n` written, not the first.
    pub(super) fn number_counts_extras(&self, words: &[Word], n: i32, last: bool) -> ExtraNumber {
        let is_n = |w: &Word| w.num.is_some_and(|(v, _)| i64::from(v) == i64::from(n));
        let found = if last {
            words.iter().rposition(is_n)
        } else {
            words.iter().position(is_n)
        };
        let Some(mut at) = found else {
            return ExtraNumber::No;
        };
        // `Interview Episode 2`, and the `1` of `Interview 1&2`.
        while at > 0 && (is_counter(&words[at - 1].text) || (last && words[at - 1].num.is_some())) {
            at -= 1;
        }
        let before: Vec<&str> = words[..at].iter().map(|w| w.text.as_str()).collect();
        self.extra_label_ends(&before)
    }

    /// [`Self::number_counts_extras`] for a number in its own bracket
    /// (`Show Omake [03]`), which follows the whole title.
    pub(super) fn title_counts_extras(&self, title: &str) -> ExtraNumber {
        let words = alias_words(title);
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        self.extra_label_ends(&words)
    }

    /// What an extra's label at the end of `before`, the words up to a
    /// number, says about the number. One the series' names hold says
    /// nothing (`Love Live! 05`).
    fn extra_label_ends(&self, before: &[&str]) -> ExtraNumber {
        const MOVIE: &[&[&str]] = &[&["movie"], &["movies"]];
        let ending = |labels: &'static [&[&str]]| labels.iter().find(|l| before.ends_with(l));
        let (label, movie) = match (ending(EXTRA_LABELS), ending(MOVIE)) {
            (Some(label), _) => (label, false),
            (None, Some(label)) => (label, true),
            (None, None) => return ExtraNumber::No,
        };
        let in_a_name = self
            .seqs
            .iter()
            .map(|seq| times_in(label, seq))
            .max()
            .unwrap_or(0);
        if times_in(label, before) <= in_a_name {
            return ExtraNumber::No;
        }
        let show = &before[..before.len() - label.len()];
        let certain = if self.specials_are_episodes {
            // An entry that is not TV can be the extras or the film under
            // another name. A bare `Interview 04` names no show at all,
            // while a bare `Movie 1` is what files call a film.
            !movie && show.is_empty()
        } else {
            // A film cut into episodes is a TV entry of its own, whose name
            // the release shortens (`kaguya movie - 01`). A film of this
            // show has the show's whole name before the word.
            !movie || show.is_empty() || self.names_in_full(show)
        };
        if certain {
            ExtraNumber::Certain
        } else {
            ExtraNumber::Doubtful
        }
    }

    /// Whether some run of `words` spells one of the names, however either
    /// is spaced or accented (`Dandadan` for `DAN DA DAN`, `Pokemon`).
    fn names_in_full(&self, words: &[&str]) -> bool {
        self.seqs.iter().any(|seq| {
            let name = fold(&seq.concat());
            (0..words.len()).any(|start| {
                let mut run = String::new();
                words[start..].iter().any(|w| {
                    run.push_str(&fold(w));
                    run == name
                })
            })
        })
    }

    /// Whether every episode mark in `words` belongs to one of the names
    /// ([`Self::holds_the_mark`]).
    pub(super) fn hold_the_marks(&self, words: &[Word]) -> bool {
        (0..words.len())
            .filter(|&at| words[at].mark)
            .all(|at| self.holds_the_mark(words, at))
    }

    /// Whether the mark `words[at]` stands there as a name writes it, after
    /// the same words (`Marginal#4 - 05` for "MARGINAL#4: KISS kara Tsukuru
    /// Big Bang").
    pub(super) fn holds_the_mark(&self, words: &[Word], at: usize) -> bool {
        self.seqs.iter().any(|seq| {
            // A name that opens with the number (`86`) says so only where
            // the title does too.
            (0..seq.len().min(at + 1))
                .filter(|&n| n > 0 || at == 0)
                .any(|n| {
                    words[at - n..=at]
                        .iter()
                        .zip(&seq[..=n])
                        .all(|(a, b)| &a.text == b)
                })
        })
    }

    /// Whether one of the names writes the number `n`, so that an `n` in a
    /// file's name may be the show's.
    pub(super) fn write_number(&self, n: i32) -> bool {
        self.seqs
            .iter()
            .flatten()
            .any(|w| w.parse::<i32>().is_ok_and(|v| v == n))
    }

    /// How often one name writes the number `n`: "3-gatsu no Lion" writes one
    /// `3`, so a second one is not the show's.
    pub(super) fn times_written(&self, n: i32) -> usize {
        let is_n = |w: &&String| w.parse::<i32>().is_ok_and(|v| v == n);
        let times = |seq: &Vec<String>| seq.iter().filter(is_n).count();
        self.seqs.iter().map(times).max().unwrap_or(0)
    }

    /// Whether the number `n` stands in `words` as a name writes it: after the
    /// same word, or with the whole name around it where a dash sets it off
    /// (`Gundam - 0083 Stardust Memory`). Else a name's number is no word on
    /// it: the `02` of `Show - 02 Title - 1` is not the 2 of "Show Season 2"
    /// or of "Show 2", and neither pads it. A short name still ends in it
    /// (`Kaiju 8 - 05` for "Kaiju No. 8", `Show 2 - 05` for "Show Season 2").
    /// Whether a name writes `n` at all is [`Self::times_written`]'s to say.
    pub(super) fn hold_the_number(&self, words: &[Word], n: &EarlierNumber) -> bool {
        if let Some(padded) = n.padded
            && !self.padded_numbers.contains(&padded)
        {
            return false;
        }
        if n.ends_the_name && !n.set_off {
            return true;
        }
        let Some(at) = words.iter().position(|w| w.token == n.token) else {
            return false;
        };
        let as_in = |seq: &[String], k: usize| {
            if n.set_off && at > 0 {
                let window = at
                    .checked_sub(k)
                    .and_then(|start| words.get(start..start + seq.len()));
                k + 1 < seq.len()
                    && window.is_some_and(|w| w.iter().zip(seq).all(|(a, b)| &a.text == b))
            } else {
                match (at, k) {
                    (0, 0) => true,
                    (0, _) | (_, 0) => false,
                    _ => words[at - 1].text == seq[k - 1],
                }
            }
        };
        self.seqs
            .iter()
            .any(|seq| (0..seq.len()).any(|k| seq[k] == words[at].text && as_in(seq, k)))
    }

    /// Whether one of the names is written anywhere in `words`.
    pub(super) fn are_written_in(&self, words: &[Word]) -> bool {
        self.seqs.iter().any(|seq| {
            words
                .windows(seq.len())
                .any(|win| win.iter().zip(seq).all(|(a, b)| &a.text == b))
        })
    }

    /// The number right after the name that opens `words`, before a dash,
    /// where a later number is the episode title's (`One Piece 151 - 100
    /// Million Man!`). Never a number one of the names writes: `Mob Psycho
    /// 100 - 12 Title` may be found by a shorter name.
    pub(super) fn contested_slot_after_name(&self, words: &[Word]) -> Option<i32> {
        let mut at = self
            .seqs
            .iter()
            .filter(|seq| {
                seq.len() <= words.len() && words.iter().zip(*seq).all(|(a, b)| &a.text == b)
            })
            .map(Vec::len)
            .max()?;
        if words.get(at).is_some_and(|w| w.season_marker) {
            at += 1;
        }
        let word = words.get(at).filter(|w| w.contested_slot)?;
        let (value, digits) = word.num?;
        let value = value as i32;
        ((2..=4).contains(&digits) && value > 0 && !self.write_number(value)).then_some(value)
    }

    /// The episode right after the longest alias found in `words`.
    pub(super) fn episode_after_name(&self, words: &[Word]) -> Option<i32> {
        let mut best: Option<(usize, usize)> = None; // (alias length, index after it)
        for seq in &self.seqs {
            let len = seq.len();
            if len > words.len() || best.is_some_and(|(b, _)| b >= len) {
                continue;
            }
            if let Some(start) = words
                .windows(len)
                .position(|w| w.iter().zip(seq).all(|(a, b)| &a.text == b))
            {
                best = Some((len, start + len));
            }
        }
        let (_, mut at) = best?;
        if words.get(at).is_some_and(|w| w.season_marker) {
            at += 1;
        }
        let word = words.get(at)?;
        let (value, digits) = word.num?;
        if !(2..=4).contains(&digits) {
            return None;
        }
        if digits == 4 && (1900..=2100).contains(&value) {
            return None;
        }
        // `07_5` (a half episode) or `12 13` (two bare numbers: ambiguous).
        if words.get(at + 1).is_some_and(|next| next.num.is_some()) {
            return None;
        }
        Some(value as i32)
    }
}

/// A word that may stand between a label and its number.
fn is_counter(word: &str) -> bool {
    matches!(word, "episode" | "ep" | "vol" | "volume" | "part" | "no")
}

fn times_in<S: AsRef<str>>(label: &[&str], words: &[S]) -> usize {
    words
        .windows(label.len())
        .filter(|win| win.iter().zip(label).all(|(a, b)| a.as_ref() == *b))
        .count()
}

/// Whether the title opens on an extra's label with nothing but its
/// number behind it, so it names no show (`Interview 04`, `Extra 1 -
/// Origin`, `Omake`).
pub(super) fn opens_on_extra_label(words: &[Word]) -> bool {
    EXTRA_LABELS.iter().any(|label| {
        words.len() >= label.len()
            && words.iter().zip(*label).all(|(w, l)| w.text == *l)
            && words[label.len()..]
                .iter()
                .find(|w| !is_counter(&w.text))
                .is_none_or(|w| w.num.is_some())
    })
}

/// Whether the title ends on a number and a label for an extra of that
/// episode ([`LABELS_AFTER_A_NUMBER`]).
pub(super) fn ends_on_a_labeled_number(words: &[Word]) -> bool {
    LABELS_AFTER_A_NUMBER.iter().any(|label| {
        words.len() > label.len() && {
            let (before, end) = words.split_at(words.len() - label.len());
            before.last().is_some_and(|w| w.num.is_some())
                && end.iter().zip(*label).all(|(w, l)| w.text == *l)
        }
    })
}

fn classify_text(text: &str) -> Class {
    lex(text).toks.first().map(classify).unwrap_or(Class::Plain)
}

/// [`alias_words`] of a show name without its lone punctuation.
fn said_words(show_name: &str) -> Vec<String> {
    let mut words = alias_words(show_name);
    words.retain(|w| is_written_word(w));
    words
}

fn is_written_word(word: &str) -> bool {
    word.chars().any(char::is_alphanumeric)
}

/// Normalized words of an alias, lowercased, with compounds split on
/// `-`. Round-bracket parts (`(2023)`) are dropped, as release titles drop
/// them; square-bracket text is part of the name (`[Oshi no Ko]`).
fn alias_words(alias: &str) -> Vec<String> {
    let norm = normalize(alias);
    let lexed = lex(&norm.text);
    let mut out = Vec::new();
    for tok in &lexed.toks {
        let in_square = lexed
            .groups
            .iter()
            .find(|g| g.id == tok.group)
            .is_some_and(|g| g.kind == '[');
        if tok.depth > 0 && !in_square {
            continue;
        }
        match tok.kind {
            Kind::Word => out.extend(
                tok.lower
                    .split('-')
                    .filter(|p| !p.is_empty())
                    .map(String::from),
            ),
            Kind::Num { value, .. } => out.push(value.to_string()),
            Kind::Decimal { .. } => out.push(tok.lower.clone()),
            // As in `title_words`, so `Tatsuki Fujimoto 17-26` matches.
            Kind::RangeOp => out.push("-".into()),
            _ => {}
        }
    }
    out
}

/// The digits of the zero-padded number a name ends in (`Digimon Adventure
/// 02`, `Tetsuwan Birdy DECODE:02`). Not one after a dash, which is how the
/// searches write a sequel's place (`Show - 03`), nor one a film, a volume
/// or a part is counted by (`One Piece Movie 02`).
fn padded_ending(alias: &str) -> Option<u8> {
    let norm = normalize(alias);
    let lexed = lex(&norm.text);
    let mut toks = lexed.toks.iter().rev().filter(|t| t.kind != Kind::Colon);
    let last = toks.next()?;
    let before = toks.next()?;
    let (_, digits, _) = last.num()?;
    (digits >= 2
        && last.text.starts_with('0')
        && before.is_word()
        && classify(before) == Class::Plain)
        .then_some(digits)
}

/// The zero-padded numbers a name writes, each with its digits.
fn numbers_written_padded(alias: &str) -> Vec<(u32, u8)> {
    let norm = normalize(alias);
    let padded = |tok: &super::lexer::Tok| {
        let (value, digits, _) = tok.num()?;
        (digits >= 2 && tok.text.starts_with('0')).then_some((value, digits))
    };
    lex(&norm.text).toks.iter().filter_map(padded).collect()
}

/// Builds the title words from depth-0 tokens (skipping the leading group).
pub(super) fn title_words(
    toks: &[super::lexer::Tok],
    skip: &[bool],
    class: &[Class],
    mark: impl Fn(usize) -> bool,
    claimed_mark: Option<usize>,
    contested_slot: impl Fn(usize) -> bool,
    in_a_sum: impl Fn(usize) -> bool,
) -> Vec<Word> {
    let mut out = Vec::new();
    for (i, tok) in toks.iter().enumerate() {
        if skip[i] || tok.depth > 0 {
            continue;
        }
        let mark = mark(i);
        let claimed_mark = claimed_mark == Some(i);
        match tok.kind {
            Kind::Word => {
                let marker = matches!(
                    class[i],
                    Class::SeasonShort(_) | Class::Roman(_) | Class::Ordinal(1..)
                );
                for part in tok.lower.split('-').filter(|p| !p.is_empty()) {
                    out.push(Word {
                        token: i,
                        text: part.to_string(),
                        num: None,
                        season_marker: marker,
                        contested_slot: false,
                        mark,
                        claimed_mark,
                        in_a_sum: false,
                    });
                }
            }
            Kind::Num { value, digits, .. } => out.push(Word {
                token: i,
                text: value.to_string(),
                num: Some((value, digits)),
                season_marker: false,
                contested_slot: contested_slot(i),
                mark,
                claimed_mark,
                in_a_sum: in_a_sum(i),
            }),
            Kind::Decimal { .. } => out.push(Word {
                token: i,
                text: tok.lower.clone(),
                num: None,
                season_marker: false,
                contested_slot: false,
                mark: false,
                claimed_mark: false,
                in_a_sum: false,
            }),
            // Kept so `S01-04` never reads as a marker then episode 4.
            Kind::RangeOp => out.push(Word {
                token: i,
                text: "-".into(),
                num: None,
                season_marker: false,
                contested_slot: false,
                mark: false,
                claimed_mark: false,
                in_a_sum: false,
            }),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::{ExtraNumber, SeriesAnchors, parse};

    fn read(title: &str, aliases: &[&str]) -> Vec<i32> {
        let mut eps: Vec<i32> = parse(title)
            .for_series(&SeriesAnchors::new(aliases))
            .episodes
            .into_iter()
            .collect();
        eps.sort_unstable();
        eps
    }

    #[test]
    fn a_bare_number_after_the_name_is_the_episode() {
        assert_eq!(
            read(
                "[EA]Dark_Gathering_24_[1920x1080][HEVC][831E9094].mkv",
                &["Dark Gathering"]
            ),
            [24]
        );
        assert_eq!(
            read(
                "[Some-Stuffs] Pocket Monsters (2023) 154 (1080p) [2FA35F60]",
                &["Pocket Monsters (2023)"]
            ),
            [154]
        );
    }

    #[test]
    fn a_number_inside_the_name_is_not() {
        assert!(read("[Group] Mob Psycho 100 (BD 1080p)", &["Mob Psycho 100"]).is_empty());
        assert!(read("[EA]Mob_Psycho_100_[BD]", &["Mob Psycho", "Mob Psycho 100"]).is_empty());
        assert_eq!(
            read(
                "[EA]Mob_Psycho_100_05_[BD]",
                &["Mob Psycho", "Mob Psycho 100"]
            ),
            [5]
        );
        assert!(read("[EA]Kaiju_No_8_[1080p]", &["Kaiju No. 8"]).is_empty());
    }

    /// "MARGINAL#4" writes an episode mark in the show's own name.
    #[test]
    fn an_episode_mark_inside_the_name_is_not() {
        let marginal = ["MARGINAL#4: KISS kara Tsukuru Big Bang"];
        for (title, names, want) in [
            (
                "[HorribleSubs] Marginal#4 - Kiss kara Tsukuru Big Bang - 05 [1080p].mkv",
                &marginal[..],
                5,
            ),
            (
                "[HorribleSubs] Marginal#4 - Kiss kara Tsukuru Big Bang - 12 [1080p].mkv",
                &marginal[..],
                12,
            ),
            ("[Group] Marginal#4 - 05 [1080p].mkv", &marginal[..], 5),
            ("[Group] Marginal#4 - 5 [1080p].mkv", &marginal[..], 5),
            ("[Group] Monster #8 - 5 [1080p].mkv", &["Monster #8"][..], 5),
            // A mark that is not the name's is the episode.
            (
                "Jujutsu Kaisen - Episode 23 - The Origin of Blind Obedience - 2.mkv",
                &["JUJUTSU KAISEN"][..],
                23,
            ),
        ] {
            assert_eq!(read(title, names), [want], "{title}");
        }
        // The title alone says it too where the number is written like an
        // episode.
        for (title, want) in [
            (
                "[Group] Marginal#4 - Kiss kara Tsukuru Big Bang - 05 [1080p].mkv",
                5,
            ),
            (
                "[Group] Marginal#4 - Kiss kara Tsukuru Big Bang - 12 [1080p].mkv",
                12,
            ),
        ] {
            assert_eq!(
                parse(title)
                    .release_episodes()
                    .into_iter()
                    .collect::<Vec<_>>(),
                [want],
                "{title}"
            );
        }
    }

    #[test]
    fn a_range_inside_the_name_is_not_episodes() {
        assert!(
            read(
                "[Mira] Tatsuki Fujimoto 17-26 - Season 1 - (BD 1080p Opus AV1)",
                &["Tatsuki Fujimoto 17-26"]
            )
            .is_empty()
        );
        assert_eq!(
            read(
                "[EA]Dark_Gathering_01-25_End_[1920x1080]",
                &["Dark Gathering"]
            )
            .len(),
            25
        );
    }

    #[test]
    fn a_special_is_an_episode_only_when_the_series_is_not_tv() {
        let tv = SeriesAnchors::new(&["Hellsing Ultimate"]);
        let ova = SeriesAnchors::new(&["Hellsing Ultimate"]).with_specials_as_episodes(true);
        let parsed = parse("[Group] Hellsing Ultimate OVA 03 (BD 1080p)");
        assert!(parsed.for_series(&tv).episodes.is_empty());
        assert_eq!(
            parsed
                .for_series(&ova)
                .episodes
                .into_iter()
                .collect::<Vec<_>>(),
            [3]
        );
    }

    #[test]
    fn a_bracketed_name_is_still_the_name() {
        assert_eq!(read("[EA]Oshi_no_Ko_05_[1080p]", &["[Oshi no Ko]"]), [5]);
        assert_eq!(
            read(
                "[Some-Stuffs] Pocket Monsters (2023) 154 (1080p) [2FA35F60]",
                &["Pocket Monsters (2023)"]
            ),
            [154]
        );
    }

    #[test]
    fn a_show_name_with_a_word_of_no_alias_is_another_entry_s() {
        let anchors = SeriesAnchors::new(&[
            "Code Geass: Hangyaku no Lelouch",
            "Code Geass: Lelouch of the Rebellion",
        ]);
        assert!(anchors.knows_every_word_of("Code Geass"));
        assert!(anchors.knows_every_word_of("Code Geass - Hangyaku no Lelouch"));
        assert!(anchors.knows_every_word_of("Code Geass_ Hangyaku no Lelouch"));
        // Season markers are the caller's.
        assert!(anchors.knows_every_word_of("Code Geass S2"));
        assert!(anchors.knows_every_word_of("Code Geass 2nd Season"));
        assert!(anchors.knows_every_word_of("Code Geass Season 2"));
        assert!(anchors.knows_every_word_of("Code Geass II"));
        assert!(!anchors.knows_every_word_of("Code Geass R2"));
        assert!(!anchors.knows_every_word_of("Code Geass - Recap"));
    }

    #[test]
    fn a_name_in_full_is_no_part_of_a_longer_one() {
        let anchors = SeriesAnchors::new(&["Mob Psycho 100", "Code Geass: Lelouch R2"]);
        for name in [
            "Mob Psycho 100",
            "Mob Psycho 100 S2",
            "Mob Psycho 100 III",
            "Code Geass - Lelouch R2",
        ] {
            assert!(anchors.is_one_in_full(name), "{name}");
        }
        for name in [
            "Mob Psycho",
            "Mob Psycho Mini",
            "Code Geass",
            "Mob Psycho 100 Mini",
            "",
        ] {
            assert!(!anchors.is_one_in_full(name), "{name}");
        }
    }

    #[test]
    fn a_number_after_an_extras_label_counts_extras() {
        let extra = |title: &str, aliases: &[&str]| {
            parse(title).extra_number(&SeriesAnchors::new(aliases)) == ExtraNumber::Certain
        };
        let dandadan = ["Dandadan", "DAN DA DAN"];
        for title in [
            "[RUBaDUB][1080p] DAN DA DAN - S01 Interview 4 [BD x265 10bit SUB AC3][0CA85CD2].mkv",
            "[Group] DAN DA DAN - Interview Episode 2 [BD 1080p].mkv",
            "[Group] DAN DA DAN - Interview 1&2 [BD 1080p].mkv",
            "[Group] DAN DA DAN Picture Drama 01 [BD 1080p].mkv",
            "[Group] DAN DA DAN Movie 1 [BD 1080p].mkv",
            "[Group][DAN DA DAN Omake][03][1080p].mkv",
            "[Group] DAN DA DAN Omake [03][1080p].mkv",
            "Interview 07.mkv",
            "Bonus 01.mkv",
            "[Group] DAN DA DAN - Clean Closing 1 [BD 1080p].mkv",
            "[Group] DAN DA DAN - S01 Clean Closing 1 [BD 1080p].mkv",
            "[Group] DAN DA DAN - Omake Short 01 [BD 1080p].mkv",
        ] {
            assert!(extra(title, &dandadan), "{title}");
        }
        assert!(extra(
            "[RUBaDUB][1080p] Yandere Dark Elf - Actor Interview 01 [BD x265].mkv",
            &["Yandere Dark Elf"]
        ));
        assert!(extra("Monster - Extra 1 - Origin.mkv", &["Monster"]));
        assert!(extra(
            "[miniDEX] Casshern Sins - EXTRA - 02 [CDB49084].mkv",
            &["Casshern Sins"]
        ));

        // The show's own episodes, whatever their titles say.
        for title in [
            "[Group] DAN DA DAN - 04 [BD 1080p].mkv",
            "[Group] DAN DA DAN 04 [BD 1080p].mkv",
            "[Group] DAN DA DAN - 05 - Interview 2 [BD 1080p].mkv",
            "DAN DA DAN - S01E04 - Live 08.mkv",
            "DAN DA DAN - S00E01 - Picture Drama 01.mkv",
        ] {
            assert!(!extra(title, &dandadan), "{title}");
        }
        // The label is the name's.
        assert!(!extra(
            "[Group] Love Live! 05 [BD 1080p].mkv",
            &["Love Live! School Idol Project"]
        ));
        assert!(extra(
            "[Group] Love Live! Live 05 [BD 1080p].mkv",
            &["Love Live! School Idol Project"]
        ));
        assert!(!extra(
            "Kakegurui Picture Drama 01.mkv",
            &["Kakegurui", "Kakegurui Picture Drama"]
        ));
    }

    #[test]
    fn a_label_after_the_number_ends_the_title() {
        for title in [
            "[RUBaDUB][1080p] City Hunter 2 - 18 Storyboards [BD x265 10bit SUB AC3][36DD8911].mkv",
            "[IrizaRaws] RWBY Hyousetsu Teikoku - 03 NC Ver (BDRip 1920x1080 x264 10bit FLAC).mkv",
        ] {
            assert!(parse(title).label_follows_number(), "{title}");
        }
        for title in [
            "[Group] City Hunter 2 - 18 [BD 1080p].mkv",
            "[Group] City Hunter 2 - 18 - The Storyboards [BD 1080p].mkv",
            "City Hunter 2 - S01E18 Storyboards.mkv",
            "Storyboards.mkv",
        ] {
            assert!(!parse(title).label_follows_number(), "{title}");
        }
    }

    #[test]
    fn a_film_cut_into_tv_episodes_is_a_doubt() {
        let read =
            |title: &str, aliases: &[&str]| parse(title).extra_number(&SeriesAnchors::new(aliases));
        let kaguya = [
            "Kaguya-sama wa Kokurasetai: First Kiss wa Owaranai",
            "Kaguya-sama: Love is War -The First Kiss That Never Ends-",
        ];
        for title in [
            "[Erai-raws] kaguya movie - 01 [480p][Multiple Subtitle][FBC43F8B].mkv",
            "[Erai-raws] kaguya movie - 04 [480p][Multiple Subtitle][1A6DEFB9].mkv",
        ] {
            assert_eq!(read(title, &kaguya), ExtraNumber::Doubtful, "{title}");
        }
        // The show's own films, whichever way its name is spaced.
        for title in [
            "[Group] Dragon Ball Z - Movie 01 [BD 1080p].mkv",
            "[Group] DragonBall Z Movie 01 [BD 1080p].mkv",
            "[Group] The Dragon Ball Z Movies 01 [BD 1080p].mkv",
            "Movie 1 - Ephemeral Bond.mkv",
        ] {
            assert_eq!(
                read(title, &["Dragon Ball Z"]),
                ExtraNumber::Certain,
                "{title}"
            );
        }
        assert_eq!(
            read(
                "Pokemon Movie 02 - Revelation Lugia.mkv",
                &["Pocket Monsters", "Pokémon"]
            ),
            ExtraNumber::Certain
        );
        // Inside a longer word it is no name.
        assert_eq!(
            read("[Group] kaguya movie - 01 [1080p].mkv", &["K"]),
            ExtraNumber::Doubtful
        );
        assert_eq!(
            read(
                "[Group] Dragon Ball Z - 01 [BD 1080p].mkv",
                &["Dragon Ball Z"]
            ),
            ExtraNumber::No
        );
    }

    #[test]
    fn an_entry_that_is_not_tv_can_be_the_extras() {
        // AniList lists some extras under a name without the label.
        let ova = SeriesAnchors::new(&["Kakegurui Specials"]).with_specials_as_episodes(true);
        for name in [
            "Kakegurui Picture Drama 01.mkv",
            "Movie 1 - Ephemeral Bond.mkv",
        ] {
            assert_eq!(
                parse(name).extra_number(&ova),
                ExtraNumber::Doubtful,
                "{name}"
            );
        }
        // With no show in the name there is nothing to say it is this one.
        assert_eq!(
            parse("Interview 04.mkv").extra_number(&ova),
            ExtraNumber::Certain
        );
    }

    #[test]
    fn a_bare_label_names_no_show() {
        for name in [
            "Interview 4.mkv",
            "Interview 04.mkv",
            "[Group] Picture Drama 01 [1080p].mkv",
            "Extra 1 - Origin.mkv",
            "Omake.mkv",
        ] {
            assert!(parse(name).names_only_an_extra(), "{name}");
        }
        for name in [
            "Interview with Monster Girls 04.mkv",
            "Live On 03.mkv",
            "DAN DA DAN - Interview 4.mkv",
            "04.mkv",
        ] {
            assert!(!parse(name).names_only_an_extra(), "{name}");
        }
    }

    #[test]
    fn an_earlier_number_is_the_names_only_where_the_name_has_it() {
        let in_doubt = |title: &str, name: &str| {
            parse(title).may_be_another_episode(&SeriesAnchors::new(&[name]))
        };
        const SECOND: &str = "JUJUTSU KAISEN Season 2";
        for (title, name) in [
            ("Jujutsu Kaisen - 02 Title - 1", SECOND),
            ("Jujutsu Kaisen 02 Title - 1", SECOND),
            ("Jujutsu Kaisen - 2 Title - 1", SECOND),
            ("Jujutsu Kaisen - (02) Title - 1", SECOND),
            ("Jujutsu Kaisen - [02] Title - 1", SECOND),
            ("Jujutsu Kaisen - 02 Title #1", SECOND),
            ("Chihayafuru - 02 Title - 1", "Chihayafuru 2"),
            ("Digimon Adventure - 02 Title - 1", "Digimon Adventure 02"),
            ("Show 2 - 02 Title - 1", "Show Season 2 Part 2"),
        ] {
            assert_eq!(read(title, &[name]), [1], "{title}");
            assert!(in_doubt(title, name), "{title}");
        }
        for (title, name) in [
            ("Jujutsu Kaisen 2 - 05", SECOND),
            ("Chihayafuru 2 - 05", "Chihayafuru 2"),
            ("Digimon Adventure 02 - 05", "Digimon Adventure 02"),
            // The name without its last or its middle words.
            ("Kaiju 8 - 05", "Kaiju No. 8"),
            ("Kaiju No. 8 - 05", "Kaiju No. 8"),
            ("Mob 100 - 05", "Mob Psycho 100"),
            // A number that opens the name, or stands in brackets.
            ("86 - Eighty Six - 05", "86 EIGHTY-SIX"),
            ("Eighty Six (86) - 22", "86 EIGHTY-SIX"),
            ("3-gatsu no Lion - 05", "3-gatsu no Lion"),
            // The dash is the name's own.
            (
                "Mobile Suit Gundam - 0083 Stardust Memory - 05",
                "Mobile Suit Gundam 0083: Stardust Memory",
            ),
            ("Cyborg 009 (1979) - 01", "Cyborg 009"),
        ] {
            assert!(!in_doubt(title, name), "{title}");
        }
    }

    #[test]
    fn nothing_without_a_matching_name() {
        assert!(read("[Group] Dark Gatherings 05 (1080p)", &["Dark Gathering"]).is_empty());
        assert!(read("[EA]Dark_Gathering_05_", &[]).is_empty());
        assert!(read("[Group]_Dark_Gathering_2023_[1080p]", &["Dark Gathering"]).is_empty());
    }
}
