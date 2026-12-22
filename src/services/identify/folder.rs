//! Whose a folder inside a series' own folder is, by the name it goes by.
//!
//! The question is another one than a release title's. The folder is
//! where the series' files are kept, so the series' own name on it, or the
//! start of that name, says nothing against the series: `Hunter x Hunter`
//! is the 2011 series' in the 2011 series' folder, whatever the 1999 one is
//! titled. [`identify`] is asked past that.
//!
//! So the series' own name, or the start of it, is asked about first and
//! settles it (`Steins;Gate (Complete Series)` in Steins;Gate 0's folder),
//! unless the folder claims a part or a year that is not the series'
//! (`Cyborg 009 (1979)` in the 1968 series'). A last number the parser
//! leaves out of a name (`Steins;Gate 0`, `Chihayafuru 2+OVA`) belongs to
//! it when another entry is titled that way, and a box's or a disc's never
//! does.
//!
//! `tests/identify_corpora.rs` holds that no series title of the corpus
//! (4,976) reads as another entry's in its own series' folder.

use std::sync::LazyLock;

use regex_lite::Regex;

use super::graph::{EntryCard, Franchise};
use super::names;
use super::{
    ExactName, PreparedTitle, Tier, TitleView, Verdict, dropped_from, identify_prepared, structure,
};
use crate::services::release_title;

/// The number of a box or a disc, which is no part of a show's name
/// (`Naruto - Set.3` is not the third film's).
static RE_BOX_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:box|set|disc|disk|volume|vol|cd|dvd|bd)[\s._-]*\d{1,3}\b")
        .expect("RE_BOX_NUMBER compiles")
});

/// Whether the folder `dir`, kept in the target's folder, goes by the
/// name of another entry of the franchise: `K-On!!` in K-ON!'s folder,
/// `Minami-ke Okawari`, `Chihayafuru 2`. `None` when its name is none of
/// theirs (`BD`, `Disc 2`), and a folder around it may say more.
///
/// `Tier::Marker` does not count: it rests on what a name leaves out, and a
/// folder is often named short. For the same reason only a series with
/// several episodes is asked about: a special's own folder may say no more
/// than `Shakugan no Shana Special`, and another short name can fit that
/// better.
pub fn folder_is_another_entrys(franchise: &Franchise, dir: &str) -> Option<bool> {
    let target = franchise.target();
    if !target.is_series() {
        return Some(false);
    }
    let dir = RE_BOX_NUMBER.replace_all(dir, " ");
    let view = TitleView::of(&release_title::parse(&dir));
    let name = before_brackets(&dir);
    // The series' whole title, unless what follows it in brackets claims
    // more (`Cyborg 009 (1979)` in the 1968 series' folder).
    if titled_so(target, &names::marked_title(name), |title, name| {
        title == name
    }) && TitleView::of(&release_title::parse(name)).claims == view.claims
    {
        return Some(false);
    }
    // A last number belongs to the name when an entry is titled that way,
    // which the parser cannot know (`Steins;Gate 0`).
    if let Some(numbered) = view.name_with_its_number(name)
        && !target.exact_names.iter().any(|t| t.starts_with(&numbered))
        && franchise
            .entries()
            .iter()
            .any(|entry| entry.exact_names.contains(&numbered))
    {
        return Some(true);
    }
    if view.starts_a_title_of(target) && !structure::fit(target, &view.claims).incompatible() {
        return Some(false);
    }
    // A folder that names a season gives it to its files, which are then not
    // asked about, so there is no season tag to read past.
    let title = PreparedTitle {
        view,
        untagged: None,
    };
    match identify_prepared(franchise, &title) {
        Verdict::Neither => None,
        Verdict::Rival(r) => Some(r.entry.is_some() && r.tier != Tier::Marker),
        _ => Some(false),
    }
}

/// What is written before the first bracket, past the group and whatever
/// else is in brackets at the start.
fn before_brackets(dir: &str) -> &str {
    let mut open = dir.trim();
    while let Some((_, rest)) = open
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .or_else(|| open.strip_prefix('(').and_then(|r| r.split_once(')')))
    {
        open = rest.trim_start();
    }
    open.split(['[', '(']).next().unwrap_or(open)
}

impl TitleView {
    /// The title's name with the number that ends it in `written`. A
    /// number with more after it is not the name's last
    /// (`Show 2 The Movie`), kind words aside (`Chihayafuru 2+OVA`).
    fn name_with_its_number(&self, written: &str) -> Option<String> {
        let ExactName { name, words, .. } = self.exact.first()?.first()?;
        let written = names::clean_words(written);
        let (number, after) = written.strip_prefix(words.as_slice())?.split_first()?;
        (number.len() <= 3
            && number.chars().all(|c| c.is_ascii_digit())
            && after.first().is_none_or(|word| names::says_no_entry(word)))
        .then(|| format!("{name}{number}"))
    }

    /// The title's name is one of the entry's titles or the start of one:
    /// `Hunter x Hunter` for `Hunter x Hunter (2011)`, `K-On` for `K-ON!`,
    /// and not `K-On!!`.
    fn starts_a_title_of(&self, entry: &EntryCard) -> bool {
        let as_written = self.exact.iter().filter_map(|readings| readings.first());
        as_written.map(|n| &n.name).any(|name| {
            let marked = self.marked.iter().find(|(clean, _)| clean == name);
            let name = marked.map_or(name, |(_, marked)| marked);
            titled_so(entry, name, |title, name| title.starts_with(name))
        })
    }
}

/// Whether `is` holds between a title of the entry and `marked` (a
/// [`names::marked_title`]), both without their marks, and the name has no
/// mark the title doesn't: a folder may drop some, and `K-On!!` is not
/// `K-ON!`.
fn titled_so(entry: &EntryCard, marked: &str, is: impl Fn(&str, &str) -> bool) -> bool {
    let name = names::clean_title_of_marked(marked);
    !name.is_empty()
        && entry.marked_names.iter().any(|title| {
            let clean = names::clean_title_of_marked(title);
            is(clean, name) && dropped_from(&marked[name.len()..], &title[clean.len()..])
        })
}
