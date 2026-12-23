//! Whether a file kept in a series' folder goes by the name of a show that
//! has nothing to do with the series: `JoJo's Bizarre Adventure - Diamond
//! is Unbreakable - 05` in Amagi Brilliant Park's.
//!
//! The franchise holds only the series' relatives, so a stranger's name is
//! `Neither` to [`identify`](super::identify). Two questions stand in:
//!
//! - Is it the name of a library series outside the franchise
//!   ([`LibraryShows`])? Then the file is that show's.
//! - Is it like anything the series goes by ([`SeriesWords`])? If not,
//!   nothing says the file is the series', and nothing proves it isn't: over
//!   the corpus 1% of a series' own names are like none of its titles, a
//!   group's short form (`Seitsu`) or a title AniList doesn't have. One word
//!   in common is too little (`Tokyo Ghoul` and Tokyo Revengers): 3% of other
//!   shows' names have one, and 0.6% are alike.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex_lite::Regex;

use super::graph::{Franchise, NameFields};
use super::names::{self, NameForm};
use crate::models::series::Series;
use crate::services::manual_import::matching::similarity;
use crate::services::media;
use crate::services::release_title::{self, NameZones};

/// Words that name a file and no show (`Disc 1 - 05`, `Track 05`), on top
/// of the format words. Written as `release_title::fold` leaves them.
const FILE_WORDS: &[&str] = &[
    "ad",
    "ads",
    "cd",
    "chapter",
    "commercial",
    "disc",
    "disk",
    "dvd",
    "ep",
    "eps",
    "file",
    "preview",
    "previews",
    "title",
    "track",
    "video",
    // An episode in other languages. The parser knows `Episodio`.
    "aflevering",
    "afsnit",
    "avsnitt",
    "bolum",
    "capitulo",
    "chapitre",
    "epizoda",
    "folge",
    "jakso",
    "odcinek",
    "puntata",
    "серия",
    "серія",
    "эпизод",
    // And a season.
    "saison",
    "seizoen",
    "sezon",
    "staffel",
    "stagione",
    "temporada",
    "сезон",
];

/// The fewest letters a name written as one word is looked up by.
const MIN_JOINED: usize = 4;

/// How alike a name with one word of the series' has to be to the name that
/// has the word ([`similarity`]).
const MIN_ALIKE: f32 = 0.5;

/// Every word a series goes by: its names, its folder's and those of its
/// relatives, whose names its own files often carry.
pub struct SeriesWords {
    /// Each name's Latin words, season markers aside.
    names: Vec<Vec<String>>,
    ideographs: HashSet<char>,
    joined: Vec<String>,
    initials: HashSet<String>,
}

impl SeriesWords {
    pub fn of(franchise: Option<&Franchise>, names: &[String]) -> Self {
        let own: Vec<NameForm> = names.iter().map(|name| NameForm::of(name)).collect();
        let relatives = franchise
            .into_iter()
            .flat_map(Franchise::entries)
            .flat_map(|entry| NameFields::ALL.iter().flat_map(|f| entry.names.get(*f)));
        let mut words = Self {
            names: Vec::new(),
            ideographs: HashSet::new(),
            joined: Vec::new(),
            initials: HashSet::new(),
        };
        for form in own.iter().chain(relatives) {
            words.names.push(form.latin.clone());
            words.ideographs.extend(ideographs(form));
            words.joined.push(joined(form));
            words
                .initials
                .insert(form.words.iter().filter_map(|w| w.chars().next()).collect());
        }
        words.joined.retain(|name| name.len() >= MIN_JOINED);
        words
    }

    /// Whether the show a file's `zones` name is like none of the series'.
    /// Not for a name that says no show (`Disc 1`).
    pub fn say_nothing_of(&self, zones: &NameZones) -> bool {
        let (named, notes) = (forms(&zones.names), forms(&zones.notes));
        named.iter().any(names_a_show) && !named.iter().chain(&notes).any(|form| self.know(form))
    }

    fn know(&self, form: &NameForm) -> bool {
        // A Chinese title and a Japanese one differ in some characters.
        let ideographs: HashSet<char> = ideographs(form).collect();
        // `SPYxFAMILY` and `danmachi5`.
        let joined = joined(form);
        let joined = joined.trim_end_matches(|c: char| c.is_ascii_digit());
        self.have_a_name_like(&form.latin)
            || ideographs.intersection(&self.ideographs).count() > 1
            // `SnK`, `SnK S2`, whatever season's title follows it.
            || matches!(form.latin.as_slice(), [word] if form.cjk.is_empty()
                && word.chars().count() > 1
                && self.initials.iter().any(|own| own.starts_with(word.as_str())))
            || joined.len() >= MIN_JOINED
                && self
                    .joined
                    .iter()
                    .any(|own| own.contains(joined) || joined.contains(own.as_str()))
    }

