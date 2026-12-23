//! What only the franchise's names can explain in a title's name.
//!
//! The parser reads a title with no series to ask. It leaves two kinds of
//! number beside the name, the one the name ends in (`Sousou no Frieren 2 -
//! 05`) and a fraction in the episode's place (`Burn the Witch - #0.8`),
//! and it takes the spaces as written (`Ao Ashi` for AniList's "Aoashi").
//! [`TitleView::read_in`] settles them once the entries are known: a word
//! their names write both ways is one word, a number one of their names
//! holds is a word of the name, and any other number that ends a name is
//! the season.
//!
//! A relative's synonym proves nothing: a sequel has "Show 2" there in some
//! language, and with it the rule never ran. The known miss is `Taimadou
//! Gakuen 35 Shiken Shoutai 9 - 12`, a pack from episode 9.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use super::graph::{EntryCard, Franchise, NameFields};
use super::names::NameForm;
use super::{TitleView, unsaid_in};
use crate::services::misgrab::verdict::{JOINED_MAX_WORDS, JOINED_MIN_CHARS};
use crate::services::release_title::{ParsedTitle, fold};

/// The highest number read as a season. A higher one that ends a name is
/// likelier a pack's first episode (`KochiKame 11 - 20`) or the name's own
/// (`Eyeshield 21`).
const MAX_SEASON: i32 = 9;

/// Words whose number is not the show's season.
const COUNTED_WORDS: &[&str] = &[
    "season", "seasons", "part", "cour", "vol", "volume", "movie", "film", "ova", "oad", "ona",
    "special", "specials", "episode", "episodes", "ep", "no", "disc", "box",
];

/// The number a release title's name ends in, when the title goes on to say
/// what of that show it holds and names no season of its own: the `2` of
/// `Show 2 - 05`, `[Show 2][05]`, `Show Series 2 Episode 01`, `Show 2 - 01 ~
/// 10 [BATCH]` and `Show 2 [Batch]`.
pub(super) fn after_the_name(parsed: &ParsedTitle, names: &[String]) -> Option<i32> {
    if !parsed.seasons.numbers.is_empty()
        || parsed.seasons.part.is_some()
        || parsed.special
        || parsed.movie
        || parsed.extra
        || parsed.half_episode
    {
        return None;
    }
    let number = if parsed.episodes.is_some() {
        names.iter().find_map(|name| ending_number(name))
    } else {
        // The parser leaves a number with no episode after it out of the
        // name.
        parsed.ambiguous_number.filter(|_| parsed.is_batch())
    };
    number.filter(|n| (2..=MAX_SEASON).contains(n))
}

/// Not a number padded with a zero: groups write episodes so, never a
/// season, and in `Code Geass 05 - 08` it is the pack's first.
fn ending_number(name: &str) -> Option<i32> {
    let mut words = name.split_whitespace().rev();
    let number = words
        .next()
        .filter(|w| w.len() <= 2 && !w.starts_with('0') && w.bytes().all(|b| b.is_ascii_digit()))?;
    let before = words.next()?.trim_matches(|c: char| !c.is_alphanumeric());
    let counted = COUNTED_WORDS.contains(&before.to_lowercase().as_str());
    (!before.is_empty() && !counted).then(|| number.parse().ok())?
}

/// A title without the bare number from 2 on it ends in, and the number:
/// "Show" and 2 for "Show 2". Not "Kaiju No. 8" or "Digimon Adventure 02".
pub(crate) fn cut_at_number(title: &str) -> Option<(&str, i32)> {
    let number = ending_number(title).filter(|n| *n > 1)?;
    let (show, _) = title.trim_end().rsplit_once(char::is_whitespace)?;
    Some((show.trim_end(), number))
}

/// The words one entry's names write only as one and another's apart, each
/// with its pieces: `aoashi` is `ao ashi`, for "Aoashi 2nd Season" beside
/// the first season's synonym "Ao Ashi - Playmaker". As in the misgrab
/// verdict, a short word is no evidence, and a number is not a piece of a
/// word.
pub(super) fn written_apart(entries: &[EntryCard]) -> HashMap<String, Vec<String>> {
    fn words(entry: &EntryCard) -> impl Iterator<Item = &String> {
        entry.names.all().flat_map(|form| &form.latin)
    }
    let known: HashSet<&String> = entries
        .iter()
        .flat_map(words)
        .filter(|word| {
            word.chars().count() >= JOINED_MIN_CHARS && word.chars().all(char::is_alphabetic)
        })
        .collect();
    let mut apart: HashMap<String, Vec<String>> = HashMap::new();
    let mut only_as_one: HashSet<&String> = HashSet::new();
    for entry in entries {
        let mut both = HashSet::new();
        for form in entry.names.all() {
            for run in (2..=JOINED_MAX_WORDS).flat_map(|len| form.latin.windows(len)) {
                let word = run.concat();
                if known.contains(&word) {
                    apart.entry(word.clone()).or_insert_with(|| run.to_vec());
                    both.insert(word);
                }
            }
        }
        only_as_one.extend(words(entry).filter(|word| !both.contains(*word)));
    }
    apart.retain(|word, _| only_as_one.contains(word));
    apart
}