    /// Whether one of the series' names has two of the `latin` words
    /// (`Stardust Crusaders Egypt Arc`), or one and is much alike:
    /// `Shakuga no Shana` for Shakugan no Shana, and not `Tokyo Ghoul` for
    /// Tokyo Revengers. A name inside the other is alike.
    fn have_a_name_like(&self, latin: &[String]) -> bool {
        let said: HashSet<&String> = latin.iter().filter(|w| says_a_show(w)).collect();
        self.names.iter().any(
            |own| match said.iter().filter(|w| own.contains(w)).count() {
                0 => false,
                1 => similarity(&own.concat(), &latin.concat()) >= MIN_ALIKE,
                _ => true,
            },
        )
    }
}

/// Whether a file's `number` opens the `name` read off it, and what follows
/// is the episode's title (`01 - The Day a Demon Awakens`, `Ep-01 Secret
/// Society`, `05v2`, `05-06 - The Long Road`), not a show's. `3-gatsu no
/// Lion - 03` and `3-gatsu no Lion - S01E03` name an episode after it.
pub fn is_titled_by_its_episode(name: &str, file_name: &str, number: i32) -> bool {
    // Behind the group's brackets: a number, or a range or half of one, and
    // its version.
    static OPENING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:[\[(【][^\])】]*[\])】][\s._-]*)*((?:(?:ep|eps|episode)[\W_]*)?(\d+)(?:-\d+|[.,]5)?(?:v\d)?)(?:[\W_]|$)",
        )
        .unwrap()
    });
    let Some(found) = OPENING.captures(file_name) else {
        return false;
    };
    let (Some(opening), Some(first)) = (found.get(1), found.get(2)) else {
        return false;
    };
    if first.as_str().parse() != Ok(number) {
        return false;
    }
    let title = &file_name[opening.end()..];
    // The parser drops signs inside a name, and a half episode's number.
    let letters = |text: &str| -> String { text.chars().filter(|c| c.is_alphanumeric()).collect() };
    let name = letters(name);
    if !letters(&file_name[opening.start()..]).starts_with(&name)
        && !letters(title).starts_with(&name)
    {
        return false;
    }
    let title = title.trim_start_matches(|c: char| c.is_whitespace() || ".,_-:".contains(c));
    let rest = release_title::parse(title);
    rest.episodes.is_none() && rest.ambiguous_number != Some(number)
}

/// Whether `zones` say a show at all (`Disc 1 - 05` and `05` don't).
pub fn say_a_show(zones: &NameZones) -> bool {
    forms(&zones.names).iter().any(names_a_show)
}

fn forms(names: &[String]) -> Vec<NameForm> {
    names.iter().map(|name| NameForm::of(name)).collect()
}

fn names_a_show(form: &NameForm) -> bool {
    !form.cjk.is_empty() || form.latin.iter().any(|word| says_a_show(word))
}

fn says_a_show(word: &str) -> bool {
    word.chars().any(char::is_alphabetic)
        && !names::says_no_entry(word)
        && !names::is_extra(word)
        && !names::is_volume(word)
        && !FILE_WORDS.contains(&word)
}

fn ideographs(form: &NameForm) -> impl Iterator<Item = char> {
    form.cjk
        .iter()
        .flat_map(|run| run.chars())
        .filter(|c| names::is_cjk(*c) && !matches!(c, '\u{3040}'..='\u{30FF}'))
}

/// A name's words as one, without the `x` that `SPY×FAMILY` and `Kiss x
/// Sis` write in three ways.
fn joined(form: &NameForm) -> String {
    form.words.concat().replace('x', "")
}

/// The names the files of a show go by when `title` has a bracket: AniList
/// tells shows of one name apart by it (`(TV)`, `(2019)`), and a file leaves
/// it out or its reading ends there. A title with none is taken whole:
/// `Special 7: Special Crime Investigation Unit` would read `Special`.
fn without_its_brackets(title: &str) -> Vec<String> {
    static BRACKETS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[(\[【（［][^)\]】）］]*[)\]】）］]").unwrap());
    if !BRACKETS.is_match(title) {
        return Vec::new();
    }
    let bare = BRACKETS.replace_all(title, " ");
    [title, &*bare]
        .into_iter()
        .filter_map(|title| {
            let file = format!("{} - 01", media::sanitize_folder_name(title));
            let zones = release_title::parse(&file).name_zones();
            zones.names.into_iter().next()
        })
        .filter(|name| names_a_show(&NameForm::of(name)))
        .collect()
}

/// The shows in the library by their names, seasons, years and brackets
/// aside. A name that two of them have finds both.
#[derive(Default)]
pub struct LibraryShows(HashMap<String, Vec<(i64, Option<i64>)>>);

impl LibraryShows {
    pub fn of(rows: &[Series]) -> Self {
        let mut shows: HashMap<String, Vec<(i64, Option<i64>)>> = HashMap::new();
        for row in rows {
            let alternates = row.alternate_title_list();
            let names: HashSet<String> = [
                &row.title,
                &row.title_romaji,
                &row.title_english,
                &row.title_native,
            ]
            .into_iter()
            .chain(&alternates)
            .flat_map(|title| {
                let mut names = without_its_brackets(title);
                names.push(title.clone());
                names
            })
            .map(|name| names::show_name(&name))
            .filter(|name| !name.is_empty())
            .collect();
            for name in names {
                shows
                    .entry(name)
                    .or_default()
                    .push((row.anilist_id, row.mal_id));
            }
        }
        Self(shows)
    }

    /// Whether `name` is a library series' that is neither the series
    /// `anilist_id` nor one of its `franchise`. Which season of a show a
    /// name means is [`super::another_series_by_name`]'s to say.
    pub fn have_apart_from(
        &self,
        anilist_id: i64,
        franchise: Option<&Franchise>,
        name: &str,
    ) -> bool {
        self.0
            .get(&names::show_name(name))
            .into_iter()
            .flatten()
            .filter(|(id, _)| *id != anilist_id)
            .any(|(id, mal_id)| {
                !franchise.is_some_and(|f| {
                    f.entries()
                        .iter()
                        .any(|e| e.id == *id || mal_id.is_some() && e.mal_id == *mal_id)
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{SeriesWords, is_titled_by_its_episode, without_its_brackets};
    use crate::services::release_title::parse;

    #[test]
    fn only_a_title_with_a_bracket_has_a_name_without_it() {
        for (title, plain) in [
            ("JoJo's Bizarre Adventure (TV)", "JoJo's Bizarre Adventure"),
            ("Golgo 13 (TV)", "Golgo 13"),
            ("Fruits Basket (2019)", "Fruits Basket"),
            ("AKIRA (Shin Anime)", "AKIRA"),
        ] {
            let names = without_its_brackets(title);
            assert!(names.iter().any(|name| name == plain), "{title}: {names:?}");
        }
        for title in [
            "Special 7: Special Crime Investigation Unit",
            "Golgo 13: The Professional",
            // A number alone names no show.
            "22/7 (nanabun no nijyuuni)",
        ] {
            assert_eq!(without_its_brackets(title), Vec::<String>::new(), "{title}");
        }
    }

    #[test]
    fn a_name_shares_nothing_with_a_series_it_has_no_word_of() {
        let words = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            SeriesWords::of(None, &names)
        };
        let amagi = words(&["Amagi Brilliant Park", "甘城ブリリアントパーク"]);
        for file in [
            "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 05 [1080p].mkv",
            "[ASW] Yuru Camp S3 - 02 [1080p HEVC x265 10Bit][AAC].mkv",
            "JoJo's Bizarre Adventure - S01E05.mkv",
            "Bleach - 05.mkv",
            "進撃の巨人 - 05.mkv",
        ] {
            assert!(amagi.say_nothing_of(&parse(file).name_zones()), "{file}");
        }
        for file in [
            "[Commie] Amagi Brilliant Park - 05 [720p].mkv",
            "AmagiBrilliantPark - 05.mkv",
            "Amagi - 05.mkv",
            // An alternate name in brackets is a name too.
            "[Group] Fairground Tales (Amagi) - 05.mkv",
            // No show is named at all.
            "05.mkv",
            "S01E05 - The Long Road.mkv",
            "Episode 05 - The Long Road.mkv",
            "Season 1 - 05.mkv",
            "Disc 1 - 05.mkv",
            "Track 05.mkv",
            "Vol 2 - 05.mkv",
            "Folge 05.mkv",
            "Capítulo 05.mkv",
            "Odcinek 05.mkv",
            "Bölüm 05.mkv",
            "Серия 05.mkv",
            "Staffel 1 Folge 05.mkv",
            "Temporada 1 - 05.mkv",
            "Сезон 1 Серия 05.mkv",
        ] {
            assert!(!amagi.say_nothing_of(&parse(file).name_zones()), "{file}");
        }
        for (names, file) in [
            (
                &["SPY×FAMILY"][..],
                "[CrappySubs] SPYxFAMILY - S03E08 (WEB CR EAC3 1080p).mkv",
            ),
            (
                &["Kiss x Sis"],
                "[Yousei-raws] KissXSis OAD - 05 [DVDrip 1280x720 x264 FLAC].mkv",
            ),
            (
                &["Danjon", "DanMachi"],
                "[Erai-raws] danmachi5 - 03 [720p][5A9ECDBD].mkv",
            ),
            (&["Shingeki no Kyojin", "進撃の巨人"], "进击的巨人 - 05.mkv"),
            (&["Shingeki no Kyojin Season 2"], "[Group] SnK - 05.mkv"),
            (&["Sword Art Online II"], "SAO II - 05.mkv"),
            (&["Sword Art Online II"], "SAO S2 - 05.mkv"),
        ] {
            assert!(
                !words(names).say_nothing_of(&parse(file).name_zones()),
                "{file}"
            );
        }
    }

    #[test]
    fn a_word_in_common_does_not_make_two_names_alike() {
        for (series, stranger) in [
            (
                "Tokyo Revengers",
                "[BlurayDesuYo] Tokyo Ghoul - Jack OVA (BD 1280x720 10bit AAC) [32CE496B].mkv",
            ),
            (
                "Boku no Hero Academia",
                "Boku no Kokoro no Yabai Yatsu - 05.mkv",
            ),
        ] {
            let words = SeriesWords::of(None, &[series.to_string()]);
            let name = parse(stranger).name_zones();
            assert!(words.say_nothing_of(&name), "{stranger}");
        }
        for (series, own) in [
            (
                "Shakugan no Shana",
                "[Khaoklong] Shakuga no Shana S01E01 (BD 1080p AV1 Opus).mkv",
            ),
            (
                "Hyouken no Majutsushi ga Sekai wo Suberu II",
                "[Onalrie] Hyouken no Majutsushi ga Sekai o Suberu - S02E02 [1080p WEBRip AV1].mkv",
            ),
            // The short name with a season, and with more after it.
            (
                "Mushoku Tensei: Isekai Ittara Honki Dasu",
                "[SubsPlease] Mushoku Tensei S2 - 01v2 (480p) [7C54BA2D].mkv",
            ),
            ("MONSTER", "Monster - Chapter 01 - Herr Dr. Tenma.mkv"),
            (
                "JoJo no Kimyou na Bouken: Stardust Crusaders - Egypt-hen",
                "Stardust Crusaders Egypt Arc - 05.mkv",
            ),
        ] {
            let words = SeriesWords::of(None, &[series.to_string()]);
            let name = parse(own).name_zones();
            assert!(!words.say_nothing_of(&name), "{own}");
        }
    }

    #[test]
    fn a_number_that_opens_a_name_has_the_episode_s_title_after_it() {
        for (file, number, titled) in [
            ("[Hal-Cerberus] 01 - The Day a Demon Awakens.mkv", 1, true),
            ("Ep-01 Secret Society of the Magic-Sealed City.mkv", 1, true),
            ("05. The Long Road.mkv", 5, true),
            ("05v2.mkv", 5, true),
            ("[Group] 05v2 - The Long Road [1080p].mkv", 5, true),
            ("05-06 - The Long Road.mkv", 5, true),
            // The number again, in the title.
            ("05. 5 Days Left.mkv", 5, true),
            ("05,5 - Great Orcus Labyrinth.mkv", 5, true),
            ("05.5 - Great Orcus Labyrinth.mkv", 5, true),
            // The number again, as the episode.
            ("[Group] 3-gatsu no Lion - 03 [1080p].mkv", 3, false),
            ("3-gatsu no Lion - 03v2.mkv", 3, false),
            ("3-gatsu no Lion 03.mkv", 3, false),
            ("3-gatsu no Lion - S01E03.mkv", 3, false),
            ("3-gatsu no Lion Ep03.mkv", 3, false),
            ("5.toubun.no.Hanayome.S01E05.1080p.mkv", 5, false),
            ("2.5 Jigen no Ririsa S01E02.mkv", 2, false),
            ("02 - JoJo's Bizarre Adventure - 05.mkv", 2, false),
            ("91 Days - 05.mkv", 5, false),
            ("Naruto - 05.mkv", 5, false),
        ] {
            let name = parse(file).name_zones().names.remove(0);
            let read = is_titled_by_its_episode(&name, file, number);
            assert_eq!(read, titled, "{file}: {name}");
        }
    }
}