/// `words` with every word of `apart` in its pieces.
pub(super) fn split<'a, C: FromIterator<String>>(
    apart: &HashMap<String, Vec<String>>,
    words: impl IntoIterator<Item = &'a String>,
) -> C {
    words
        .into_iter()
        .flat_map(|word| {
            let pieces = apart.get(word).map(Vec::as_slice);
            pieces.unwrap_or(std::slice::from_ref(word))
        })
        .cloned()
        .collect()
}

/// `name` with a word written apart, when a name of the franchise writes it
/// so: `Ao Ashi 2nd Season` for `Aoashi 2nd Season`. Nyaa finds only whole
/// words, so a release under that spelling answers no search for the other.
/// `None` when no name does.
pub fn respelled(franchise: &Franchise, name: &str) -> Option<String> {
    let mut changed = false;
    let words: Vec<String> = name
        .split_whitespace()
        .map(|word| {
            let folded = fold(word);
            let bare = folded.trim_matches(|c: char| !c.is_alphanumeric());
            let apart = franchise.apart.get(bare).map(|pieces| pieces.join(" "));
            changed |= apart.is_some();
            apart.unwrap_or_else(|| word.to_string())
        })
        .collect();
    changed.then(|| words.join(" "))
}

/// The fractions a name writes (`BURN THE WITCH #0.8`).
pub(super) fn fractions(name: &str) -> impl Iterator<Item = &str> {
    name.split(|c: char| !c.is_ascii_digit() && c != '.')
        .map(|run| run.trim_matches('.'))
        .filter(|run| run.bytes().filter(|b| *b == b'.').count() == 1)
}

/// Whether the name has the number as a word (`Digimon Adventure 02`), not
/// as a season marker.
pub(super) fn holds(form: &NameForm, number: i32) -> bool {
    form.latin.iter().any(|word| word.parse() == Ok(number))
}

fn in_a_name(entry: &EntryCard, number: i32) -> bool {
    entry.names.all().any(|form| holds(form, number))
}

/// Whether the entry is the one a number after the show's name counts: its
/// season, its part, its place in a series of films, or a word of a
/// series' name.
pub(super) fn counts(entry: &EntryCard, number: i32) -> bool {
    entry.seasons.contains(&number)
        || entry.parts.contains(&number)
        || entry.sequence == Some(number)
        || entry.is_series() && in_a_name(entry, number)
}

impl TitleView {
    /// The view with its words in the pieces the franchise's names have them
    /// in. Whatever compares the two needs it.
    pub(super) fn spelled_in(&self, franchise: &Franchise) -> Cow<'_, TitleView> {
        let mut view = Cow::Borrowed(self);
        let apart = &franchise.apart;
        if self
            .latin
            .union(&self.notes_latin)
            .any(|word| apart.contains_key(word))
        {
            let view = view.to_mut();
            view.latin = split(apart, &self.latin);
            view.notes_latin = split(apart, &self.notes_latin);
            view.continued = self
                .continued
                .iter()
                .map(|note| split(apart, note))
                .collect();
        }
        view
    }

    /// The view with the title's name read by the franchise's names.
    pub(super) fn read_in(&self, franchise: &Franchise) -> Cow<'_, TitleView> {
        let mut view = self.spelled_in(franchise);
        if let Some(fraction) = &self.fraction
            && franchise
                .entries()
                .iter()
                .any(|entry| entry.fractions.contains(fraction))
        {
            let view = view.to_mut();
            for part in fraction.split('.').map(str::to_string) {
                for reading in view.exact.iter_mut().flatten() {
                    reading.name.push_str(&part);
                    reading.words.push(part.clone());
                }
                view.numbers.insert(part);
            }
        }
        // Not a number of the target's own name, nor of a name of another
        // entry the title says in full: there the names tell the two apart
        // (`Otome Game Sekai wa Mob ni Kibishii Sekai desu 2`). A sequel's
        // synonym in another language proves nothing.
        let target = franchise.target();
        if let Some(number) = self.after_name
            && !in_a_name(target, number)
            && !franchise.entries().iter().any(|entry| {
                NameFields::CANONICAL
                    .into_iter()
                    .filter(|field| target.names.has(*field))
                    .flat_map(|field| entry.names.get(field))
                    .any(|form| holds(form, number) && unsaid_in(form, &view) == Some(0))
            })
        {
            let view = view.to_mut();
            let is_it = |word: &String| word.parse() == Ok(number);
            view.latin.retain(|word| !is_it(word));
            view.numbers.retain(|word| !is_it(word));
            view.lone_number = None;
            view.claims.season = Some(number);
            view.claims.seasons = vec![number];
            view.claims.season_after_name = true;
        }
        view
    }
}
