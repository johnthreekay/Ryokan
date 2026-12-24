//! Title and file-name helpers for search and pack narrowing: a target's
//! season and part number, its subtitle, picking a pack's wanted files,
//! and media-file detection.

use std::sync::LazyLock;

use regex_lite::Regex;

use crate::services::anilist::AnimeDetail;
use crate::services::{cour_tags, media, release_title};

use super::collect_aliases;

/// The season marker in the series' titles, or 0 (read as season 1).
pub fn infer_season_from_detail(detail: &AnimeDetail) -> i32 {
    let aliases = collect_aliases(detail);
    for alias in &aliases {
        let s = infer_season_from_title(alias);
        if s > 0 {
            return s;
        }
    }
    0
}

pub(super) fn infer_season_from_title(title: &str) -> i32 {
    release_title::season_marker(title).unwrap_or(0)
}

// ── Regexes for extract_part_number ───────────────────────────
//
// A part number (Kizumonogatari I/II/III) is not a season: it picks a
// file in a pack, while `infer_season_from_detail` serves the queries.
static RE_PART_N: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:part|chapter|movie|film)\s*(\d{1,2})\b").unwrap());

/// A Roman numeral II to IX at a word boundary, before `:`, `-`, a space
/// or the end ("Kizumonogatari II: Nekketsu-hen").
///
/// Single-letter numerals (`I`, `V`, `X`) are deliberately excluded: they
/// fire on "I Want to Eat Your Pancreas", "V for Vendetta", "X/1999". So
/// "Kizumonogatari I" gets the whole pack; "Part 1" still works through
/// [`RE_PART_N`].
static RE_ROMAN_PART: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(ii{1,2}|iv|vi{1,3}|ix)\b(?:\s*[:\-]|$|\s)").unwrap());

/// The part number in the detail's titles (`Part N`, `Chapter N`,
/// `Movie N`, `Film N`, else a Roman numeral), so
/// `pick_wanted_file_indices` can pick Kizumonogatari II's file out of a
/// pack. `None` for most entries.
pub fn extract_part_number(detail: &AnimeDetail) -> Option<i32> {
    part_number_of_titles(&[
        detail.title_english.as_str(),
        detail.title_romaji.as_str(),
        detail.title_native.as_str(),
    ])
}

/// [`extract_part_number`] over any of a series' titles.
pub fn part_number_of_titles(titles: &[&str]) -> Option<i32> {
    for title in titles.iter().filter(|t| !t.is_empty()) {
        if let Some(caps) = RE_PART_N.captures(title)
            && let Some(n) = caps.get(1).and_then(|m| m.as_str().parse::<i32>().ok())
            && (1..=20).contains(&n)
        {
            return Some(n);
        }
        if let Some(caps) = RE_ROMAN_PART.captures(title)
            && let Some(m) = caps.get(1)
            && let Some(n) = release_title::roman_value(m.as_str())
        {
            return Some(n as i32);
        }
    }
    None
}

/// The number a title gives its film, and the show before it, normalized:
/// `("kizumonogatari", 2)`. Besides a part number, one that ends the title or
/// stands before its subtitle (`Broken Blade 2`, `Boukoku no Akito 2 - ...`),
/// and a numeral with a full stop (`[Heaven's Feel] II. lost butterfly`).
/// The show is written without its apostrophes, as `identify` reads names.
pub(crate) fn numbered_show(title: &str) -> Option<(String, i32)> {
    static RE_LAST_NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\s#](\d{1,2})(?:\s*:|\s+-\s|\s*$)").unwrap());
    let title = title.replace(". ", " ").replace(['\'', '\u{2019}'], "");
    if let Some(part) = part_number_of_titles(&[&title]) {
        let mark = part_marks(&title, part).into_iter().next()?;
        return Some((show_before_mark(&mark.before), part));
    }
    let number = RE_PART_N
        .captures(&title)
        .or_else(|| RE_LAST_NUMBER.captures(&title))?
        .get(1)?;
    let before = normalize_subtitle(&title[..number.start()]);
    let show = show_before_mark(&before);
    let value = number.as_str().parse().ok()?;
    // `Movie 24` is a count, `Show 24` can be the show's name.
    let most = if ends_in_part_word(&before) { 99 } else { 20 };
    (!show.is_empty() && (1..=most).contains(&value)).then_some((show, value))
}

/// The show in a file's title with the number cut out of it: `Show the Movie
/// - Chapter` is `show`.
pub(crate) fn show_without_part_words(title: &str) -> String {
    let words = normalize_subtitle(&title.replace(['\'', '\u{2019}'], ""));
    if ends_in_part_word(&words) {
        show_before_mark(&words)
    } else {
        title.to_string()
    }
}

/// Whether the number is a film's by the word before it: `Movie 2`. `Part 2`
/// can be half of one, and so can the second file of `Movie - 02`.
pub(crate) fn numbers_a_film(title: &str) -> bool {
    static RE_FILM_N: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(?:movie|film)[\s#]*(?:\d{1,2}|[ivx]+)\b").unwrap());
    RE_FILM_N.is_match(title)
}

/// Whether the files are of more than one season: the second episode of
/// each season of the show (`S01E02`, `S02E02`), and no film's second part.
fn are_of_several_seasons(filenames: &[String], ids: &[usize]) -> bool {
    let mut seasons = ids.iter().filter_map(|&i| {
        let span = media::parse_file_path(&filenames[i])?;
        cour_tags::season_of_file(&filenames[i], &span)
    });
    seasons
        .next()
        .is_some_and(|first| seasons.any(|season| season != first))
}

/// The indices of a pack's files that belong to the target, or `None`
/// when it can't be narrowed (keeping everything beats skipping the one
/// file wanted).
///
/// Tried in order, the surest first:
///
/// 1. the files whose name writes the target's part after its own show
///    (`Kizumonogatari II - Nekketsu-hen`, `Code Geass Movie 02`);
/// 2. the target's own subtitle ([`extract_season_subtitle`]: "Stardust
///    Crusaders" in a JoJo pack);
/// 3. the part's number right after its own show (`Kizumonogatari 02`);
/// 4. that number as a release title writes it, whatever the file names:
///    smol's Kizumonogatari films are `Monogatari - S09E01` to `E03`.
///
/// Non-media files are ignored, and a selection past the target's episode
/// count (`within_episode_slack`) is refused.
///
/// A franchise root with no subtitle of its own (JoJo S1) is deliberately
/// not narrowed: pack sibling detection downloads the whole pack and adds
/// the siblings instead, which doesn't depend on AniList listing every
/// sibling.
pub fn pick_wanted_file_indices(filenames: &[String], detail: &AnimeDetail) -> Option<Vec<usize>> {
    let part = PartInPack::read(filenames, detail);
    let of_one_season = |ids: &Vec<usize>| !are_of_several_seasons(filenames, ids);
    part.as_ref()
        .and_then(PartInPack::files_that_write_it)
        .or_else(|| {
            let subtitle = extract_season_subtitle(detail)?;
            pick_by_subtitle_include(filenames, &subtitle, detail)
        })
        .or_else(|| pick_by_film_name(filenames, detail))
        .or_else(|| {
            let numbered = part.as_ref()?.files_numbered_after_the_show();
            numbered.filter(of_one_season)
        })
        .or_else(|| {
            let numbered = part.as_ref()?.files_with_the_number();
            numbered.filter(of_one_season)
        })
}

/// The words a part's number follows. The first two count any series'
/// parts. A film's number is no episode number: `InuYasha - 002` is not
/// `InuYasha the Movie 2`.
const PART_WORDS: [&str; 4] = ["part", "chapter", "movie", "film"];

/// A part number in a name, and the text around it.
struct PartMark {
    before: String,
    after: String,
    /// It follows one of [`PART_WORDS`]. A bare numeral can be the show's
    /// own (`Lupin III`).
    worded: bool,
}

/// Every place `name` writes the number `part`.
fn part_marks(name: &str, part: i32) -> Vec<PartMark> {
    [&RE_PART_N, &RE_ROMAN_PART]
        .into_iter()
        .flat_map(|re| re.captures_iter(name))
        .filter_map(|caps| caps.get(1))
        .filter(|number| {
            let number = number.as_str();
            let value = number.parse().ok();
            value.or_else(|| release_title::roman_value(number).map(|n| n as i32)) == Some(part)
        })
        .map(|number| {
            let before = normalize_subtitle(&name[..number.start()]);
            PartMark {
                worded: ends_in_part_word(&before),
                before,
                after: normalize_subtitle(&name[number.end()..]),
            }
        })
        .collect()
}

fn ends_in_part_word(name: &str) -> bool {
    name.rsplit(' ')
        .next()
        .is_some_and(|word| PART_WORDS.contains(&word))
}

/// The show in the (normalized) text before a part's number: no `the
/// Movie`, `Gekijouban` or `0079`.
fn show_before_mark(before: &str) -> String {
    let four_digits = |word: &str| word.len() == 4 && word.bytes().all(|b| b.is_ascii_digit());
    let mut words: Vec<&str> = before.split_whitespace().collect();
    while words
        .last()
        .is_some_and(|word| PART_WORDS.contains(word) || *word == "the" || four_digits(word))
    {
        words.pop();
    }
    let lead = words
        .iter()
        .take_while(|word| matches!(**word, "gekijouban" | "gekijoban") || four_digits(word))
        .count();
    words[lead..].join(" ")
}

/// What a pack's video says of the target's part.
struct PartFile {
    idx: usize,
    /// Its show, normalized ([`show_named_by_file`]).
    show: String,
    marks: Vec<PartMark>,
    /// The part's number is its episode, or follows its show.
    numbered: bool,
    extra: bool,
}

/// How surely a mark is the target's part, the surest last.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PartMatch {
    /// `Movie 8`: no show at all.
    Nameless,
    /// `Code Geass Movie 02 - Transgression`: the show's name cut short,
    /// with words of the target's own title.
    ShortShow,
    /// `Crown Handler Chapter 1 - Busy Easy Money`: something more, not in
    /// the target's title. Another language's name for it, or a special.
    SaysMore,
    /// `Crown Handler Chapter 1`.
    Plain,
    /// `Kizumonogatari II - Nekketsu-hen`.
    InFull,
}

/// A target known by its part number, and a pack's videos read for it.
struct PartInPack<'a> {
    filenames: &'a [String],
    detail: &'a AnimeDetail,
    part: i32,
    /// The names of its show, and whether a bare number after one counts
    /// its parts (a film's does not).
    shows: Vec<(String, bool)>,
    /// Its titles, normalized, with a space around each.
    titles: String,
    files: Vec<PartFile>,
}

impl<'a> PartInPack<'a> {
    /// `None` when the number can pick no file of this pack.
    fn read(filenames: &'a [String], detail: &'a AnimeDetail) -> Option<Self> {
        // Only for entries of a few episodes (each part one film). A season
        // titled with a numeral ("Mob Psycho 100 III") would otherwise narrow
        // its own 12-episode batch to episode 3.
        const MAX_EPISODES_FOR_PART_NARROWING: i32 = 3;
        let part = extract_part_number(detail)?;
        if detail.effective_episode_count() > MAX_EPISODES_FOR_PART_NARROWING {
            return None;
        }
        let titles = [&detail.title_english, &detail.title_romaji];
        let files = filenames
            .iter()
            .enumerate()
            .filter(|(_, name)| is_media_filename(name))
            .map(|(idx, name)| PartFile::read(idx, name, part))
            .collect();
        let this = Self {
            filenames,
            detail,
            part,
            shows: shows_of_the_part(&titles, part),
            titles: titles
                .map(|title| format!(" {} ", normalize_subtitle(title)))
                .concat(),
            files,
        };
        // Every video writes it: the part's own pack, whose numbers are its
        // episodes. More of the target's show than it has episodes: a
        // season's numeral (`Mob Psycho 100 II - 01` to `13` beside its
        // OVA), or the show's own (`Lupin III - Film 01` to `10`).
        let mut videos = this.files.iter().filter(|file| !file.extra);
        let of_the_show = this
            .files
            .iter()
            .filter(|file| !file.extra && file.marks.iter().any(|mark| this.is_the_show(mark)))
            .count();
        (!videos.all(|file| !file.marks.is_empty())
            && within_expected_episode_count(of_the_show, detail))
        .then_some(this)
    }

    fn is_the_show(&self, mark: &PartMark) -> bool {
        let show = show_before_mark(&mark.before);
        self.shows
            .iter()
            .any(|(name, _)| *name == show || self.goes_by(name, &show))
    }

    /// Whether `show` is the target's show `name` with words left out before
    /// it (`Keroro Super Duper Movie 2` of `Sergeant Keroro: The Super Duper
    /// Movie 2`), or with some of the target's other title there (`Gundam
    /// Reconguista in G`). What stands right before the number tells the
    /// shows of a franchise apart (`Zeta Gundam: A New Translation II`), so
    /// that is the same in both, and more than one word.
    fn goes_by(&self, name: &str, show: &str) -> bool {
        let words = |text: &str| -> Vec<String> {
            text.split(' ')
                .filter(|word| !matches!(*word, "the" | "and" | "und"))
                .map(str::to_string)
                .collect()
        };
        let (name, show) = (words(name), words(show));
        name.len().min(show.len()) > 1
            && (name.ends_with(&show) || show.ends_with(&name))
            && show
                .iter()
                .all(|word| self.titles.contains(&format!(" {word} ")))
    }

    fn matched(&self, mark: &PartMark) -> Option<PartMatch> {
        let show = show_before_mark(&mark.before);
        let says_more = mark
            .after
            .split(' ')
            .any(|word| word.len() >= 4 && !PART_WORDS.contains(&word));
        // Its words, or a telling one of them, in the target's titles.
        let in_full = says_more
            && (self.titles.contains(&format!(" {} ", mark.after))
                || mark.after.split(' ').any(|word| {
                    word.len() >= 5
                        && !PART_WORDS.contains(&word)
                        && !show.split(' ').any(|named| named == word)
                        && self.titles.contains(&format!(" {word} "))
                }));
        if show.is_empty() {
            return (mark.worded && !says_more).then_some(PartMatch::Nameless);
        }
        if self.is_the_show(mark) {
            return match (in_full, says_more) {
                (true, _) => Some(PartMatch::InFull),
                (_, false) => Some(PartMatch::Plain),
                // `Lupin III The Castle of Cagliostro` is another film.
                _ => mark.worded.then_some(PartMatch::SaysMore),
            };
        }
        let short = self
            .shows
            .iter()
            .any(|(name, _)| name.starts_with(&format!("{show} ")));
        (short && in_full).then_some(PartMatch::ShortShow)
    }

    /// The files that write the part in the show's name, the surest ones.
    fn files_that_write_it(&self) -> Option<Vec<usize>> {
        let matched: Vec<(usize, PartMatch)> = self
            .files
            .iter()
            .filter_map(|file| {
                let best = file
                    .marks
                    .iter()
                    .filter_map(|mark| self.matched(mark))
                    .max();
                Some((file.idx, best?))
            })
            .collect();
        let best = matched.iter().map(|(_, how)| *how).max()?;
        self.picked(
            matched
                .iter()
                .filter(|(_, how)| *how == best)
                .map(|(idx, _)| *idx),
        )
    }

    /// The files numbered right after the target's own show. Not another
    /// show's (`Tsukimonogatari 02`), and not a season's, which counts
    /// further than films do.
    fn files_numbered_after_the_show(&self) -> Option<Vec<usize>> {
        const MOST_PARTS: usize = 10;
        let of_the_show: Vec<&PartFile> = self
            .files
            .iter()
            .filter(|file| {
                self.shows
                    .iter()
                    .any(|(name, counted)| *counted && *name == file.show)
            })
            .collect();
        if of_the_show.iter().filter(|file| !file.extra).count() > MOST_PARTS {
            return None;
        }
        self.picked(
            of_the_show
                .iter()
                .filter(|file| file.numbered)
                .map(|file| file.idx),
        )
    }

    fn files_with_the_number(&self) -> Option<Vec<usize>> {
        let ids = media_files_where(self.filenames, |name| {
            release_title::parse(base_name(name))
                .release_episodes()
                .contains(&self.part)
        });
        picked(ids.clone(), self.filenames, self.detail)
            .or_else(|| film_among_the_extras(&ids, self.filenames, self.detail))
    }

    fn picked(&self, ids: impl Iterator<Item = usize>) -> Option<Vec<usize>> {
        picked(ids.collect(), self.filenames, self.detail)
    }
}

impl PartFile {
    fn read(idx: usize, path: &str, part: i32) -> Self {
        let mut show = show_named_by_file(path);
        // The import's reading of a file name, which takes the bare number
        // in `Kizumonogatari 02 [BD]`, and the one a release title leaves to
        // the series' name.
        let numbered = release_title::parse(base_name(path)).ambiguous_number == Some(part)
            || media::parse_file_path(path)
                .is_some_and(|span| !span.special && span.episodes().contains(&part));
        // `Crown Handler Chapter 1 [BD]`, whose number was read as the
        // episode's.
        if numbered && ends_in_part_word(&normalize_subtitle(&show)) {
            show = format!("{show} {part}");
        }
        Self {
            idx,
            marks: part_marks(&show, part),
            show: normalize_subtitle(&show),
            numbered,
            extra: is_extra(path),
        }
    }
}

/// The show each of the target's titles names before its part
/// (`Kizumonogatari II: Nekketsu-hen`), and whether a bare number after it
/// counts the parts. A title that writes no part gives its text before the
/// bare number it ends in (`Girls und Panzer: Saishuushou 2`), else before
/// the last subtitle, unless the part is a bare numeral: `Lupin the 3rd`
/// beside `Lupin III` is the show's name.
fn shows_of_the_part(titles: &[&String; 2], part: i32) -> Vec<(String, bool)> {
    let marks: Vec<Vec<PartMark>> = titles.iter().map(|t| part_marks(t, part)).collect();
    let worded = marks.iter().flatten().any(|mark| mark.worded);
    let mut shows = Vec::new();
    for (title, marks) in titles.iter().zip(&marks) {
        for mark in marks {
            let of_a_film = mark.before.ends_with("movie") || mark.before.ends_with("film");
            shows.push((show_before_mark(&mark.before), !of_a_film));
        }
        if marks.is_empty() && worded {
            let whole = normalize_subtitle(title);
            if let Some(show) = whole.strip_suffix(&format!(" {part}")) {
                shows.push((show.to_string(), true));
                continue;
            }
            let last = split_subtitles(title)
                .rsplit_once('|')
                .map(|(rest, _)| rest.to_string());
            let rest = normalize_subtitle(last.as_deref().unwrap_or(title));
            shows.push((show_before_mark(&rest), false));
        }
    }
    shows.retain(|(name, _)| !name.is_empty());
    shows
}

/// The indices of the videos `belongs` takes.
fn media_files_where(filenames: &[String], belongs: impl Fn(&str) -> bool) -> Vec<usize> {
    filenames
        .iter()
        .enumerate()
        .filter(|(_, name)| is_media_filename(name) && belongs(name))
        .map(|(idx, _)| idx)
        .collect()
}

fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Whether a pack's file is a creditless opening, a preview or the like.
fn is_extra(path: &str) -> bool {
    media::path_names_extras(path) || release_title::parse(base_name(path)).extra
}

/// `matches` as a pick: `None` when they are none or all of the pack's
/// videos, only extras, or past the target's episode count.
fn picked(matches: Vec<usize>, filenames: &[String], detail: &AnimeDetail) -> Option<Vec<usize>> {
    let videos = filenames
        .iter()
        .filter(|name| is_media_filename(name))
        .count();
    (matches.iter().any(|&i| !is_extra(&filenames[i]))
        && matches.len() < videos
        && within_expected_episode_count(matches.len(), detail))
    .then_some(matches)
}

/// `matches` for a one-episode entry whose film the pack keeps in an extras
/// folder (`Extras/Kara no Kyoukai - 08`): all of them are extras by their
/// folder, and some not by name. Not when one video is left outside such
/// folders: that is the film, and these its extras.
fn film_among_the_extras(
    matches: &[usize],
    filenames: &[String],
    detail: &AnimeDetail,
) -> Option<Vec<usize>> {
    let videos = media_files_where(filenames, |_| true);
    let outside = videos.iter().filter(|&&i| !is_extra(&filenames[i])).count();
    if detail.effective_episode_count() != 1
        || outside == 1
        || matches.len() == videos.len()
        || matches.iter().any(|&i| !is_extra(&filenames[i]))
    {
        return None;
    }
    let films: Vec<usize> = matches
        .iter()
        .copied()
        .filter(|&i| !release_title::parse(base_name(&filenames[i])).extra)
        .collect();
    (!films.is_empty() && within_expected_episode_count(films.len(), detail)).then_some(films)
}

/// A file name that opens with its episode number (`S01E01-Jobless
/// Reincarnation`, `02 - Present`): what follows is the episode's title.
static RE_OPENS_WITH_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:\[[^\]]*\]\s*)*(?:s\d{1,2}[\s._-]*)?(?:e|ep|episode)?[\s._]*\d{1,4}(?:v\d)?(?:[^a-z0-9]|$)")
        .unwrap()
});

/// What a pack's file says of its show: the name before its episode number,
/// never the episode's own title, which can be the show's subtitle again
/// (`S01E01-Jobless Reincarnation`).
fn show_named_by_file(path: &str) -> String {
    let base = base_name(path);
    if RE_OPENS_WITH_NUMBER.is_match(base) {
        return String::new();
    }
    release_title::parse(base).series_title.unwrap_or_default()
}

/// The part number of a one-film part past the first (`Kizumonogatari
/// Part 2`): its film is the file numbered so in a pack that numbers the
/// parts, and the earlier parts come before it.
pub fn film_part_number(detail: &AnimeDetail) -> Option<i32> {
    if detail.effective_episode_count() != 1 {
        return None;
    }
    extract_part_number(detail).filter(|part| *part > 1)
}

/// The files named by the target's subtitle: in the show's name or a folder,
/// or anywhere in the file name (`Monogatari - S09E02 - Kizumonogatari
/// Nekketsu-hen`). There it can be one episode's title (`S01E01-Jobless
/// Reincarnation`), so those files must be at least half the target's
/// episodes. They go before a folder that holds fewer: only the extras'
/// folder may name the show in full, with every episode beside it.
fn pick_by_subtitle_include(
    filenames: &[String],
    subtitle: &str,
    detail: &AnimeDetail,
) -> Option<Vec<usize>> {
    let needle = normalize_subtitle(subtitle);
    if needle.is_empty() {
        return None;
    }
    // `Crown Handler 1`: its number is not the start of a longer one, and a
    // file's reading takes it off the show's name.
    let ends_in_number = needle.ends_with(|c: char| c.is_ascii_digit());
    let holds = |text: &str| {
        let text = normalize_subtitle(text);
        if ends_in_number {
            format!("{text} ").contains(&format!("{needle} "))
        } else {
            text.contains(&needle)
        }
    };
    let own_name = |name: &str| holds(base_name(name));
    let of_the_show = media_files_where(filenames, |name| {
        let folders = name.rsplit_once(['/', '\\']).map_or("", |(dirs, _)| dirs);
        holds(folders) || holds(&show_named_by_file(name)) || (ends_in_number && own_name(name))
    });
    let anywhere = media_files_where(filenames, holds);
    let expected = usize::try_from(detail.effective_episode_count()).unwrap_or(0);
    let episodes_of = |ids: &[usize]| ids.iter().filter(|&&i| !is_extra(&filenames[i])).count();
    let covers = |ids: &[usize]| expected > 0 && episodes_of(ids) * 2 >= expected;
    if covers(&anywhere) && !covers(&of_the_show) {
        return picked(anywhere, filenames, detail);
    }
    // `None` when it names no episode.
    picked(of_the_show, filenames, detail).or_else(|| {
        film_among_the_extras(&media_files_where(filenames, own_name), filenames, detail)
    })
}

/// The film's name in a title that puts its show's after it: `Road to
/// Ninja: Naruto the Movie`. The show's part is in the titles of its other
/// films too (`The Last: Naruto the Movie`).
fn film_before_its_show(title: &str) -> Option<String> {
    let parts = split_subtitles(title);
    let (film, show) = parts.rsplit_once('|')?;
    let show = normalize_subtitle(show);
    show.strip_suffix(" the movie")
        .map(|_| normalize_subtitle(film))
}

/// The one file whose show's name ends in the film's own ([`film_before_its_show`]):
/// `Naruto Shippuden - Movie 6 - Road to Ninja`. Not an episode named after it
/// (`311 - Prologue of Road to Ninja`), also where its number is left in the
/// show's name, nor by one word (`Boruto`), which names the series as well.
fn pick_by_film_name(filenames: &[String], detail: &AnimeDetail) -> Option<Vec<usize>> {
    let film = [&detail.title_english, &detail.title_romaji]
        .into_iter()
        .find_map(|title| film_before_its_show(title))
        .filter(|film| film.contains(' '))?;
    let is_the_film = |name: &str| {
        let show = normalize_subtitle(&show_named_by_file(name));
        show.strip_suffix(&film).is_some_and(|before| {
            numbers_a_film(before) || !before.contains(|c: char| c.is_ascii_digit())
        }) && release_title::parse(base_name(name)).episodes.is_none()
    };
    let named = media_files_where(filenames, |name| !is_extra(name) && is_the_film(name));
    picked(named, filenames, detail).filter(|files| files.len() == 1)
}

/// [`within_episode_slack`] against the target's effective episode count
/// (0, so no cap, for a show not yet airing).
fn within_expected_episode_count(matches_len: usize, detail: &AnimeDetail) -> bool {
    within_episode_slack(matches_len, detail.effective_episode_count())
}

/// Whether `matches_len` files fit an entry of `expected` episodes: at
/// most `ceil(expected * 1.5) + 2` (bonus files, split episodes). An
/// unknown count (`<= 0`) passes, so an airing show has no cap.
pub(super) fn within_episode_slack(matches_len: usize, expected: i32) -> bool {
    if expected <= 0 {
        return true;
    }
    let slack = (expected as f32 * 1.5).ceil() as usize + 2;
    matches_len <= slack
}

/// The target's season subtitle: its title's last part after `: ` or
/// ` - `.
/// * "JoJo no Kimyou na Bouken: Stardust Crusaders" → `Some("Stardust Crusaders")`
/// * "Fate/stay night: Unlimited Blade Works" → `Some("Unlimited Blade Works")`
/// * "Fullmetal Alchemist: Brotherhood" → `None` (single-token subtitle)
/// * "JoJo's Bizarre Adventure" → `None` (no delimiter)
/// * "Monogatari Series: Second Season" → `None` (generic ordinal)
/// * "Road to Ninja: Naruto the Movie" → the whole title
///   ([`film_before_its_show`])
///
/// English title first, then romaji. One-word subtitles match too much.
/// Ordinal ones (`is_generic_season_subtitle`) match nothing.
pub fn extract_season_subtitle(detail: &AnimeDetail) -> Option<String> {
    let titles = [detail.title_english.as_str(), detail.title_romaji.as_str()];
    for title in titles.iter().filter(|t| !t.is_empty()) {
        if let Some(sub) = trailing_subtitle_of(title) {
            return Some(sub);
        }
    }
    None
}

/// `title` with every subtitle delimiter written `|`.
fn split_subtitles(title: &str) -> String {
    // A colon needs a space after it, so "Re:Zero" stays whole.
    title
        .replace(['–', '—'], "|")
        .replace(": ", "|")
        .replace('：', "|")
        .replace(" - ", "|")
}

pub(super) fn trailing_subtitle_of(title: &str) -> Option<String> {
    if film_before_its_show(title).is_some() {
        return Some(title.trim().to_string());
    }
    let normalized = split_subtitles(title);
    // The last segment: "A: B: C" gives "C".
    let last = normalized.rsplit('|').next()?.trim();
    if last.is_empty() || last.eq_ignore_ascii_case(title.trim()) {
        return None;
    }
    // Two words at least: "Brotherhood" alone matches too much.
    if last.split_whitespace().count() < 2 {
        return None;
    }
    let lower = last.to_ascii_lowercase();
    if is_generic_season_subtitle(&lower) {
        return None;
    }
    Some(last.to_string())
}

/// Pure ordinal season markers ("Second Season", "2nd Season", "Part 3").
/// File names carry "S02" instead, so matching on them finds nothing.
fn is_generic_season_subtitle(lower: &str) -> bool {
    matches!(
        lower,
        "first season"
            | "second season"
            | "third season"
            | "fourth season"
            | "fifth season"
            | "sixth season"
            | "seventh season"
            | "eighth season"
            | "ninth season"
            | "tenth season"
            | "1st season"
            | "2nd season"
            | "3rd season"
            | "4th season"
            | "5th season"
            | "6th season"
            | "7th season"
            | "8th season"
            | "9th season"
            | "10th season"
    ) || lower.starts_with("part ")
        || lower.starts_with("chapter ")
}

/// Whether [`pick_wanted_file_indices`] has anything to narrow by (a part
/// number or the target's own subtitle), so callers skip the costly
/// metadata wait when it can't.
pub fn has_selective_discriminator(detail: &AnimeDetail) -> bool {
    extract_part_number(detail).is_some() || extract_season_subtitle(detail).is_some()
}

/// Lowercase ASCII alphanumerics with every other run collapsed to one
/// space, so "JoJo's" and "JoJos", "Stardust-Crusaders" and "Stardust
/// Crusaders" compare equal.
pub(super) fn normalize_subtitle(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

/// Whether a file name is a video, so NFOs and subtitles never count
/// toward a pack's selection.
pub(crate) fn is_media_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.rsplit('.').next(),
        Some("mkv")
            | Some("mp4")
            | Some("avi")
            | Some("m2ts")
            | Some("ts")
            | Some("mov")
            | Some("wmv")
    )
}

/// Whether a release title names a subtitle file or an archive (`...
/// 01-02.ass`, `.zip`). The title parser cuts a subtitle extension before
/// reading, so the `.ass` would read as the pack of episodes 1-2. Only
/// extensions no release name ends in are listed: a dotted scene name can
/// end in `.Sub`.
pub(crate) fn names_a_non_video_file(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    matches!(
        lower.rsplit_once('.').map(|(_, ext)| ext),
        Some("ass" | "ssa" | "srt" | "vtt" | "zip" | "7z" | "rar")
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_subtitle_file_or_an_archive_is_no_video() {
        for title in [
            "[Group] Nekomonogatari (Black) 01-02.ass",
            "[Group] Show - 05 [1080p].SRT",
            "[Group] Show (01-12) fonts.zip",
            "Show.S01.Subtitles.7z",
        ] {
            assert!(names_a_non_video_file(title), "{title}");
        }
        for title in [
            "[Group] Show - 05 [1080p].mkv",
            "[Group] Show (01-12) [BD 1080p]",
            "Show.S01.1080p.WEB.H264.Multi.Sub",
            "[Group] Show Vol.2",
        ] {
            assert!(!names_a_non_video_file(title), "{title}");
        }
    }

    use super::*;
    use crate::services::anilist::AnimeDetail;

    fn detail_with_titles(english: &str, romaji: &str) -> AnimeDetail {
        AnimeDetail {
            is_adult: false,
            id: 1,
            id_mal: None,
            title_romaji: romaji.to_string(),
            title_english: english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "MOVIE".to_string(),
            status: String::new(),
            status_display: String::new(),
            episodes: Some(1),
            duration: None,
            season: String::new(),
            season_year: None,
            end_year: None,
            description: String::new(),
            genres: Vec::new(),
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: Vec::new(),
            streaming_episodes: Vec::new(),
            relations: Vec::new(),
        }
    }

    #[test]
    fn extract_part_number_parses_roman_ii() {
        let d = detail_with_titles(
            "Kizumonogatari II: Nekketsu-hen",
            "Kizumonogatari II: Nekketsu-hen",
        );
        assert_eq!(extract_part_number(&d), Some(2));
    }

    #[test]
    fn extract_part_number_parses_roman_iii() {
        let d = detail_with_titles(
            "Kizumonogatari III: Reiketsu-hen",
            "Kizumonogatari III: Reiketsu-hen",
        );
        assert_eq!(extract_part_number(&d), Some(3));
    }

    #[test]
    fn extract_part_number_parses_explicit_part_n() {
        let d = detail_with_titles("Some Show Part 2", "Some Show Part 2");
        assert_eq!(extract_part_number(&d), Some(2));
    }

    #[test]
    fn extract_part_number_returns_none_for_single_entry() {
        // A standalone film with no part marker at all.
        let d = detail_with_titles("A Silent Voice", "Koe no Katachi");
        assert_eq!(extract_part_number(&d), None);
    }

    #[test]
    fn extract_part_number_drops_bare_roman_i_on_kizu_first_entry() {
        // Bare single-letter numerals are excluded (see `RE_ROMAN_PART`).
        let d = detail_with_titles(
            "Kizumonogatari I: Tekketsu-hen",
            "Kizumonogatari I: Tekketsu-hen",
        );
        assert_eq!(extract_part_number(&d), None);
    }

    #[test]
    fn extract_part_number_rejects_bare_roman_on_english_pronoun() {
        let d = detail_with_titles("I Want to Eat Your Pancreas", "Kimi no Suizou wo Tabetai");
        assert_eq!(extract_part_number(&d), None);
    }

    #[test]
    fn pick_wanted_file_indices_narrows_smol_monogatari_pack() {
        // A Monogatari pack: the title's numeral picks S09E02.
        let files = vec![
            "[Group] Monogatari - S09E01 - Kizumonogatari Tekketsu-hen.mkv".to_string(),
            "[Group] Monogatari - S09E02 - Kizumonogatari Nekketsu-hen.mkv".to_string(),
            "[Group] Monogatari - S09E03 - Kizumonogatari Reiketsu-hen.mkv".to_string(),
        ];
        let d = detail_with_titles("Kizumonogatari II: Nekketsu-hen", "Kizumonogatari II");
        let picked = pick_wanted_file_indices(&files, &d).expect("should narrow");
        assert_eq!(picked, vec![1]);
    }

    #[test]
    fn a_film_part_number_is_a_one_episode_entrys_past_the_first() {
        let d = detail_with_titles("Show Title Part 2: Second", "Show Title Part 2");
        assert_eq!(film_part_number(&d), Some(2));
        let mut series = d.clone();
        series.episodes = Some(3);
        assert_eq!(film_part_number(&series), None);
        let first = detail_with_titles("Show Title Part 1: First", "Show Title Part 1");
        assert_eq!(film_part_number(&first), None);
    }

    /// The second episode of each season is no film's second part. One
    /// season's can be: TVDB numbers the films of a trilogy in one.
    #[test]
    fn pick_wanted_file_indices_takes_no_seasons_episodes_for_a_film_part() {
        let film = detail_with_titles("Show Title Movie 2", "Show Title Movie 2");
        let mut files: Vec<String> = Vec::new();
        for season in [1, 2] {
            files.extend((1..=3).map(|n| format!("[Group] Show Title - S{season:02}E{n:02}.mkv")));
        }
        files.push("[Group] Show Title Second Film.mkv".to_string());
        assert_eq!(pick_wanted_file_indices(&files, &film), None);
        let in_folders: Vec<String> = files
            .iter()
            .map(|name| match name.split_once(" - S0") {
                Some((show, rest)) => format!("Season {}/{show} - {}", &rest[..1], &rest[2..]),
                None => name.clone(),
            })
            .collect();
        assert_eq!(in_folders[1], "Season 1/[Group] Show Title - 02.mkv");
        assert_eq!(pick_wanted_file_indices(&in_folders, &film), None);
        let trilogy = files[3..].to_vec();
        assert_eq!(pick_wanted_file_indices(&trilogy, &film), Some(vec![1]));
    }

    #[test]
    fn pick_wanted_file_indices_returns_none_when_target_has_no_part() {
        let files = vec!["[Group] Some Film (BD 1080p).mkv".to_string()];
        let d = detail_with_titles("A Silent Voice", "Koe no Katachi");
        assert_eq!(pick_wanted_file_indices(&files, &d), None);
    }

    #[test]
    fn pick_wanted_file_indices_returns_none_when_no_match() {
        // No E02 file: keep everything.
        let files = vec![
            "[Group] Show - 01.mkv".to_string(),
            "[Group] Show - 03.mkv".to_string(),
        ];
        let d = detail_with_titles("Show II", "Show II");
        assert_eq!(pick_wanted_file_indices(&files, &d), None);
    }

    #[test]
    fn pick_wanted_file_indices_ignores_non_media_files() {
        let files = vec![
            "[Group] Pack - 01.mkv".to_string(),
            "[Group] Pack - 02.mkv".to_string(),
            "[Group] Pack - 02.nfo".to_string(),
            "[Group] Pack - 02.txt".to_string(),
        ];
        let d = detail_with_titles("Show II", "Show II");
        let picked = pick_wanted_file_indices(&files, &d).expect("should narrow");
        // The .nfo and .txt holding "02" don't count.
        assert_eq!(picked, vec![1]);
    }

    #[test]
    fn pick_wanted_file_indices_returns_none_when_every_media_file_matches() {
        // A film with its sample: nothing to narrow.
        let files = vec![
            "[Group] Show II (BD 1080p).mkv".to_string(),
            "[Group] Show II (BD 1080p) - sample.mkv".to_string(),
        ];
        let d = detail_with_titles("Show II", "Show II");
        assert_eq!(pick_wanted_file_indices(&files, &d), None);
    }

    // ── extract_season_subtitle / subtitle narrowing ────────────────

    #[test]
    fn extract_season_subtitle_pulls_named_season() {
        let d = detail_with_titles(
            "JoJo's Bizarre Adventure: Stardust Crusaders",
            "JoJo no Kimyou na Bouken: Stardust Crusaders",
        );
        assert_eq!(
            extract_season_subtitle(&d).as_deref(),
            Some("Stardust Crusaders")
        );
    }

    #[test]
    fn extract_season_subtitle_pulls_from_dash_delimited_title() {
        let d = detail_with_titles("Fate/stay night - Unlimited Blade Works", "");
        assert_eq!(
            extract_season_subtitle(&d).as_deref(),
            Some("Unlimited Blade Works")
        );
    }

    #[test]
    fn extract_season_subtitle_rejects_single_token_suffix() {
        let d = detail_with_titles("Fullmetal Alchemist: Brotherhood", "");
        assert_eq!(extract_season_subtitle(&d), None);
    }

    #[test]
    fn extract_season_subtitle_rejects_generic_ordinal_season() {
        let d = detail_with_titles("Monogatari Series: Second Season", "");
        assert_eq!(extract_season_subtitle(&d), None);
    }

    #[test]
    fn extract_season_subtitle_returns_none_without_delimiter() {
        let d = detail_with_titles("JoJo's Bizarre Adventure", "JoJo no Kimyou na Bouken");
        assert_eq!(extract_season_subtitle(&d), None);
    }

    #[test]
    fn extract_season_subtitle_preserves_re_zero_style_colon() {
        // A colon with no space after it splits nothing.
        let d = detail_with_titles("Re:Zero kara Hajimeru Isekai Seikatsu", "");
        assert_eq!(extract_season_subtitle(&d), None);
    }

    #[test]
    fn pick_wanted_file_indices_narrows_by_subtitle_positive_match() {
        let files = vec![
            "[Group] JoJo's Bizarre Adventure - 01.mkv".to_string(),
            "[Group] JoJo's Bizarre Adventure - 26.mkv".to_string(),
            "[Group] JoJo's Bizarre Adventure - Stardust Crusaders - 01.mkv".to_string(),
            "[Group] JoJo's Bizarre Adventure - Stardust Crusaders - 48.mkv".to_string(),
            "[Group] JoJo's Bizarre Adventure - Diamond is Unbreakable - 01.mkv".to_string(),
            "[Group] JoJo's Bizarre Adventure - Golden Wind - 01.mkv".to_string(),
        ];
        let mut d = detail_with_titles(
            "JoJo's Bizarre Adventure: Stardust Crusaders",
            "JoJo no Kimyou na Bouken: Stardust Crusaders",
        );
        // 48 episodes: the cap (74) passes.
        d.episodes = Some(48);
        let picked = pick_wanted_file_indices(&files, &d).expect("should narrow");
        assert_eq!(picked, vec![2, 3]);
    }

    #[test]
    fn pick_wanted_file_indices_returns_none_for_subtitleless_franchise_root() {
        // Left to pack sibling detection.
        let files = vec![
            "[Group] JoJo's Bizarre Adventure - 01.mkv".to_string(),
            "[Group] JoJo's Bizarre Adventure - Stardust Crusaders - 01.mkv".to_string(),
        ];
        let d = detail_with_titles("JoJo's Bizarre Adventure", "JoJo no Kimyou na Bouken");
        assert_eq!(pick_wanted_file_indices(&files, &d), None);
    }

    #[test]
    fn pick_wanted_file_indices_skips_part_narrowing_on_multi_episode_season() {
        // Mob Psycho 100 III's numeral must not narrow its own 12-episode
        // batch to the "- 03" file.
        let files: Vec<String> = (1..=12)
            .map(|i| format!("[SeaDex] Mob Psycho 100 III - {:02}.mkv", i))
            .collect();
        let mut d = detail_with_titles("Mob Psycho 100 III", "Mob Psycho 100 III");
        d.episodes = Some(12);
        assert_eq!(
            pick_wanted_file_indices(&files, &d),
            None,
            "multi-episode season with Roman-numeral title must not be part-narrowed",
        );
    }

    #[test]
    fn pick_wanted_file_indices_still_narrows_trilogy_part() {
        // One episode per part: still narrowed.
        let files = vec![
            "[Group] Monogatari - S09E01 - Kizumonogatari Tekketsu-hen.mkv".to_string(),
            "[Group] Monogatari - S09E02 - Kizumonogatari Nekketsu-hen.mkv".to_string(),
            "[Group] Monogatari - S09E03 - Kizumonogatari Reiketsu-hen.mkv".to_string(),
        ];
        let mut d = detail_with_titles("Kizumonogatari II: Nekketsu-hen", "Kizumonogatari II");
        d.episodes = Some(1);
        assert_eq!(pick_wanted_file_indices(&files, &d), Some(vec![1]));
    }

    #[test]
    fn pick_wanted_file_indices_rejects_overshoot_via_episode_cap() {
        // 50 matches for a 12-episode target: past the cap.
        let files: Vec<String> = (1..=50)
            .map(|i| format!("[Group] Show - Alpha Beta Ep{:02}.mkv", i))
            .collect();
        let mut d = detail_with_titles("Show: Alpha Beta", "");
        d.episodes = Some(12);
        assert_eq!(pick_wanted_file_indices(&files, &d), None);
    }

    fn kizu_part_two() -> AnimeDetail {
        detail_with_titles(
            "Kizumonogatari Part 2: Nekketsu",
            "Kizumonogatari II: Nekketsu-hen",
        )
    }

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_part_is_picked_by_a_number_right_after_the_name() {
        // nyaa.si 1696502 and the file names of 1141748: no dash before the
        // film's number.
        let nav1ko = strings(&[
            "[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]/Kizumonogatari.2016.2017.1080p.BluRay.AV1.Opus.5.1-nav1ko.nfo",
            "[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]/[nav1ko] Kizumonogatari 01 [BD 1080p AV1 10-bit OPUS] [96CA9272].mkv",
            "[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]/[nav1ko] Kizumonogatari 02 [BD 1080p AV1 10-bit OPUS] [B452022D].mkv",
            "[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]/[nav1ko] Kizumonogatari 03 [BD 1080p AV1 10-bit OPUS] [FC61030C].mkv",
        ]);
        assert_eq!(
            pick_wanted_file_indices(&nav1ko, &kizu_part_two()),
            Some(vec![2])
        );
        let kawaiika = strings(&[
            "[Kawaiika-Raws] Kizumonogatari 01 [BDRip 1920x816 HEVC FLAC].mkv",
            "[Kawaiika-Raws] Kizumonogatari 02 [BDRip 1920x816 HEVC FLAC].mkv",
            "[Kawaiika-Raws] Kizumonogatari 03 [BDRip 1920x816 HEVC FLAC].mkv",
        ]);
        assert_eq!(
            pick_wanted_file_indices(&kawaiika, &kizu_part_two()),
            Some(vec![1])
        );
    }

    #[test]
    fn a_part_is_picked_by_the_numeral_its_file_writes() {
        let films = strings(&[
            "[Group] Kizumonogatari I - Tekketsu-hen v2 (1080).mkv",
            "[Group] Kizumonogatari II - Nekketsu-hen v2 (1080).mkv",
            "[Group] Kizumonogatari III - Reiketsu-hen v2 (1080).mkv",
        ]);
        assert_eq!(
            pick_wanted_file_indices(&films, &kizu_part_two()),
            Some(vec![1])
        );
        // An episode titled "Part 2" is not the film.
        let mut detail = kizu_part_two();
        detail.title_english = "Kizumonogatari Part 2".to_string();
        detail.title_romaji = detail.title_english.clone();
        let episodes = strings(&[
            "[Group] Bakemonogatari - 09 - Nadeko Snake, Part 1.mkv",
            "[Group] Bakemonogatari - 10 - Nadeko Snake, Part 2.mkv",
            "[Group] Bakemonogatari - 11 - Tsubasa Cat, Part 1.mkv",
        ]);
        assert_eq!(pick_wanted_file_indices(&episodes, &detail), None);
    }

    #[test]
    fn a_franchise_pack_gives_a_part_only_its_own_shows_file() {
        let pack = strings(&[
            "Bakemonogatari/[Group] Bakemonogatari 01.mkv",
            "Bakemonogatari/[Group] Bakemonogatari 02.mkv",
            "Nisemonogatari/[Group] Nisemonogatari - 02.mkv",
            "Kizumonogatari/[Group] Kizumonogatari 01.mkv",
            "Kizumonogatari/[Group] Kizumonogatari 02.mkv",
        ]);
        assert_eq!(
            pick_wanted_file_indices(&pack, &kizu_part_two()),
            Some(vec![4])
        );
        let by_numeral = strings(&[
            "Nisemonogatari/[Group] Nisemonogatari 02.mkv",
            "Nisemonogatari/[Group] Nisemonogatari - 02.mkv",
            "Kizumonogatari/[Group] Kizumonogatari I - Tekketsu-hen.mkv",
            "Kizumonogatari/[Group] Kizumonogatari II - Nekketsu-hen.mkv",
        ]);
        assert_eq!(
            pick_wanted_file_indices(&by_numeral, &kizu_part_two()),
            Some(vec![3])
        );
        // AnimeTosho 116084, another show's four episodes.
        let another_show: Vec<String> = (1..=4)
            .map(|n| format!("[Coalgirls]_Tsukimonogatari_{n:02}_(1920x1080_Blu-ray_FLAC).mkv"))
            .collect();
        assert_eq!(
            pick_wanted_file_indices(&another_show, &kizu_part_two()),
            None
        );
    }

    /// Files that write less of the show's name than its titles do, or
    /// part of the other title.
    #[test]
    fn a_part_is_picked_under_a_shorter_name_of_its_show() {
        let numbered = |name: &str| {
            [1, 2, 3]
                .map(|n| name.replace("{}", &n.to_string()))
                .to_vec()
        };
        for (english, romaji, files) in [
            (
                "Sergeant Keroro: The Super Duper Movie 2",
                "Keroro Gunsou Movie 2: Shinkai no Princess de Arimasu!",
                numbered("Keroro Super Duper Movie {} [1080p] [NETFLIX].mkv"),
            ),
            (
                "Berserk: The Golden Age Arc II - The Battle for Doldrey",
                "Berserk: Ougon Jidai-hen II - Doldrey Kouryaku",
                strings(&[
                    "Berserk Golden Age Arc I (2012) BD 1080p.mkv",
                    "Berserk Golden Age Arc II (2013) BD 1080p.mkv",
                    "Berserk Golden Age Arc III (2013) BD 1080p.mkv",
                ]),
            ),
            (
                "Girls und Panzer das Finale - Part 2",
                "Girls und Panzer: Saishuushou 2",
                numbered(
                    "[Group] Girls & Panzer: Saishuushou Part {} (BD 1920x1080 x264 FLAC).mkv",
                ),
            ),
            (
                "Reconguista in G the Movie II Bellri\u{2019}s Fierce Charge",
                "Gundam: G no Reconguista II - Bellri Gekishin",
                numbered("[Group] Gundam Reconguista in G Movie 0{} (BDRip 1080p HEVC EAC3).mkv"),
            ),
        ] {
            assert_eq!(
                pick_wanted_file_indices(&files, &detail_with_titles(english, romaji)),
                Some(vec![1]),
                "{english}"
            );
        }
    }

    /// `Mobile Suit Gundam II` is not `Zeta Gundam II`, though the longer
    /// title has all of its words.
    #[test]
    fn another_shows_part_is_not_picked_under_a_shorter_name() {
        let detail = detail_with_titles(
            "Mobile Suit Zeta Gundam: A New Translation II - Lovers",
            "Kidou Senshi Z Gundam II: Koibito-tachi",
        );
        let films = strings(&[
            "[EG]Mobile_Suit_Gundam_Movie_I_BD(Triple-Audio)[0E19323C].mkv",
            "[EG]Mobile_Suit_Gundam_Movie_II_BD(Triple-Audio)[B9F6FD65].mkv",
            "[EG]Mobile_Suit_Gundam_Movie_III_BD(Triple-Audio)[47A4AA14].mkv",
        ]);
        assert_eq!(pick_wanted_file_indices(&films, &detail), None);
    }

    #[test]
    fn a_title_gives_its_films_number_and_the_show_before_it() {
        for (title, numbered) in [
            (
                "Kizumonogatari II: Nekketsu-hen",
                Some(("kizumonogatari", 2)),
            ),
            ("Broken Blade 2", Some(("broken blade", 2))),
            (
                "Crayon Shin-chan Movie 24: Bakusui! Yumemi World Dai Totsugeki",
                Some(("crayon shin chan", 24)),
            ),
            ("Show Title 24", None),
            (
                "Code Geass: Boukoku no Akito 2 - Hikisakareshi Yokuryuu",
                Some(("code geass boukoku no akito", 2)),
            ),
            (
                "Fate/stay night [Heaven's Feel] II. lost butterfly",
                Some(("fate stay night heavens feel", 2)),
            ),
            ("Made in Abyss: Tabidachi no Yoake", None),
            ("Show Title 1000", None),
        ] {
            let read = numbered_show(title);
            let read = read.as_ref().map(|(show, number)| (show.as_str(), *number));
            assert_eq!(read, numbered, "{title}");
        }
    }

    #[test]
    fn a_part_of_two_episodes_is_not_narrowed_to_the_one_with_its_number() {
        let mut detail = detail_with_titles("Show Title II", "Show Title II");
        detail.format = "OVA".to_string();
        detail.episodes = Some(2);
        let own_pack = strings(&[
            "[Group] Show Title II - 01.mkv",
            "[Group] Show Title II - 02.mkv",
            "[Group] Show Title II - NCOP.mkv",
        ]);
        assert_eq!(pick_wanted_file_indices(&own_pack, &detail), None);
        let both_parts = strings(&[
            "[Group] Show Title - 01.mkv",
            "[Group] Show Title - 02.mkv",
            "[Group] Show Title II - 01.mkv",
            "[Group] Show Title II - 02.mkv",
        ]);
        assert_eq!(
            pick_wanted_file_indices(&both_parts, &detail),
            Some(vec![2, 3])
        );
    }

    fn mushoku_tensei() -> AnimeDetail {
        let mut detail = detail_with_titles(
            "Mushoku Tensei: Jobless Reincarnation",
            "Mushoku Tensei: Isekai Ittara Honki Dasu",
        );
        detail.format = "TV".to_string();
        detail.episodes = Some(11);
        detail
    }

    #[test]
    fn an_episode_titled_like_the_show_does_not_narrow_its_season() {
        // nyaa.si 1401946 and 1506095: the first episode's title is the
        // English title's subtitle, and no folder holds it.
        let part = "Mushoku Tensei S01 1080p Dual Audio BDRip 10 bits DD x265-EMBER";
        let mut files = strings(&[
            &format!("{part}/S01E01-Jobless Reincarnation [FB9C6DD2].mkv"),
            &format!("{part}/S01E02-Teacher [126EC97F].mkv"),
        ]);
        files.extend((3..=11).map(|n| format!("{part}/S01E{n:02}.mkv")));
        assert_eq!(pick_wanted_file_indices(&files, &mushoku_tensei()), None);

        let season = "Mushoku Tensei S01+SP 1080p Dual Audio BDRip 10 bits DDP x265-EMBER/Mushoku Tensei S01P01";
        let files = strings(&[
            &format!("{season}/S01E01-Jobless Reincarnation V2 [911C3607].mkv"),
            &format!("{season}/S01E02-Teacher V2 [8B00D1CB].mkv"),
        ]);
        assert_eq!(pick_wanted_file_indices(&files, &mushoku_tensei()), None);

        // The same title after the show's name and the number.
        let files: Vec<String> = ["Jobless Reincarnation", "Master", "A Friend"]
            .iter()
            .enumerate()
            .map(|(i, title)| format!("Mushoku Tensei (2021) - S01E{:02}v2 - {title}.mkv", i + 1))
            .collect();
        assert_eq!(pick_wanted_file_indices(&files, &mushoku_tensei()), None);
    }

    #[test]
    fn a_subtitle_in_a_folder_or_after_the_number_still_narrows() {
        let mut detail = detail_with_titles(
            "JoJo's Bizarre Adventure: Stardust Crusaders",
            "JoJo no Kimyou na Bouken: Stardust Crusaders",
        );
        detail.episodes = Some(2);
        // The folders of AnimeTosho 692721, S02's named as S01's is there.
        let folders = strings(&[
            "S01 - Phantom Blood & Battle Tendency/[Sergio00166]  Jojo's Bizarre Adventure  S01E01  (BD 1080p AV1 OPUS) [Dual Audio] [Multi Subs].mkv",
            "S01 - Phantom Blood & Battle Tendency/[Sergio00166]  Jojo's Bizarre Adventure  S01E02  (BD 1080p AV1 OPUS) [Dual Audio] [Multi Subs].mkv",
            "S02 - Stardust Crusaders/[Sergio00166]  Jojo's Bizarre Adventure  S02E01  (BD 1080p AV1 OPUS) [Dual Audio] [Multi Subs].mkv",
            "S02 - Stardust Crusaders/[Sergio00166]  Jojo's Bizarre Adventure  S02E02  (BD 1080p AV1 OPUS) [Dual Audio] [Multi Subs].mkv",
        ]);
        assert_eq!(
            pick_wanted_file_indices(&folders, &detail),
            Some(vec![2, 3])
        );
        let after = strings(&[
            "[Group] JoJo - S01E01 - Phantom Blood.mkv",
            "[Group] JoJo - S02E01 - Stardust Crusaders - One.mkv",
            "[Group] JoJo - S02E02 - Stardust Crusaders - Two.mkv",
        ]);
        assert_eq!(pick_wanted_file_indices(&after, &detail), Some(vec![1, 2]));
    }

    #[test]
    fn an_extra_named_in_full_does_not_narrow_the_pack_to_itself() {
        let files = strings(&[
            "[Group] Mushoku Tensei - S01E01.mkv",
            "[Group] Mushoku Tensei - S01E02.mkv",
            "[Group] Mushoku Tensei - Jobless Reincarnation - NCOP.mkv",
        ]);
        assert_eq!(pick_wanted_file_indices(&files, &mushoku_tensei()), None);
    }

    #[test]
    fn a_pack_whose_extras_folder_names_the_show_is_not_narrowed_to_it() {
        // AnimeTosho 241821: the episodes hold the subtitle after their
        // number, and no root folder has it.
        const EXTRAS: &str =
            "Shingu - Secret of the Stellar Wars  Extras (Re-Cap Ep 1-14  No Subs)";
        let mut files = strings(&[
            &format!("{EXTRAS}/Opening (no credits, no subs).mkv"),
            &format!("{EXTRAS}/Preview (Eng audio,  no subs).mkv"),
            &format!(
                "{EXTRAS}/Shingu - Secret of the Stellar Wars  Ep 14.5  (Re-Cap Ep 1-14  No Subs).mkv"
            ),
        ]);
        files.extend((1..=26).map(|n| {
            format!(
                "[Patjantess][V2] Gakuen Senki Muryou - {n:02} Shingu - Secret of the Stellar Wars.mkv"
            )
        }));
        let mut detail =
            detail_with_titles("Shingu: Secret of the Stellar Wars", "Gakuen Senki Muryou");
        detail.format = "TV".to_string();
        detail.episodes = Some(26);
        assert_eq!(pick_wanted_file_indices(&files, &detail), None);
        let in_a_root_folder: Vec<String> = files
            .iter()
            .map(|file| format!("[Patjantess] Gakuen Senki Muryou/{file}"))
            .collect();
        assert_eq!(pick_wanted_file_indices(&in_a_root_folder, &detail), None);
    }

    #[test]
    fn has_selective_discriminator_true_for_part_number_title() {
        let d = detail_with_titles("Kizumonogatari II: Nekketsu-hen", "");
        assert!(has_selective_discriminator(&d));
    }

    #[test]
    fn has_selective_discriminator_true_for_subtitle_title() {
        let d = detail_with_titles("JoJo's Bizarre Adventure: Stardust Crusaders", "");
        assert!(has_selective_discriminator(&d));
    }

    #[test]
    fn has_selective_discriminator_false_for_standalone_single() {
        let d = detail_with_titles("A Silent Voice", "Koe no Katachi");
        assert!(!has_selective_discriminator(&d));
    }

    #[test]
    fn has_selective_discriminator_false_for_franchise_root() {
        let d = detail_with_titles("JoJo's Bizarre Adventure", "JoJo no Kimyou na Bouken");
        assert!(!has_selective_discriminator(&d));
    }

    #[test]
    fn a_numeral_of_the_shows_own_name_is_no_part_number() {
        // nyaa.si 1311835.
        let files = strings(&[
            "Lupin III - Film 01 The Secret of Mamo (1978) BD 720p.x264.Tri-Audio.Ita.Eng.Jap [Rady].mkv",
            "Lupin III - Film 02 The Castle of Cagliostro (1979) BD 1080p.x265.Tri-Audio.Ita.Eng.Jap [Rady].mkv",
            "Lupin III - Film 03 The Legend of Gold Babylon (1985) BD 1080p.x265.Tri-Audio.Ita.Eng.Jap [Rady].mkv",
            "Lupin III - Film 04 Farewell to Nostradamus (1995) BD 1080p.x265.Tri-Audio.Ita.Eng.Jap [Rady].mkv",
            "Lupin III - Film 05 Dead or Alive (1996) BD 1080p.x265.Tri-Audio.Ita.Eng.Jap [Rady].mkv",
        ]);
        let mamo = detail_with_titles("Lupin III: The Secret of Mamo", "Lupin III: Lupin vs Clone");
        assert_eq!(pick_wanted_file_indices(&files, &mamo), Some(vec![0]));
        let cagliostro = detail_with_titles(
            "Lupin The 3rd: The Castle of Cagliostro",
            "Lupin III: Cagliostro no Shiro",
        );
        assert_eq!(pick_wanted_file_indices(&files, &cagliostro), Some(vec![1]));
        // As few films as one entry's files could be, and one not among them.
        let alive = detail_with_titles("Lupin III: Dead or Alive", "Lupin III: Dead or Alive");
        for few in [&files[..3], &files[..4]] {
            assert_eq!(pick_wanted_file_indices(few, &mamo), Some(vec![0]));
            assert_eq!(pick_wanted_file_indices(few, &alive), None);
        }

        // nyaa.si 1686965: the only file with the numeral is another film's.
        let ghibli = strings(&[
            "Laputa.Castle.in.the.Sky.1986.1080p.BDRip.Dual.Audio.x264-Rapta.mkv",
            "Lupin.III.The.Castle.of.Cagliostro.1979.1080p.BDRip.Dual.Audio.x264-Rapta.mkv",
            "My.Neighbor.Totoro.1988.1080p.BDRip.Dual.Audio.x264-Rapta.mkv",
        ]);
        assert_eq!(pick_wanted_file_indices(&ghibli, &mamo), None);
        assert_eq!(
            pick_wanted_file_indices(&ghibli, &cagliostro),
            Some(vec![1])
        );
    }

    #[test]
    fn a_tv_episode_is_not_the_film_with_its_number() {
        // nyaa.si 1838931.
        let files = strings(&[
            "PRINCESS PRINCIPAL TV & OVAS/Princess Principal  01.mkv",
            "PRINCESS PRINCIPAL TV & OVAS/Princess Principal  02.mkv",
            "PRINCESS PRINCIPAL TV & OVAS/Princess Principal  03.mkv",
            "PRINCESS PRINCIPAL TV & OVAS/Princess Principal-Crown Handler 1-Busy Easy Money OVA.mkv",
            "PRINCESS PRINCIPAL TV & OVAS/Princess Principal-Crown Handler 1.mkv",
            "PRINCESS PRINCIPAL TV & OVAS/Princess Principal-Crown Handler 2-Revealing Reviews OVA.mkv",
            "PRINCESS PRINCIPAL TV & OVAS/Princess Principal-Crown Handler 2.mkv",
        ]);
        let film = detail_with_titles(
            "Princess Principal: ~Crown Handler~ 1",
            "Princess Principal: Crown Handler - Chapter 1",
        );
        assert_eq!(pick_wanted_file_indices(&files, &film), Some(vec![3, 4]));

        // nyaa.si 1006633.
        let files = strings(&[
            "InuYasha Movies [Dual Audio BD 720p]/(Hi10)_InuYasha_Movie_-_02_The_Castle_Beyond_the_Looking_Glass_(BD_720p)_(Raizel)_(3A78DA41).mkv",
            "InuYasha Movies [Dual Audio BD 720p]/(Hi10)_InuYasha_Movie_-_03_Swords_of_an_Honorable_Ruler_(BD_720p)_(Raizel)_(C09731C8).mkv",
            "InuYasha [Dual Audio DVD 480p]/(Hi10)_InuYasha_-_002_(DVD_480p)_(a-S)_(F15BD6AB).mkv",
        ]);
        let film = detail_with_titles(
            "InuYasha the Movie 2: The Castle Beyond the Looking Glass",
            "Inuyasha: Kagami no Naka no Mugenjo",
        );
        assert_eq!(pick_wanted_file_indices(&files, &film), Some(vec![0]));

        // nyaa.si 1259676: the film's file has its subtitle and no number.
        let files = strings(&[
            "[bonkai77].Eden.of.the.East.Episode.01.[BD.1080p.Dual-Audio.x265.HEVC.10bit].mkv",
            "[bonkai77].Eden.of.the.East.Episode.02.[BD.1080p.Dual-Audio.x265.HEVC.10bit].mkv",
            "[bonkai77].Eden.of.the.East.Episode.03.[BD.1080p.Dual-Audio.x265.HEVC.10bit].mkv",
            "[bonkai77].Eden.of.the.East.Paradise.Lost.[BD.1080p.Dual-Audio.x265.HEVC.10bit].mkv",
            "[bonkai77].Eden.of.the.East.The.King.of.Eden.[BD.1080p.Dual-Audio.x265.HEVC.10bit].mkv",
        ]);
        let film = detail_with_titles(
            "Eden of the East the Movie II: Paradise Lost",
            "Higashi no Eden Movie II: Paradise Lost",
        );
        assert_eq!(pick_wanted_file_indices(&files, &film), Some(vec![3]));
    }

    #[test]
    fn a_film_named_before_its_show_is_not_another_film_of_the_show() {
        let road_to_ninja = detail_with_titles(
            "Road to Ninja: Naruto the Movie",
            "ROAD TO NINJA: NARUTO THE MOVIE",
        );
        let the_last =
            detail_with_titles("The Last: Naruto the Movie", "THE LAST: NARUTO THE MOVIE");
        let boruto = detail_with_titles("Boruto: Naruto the Movie", "BORUTO: NARUTO THE MOVIE");
        let picks = |files: &[String]| {
            [&road_to_ninja, &the_last, &boruto].map(|film| pick_wanted_file_indices(files, film))
        };
        // nyaa.si 1318329.
        let shen_long = strings(&[
            "43. Movies/[Shen Long] Naruto Shippuden - Movie 1 [BD-Remux].mkv",
            "43. Movies/[Shen Long] Naruto Shippuden - Movie 5 - Blood Prison [BD-Remux].mkv",
            "43. Movies/[Shen Long] Naruto Shippuden - Movie 6 - Road to Ninja [BD-Remux].mkv",
            "43. Movies/[Shen Long] Naruto Shippuden - Movie 6 - Road to Ninja [Poster].jpg",
            "43. Movies/[Shen Long] Naruto Shippuden - Movie 7 - The Last Naruto The Movie [BD-Remux].mkv",
        ]);
        assert_eq!(picks(&shen_long), [Some(vec![2]), Some(vec![4]), None]);

        // nyaa.si 1361463: a series with its films, and an episode named
        // after one.
        let mut shippuden = strings(&[
            "Season 14 (296-320)/Naruto Shippuden Episode 310 The Fallen Castle.mkv",
            "Season 14 (296-320)/Naruto Shippuden Episode 311 Prologue of Road to Ninja.mkv",
            "Movies/Boruto Naruto the Movie (2015) [1080p].mkv",
            "Movies/Naruto Shippuden the Movie Blood Prison (2011) [1080p].mkv",
            "Movies/Road to Ninja Naruto the Movie (2012) [1080p].mkv",
            "Movies/The Last Naruto the Movie (2014) [1080p].mkv",
        ]);
        assert_eq!(
            picks(&shippuden),
            [Some(vec![4]), Some(vec![5]), Some(vec![2])]
        );
        shippuden.truncate(2);
        assert_eq!(picks(&shippuden), [None, None, None]);
        for named_after_it in [
            "311 Prologue of Road to Ninja",
            "- Prologue of Road to Ninja - 311",
            "- Road to Ninja Special Interview",
        ] {
            shippuden[1] = format!("Naruto Shippuden {named_after_it}.mkv");
            assert_eq!(picks(&shippuden)[0], None, "{named_after_it}");
        }
    }

    #[test]
    fn a_seasons_bare_numbers_are_not_the_parts() {
        let season = |episodes: i32| -> Vec<String> {
            (1..=episodes)
                .map(|n| format!("[Group] Example Show {n:02} [BD 1080p].mkv"))
                .collect()
        };
        let film = detail_with_titles("Example Show Part 2", "Example Show II");
        assert_eq!(pick_wanted_file_indices(&season(12), &film), None);
        assert_eq!(pick_wanted_file_indices(&season(3), &film), Some(vec![1]));
    }

    #[test]
    fn a_film_goes_before_the_special_named_after_it() {
        // nyaa.si 2181641.
        let files = strings(&[
            "Extras (Specials)/[Anime-AV1] Princess Principal Crown Handler Chapter 1 - Busy Easy Money (BD 1080p AV1 OPUS).mkv",
            "Extras (Specials)/[Anime-AV1] Princess Principal Crown Handler Chapter 3 - Cost for Custom Cars (BD 1080p AV1 OPUS).mkv",
            "[Anime-AV1] Princess Principal - Crown Handler Chapter 1 (BD 1080p AV1 OPUS)[Dual Audio].mkv",
            "[Anime-AV1] Princess Principal - Crown Handler Chapter 3 (BD 1080p AV1 OPUS)[Dual Audio].mkv",
        ]);
        let pick = |english: &str, romaji: &str| {
            pick_wanted_file_indices(&files, &detail_with_titles(english, romaji))
        };
        assert_eq!(
            pick(
                "Princess Principal: ~Crown Handler~ 1",
                "Princess Principal: Crown Handler - Chapter 1"
            ),
            Some(vec![2])
        );
        assert_eq!(
            pick("", "Princess Principal: Crown Handler - Chapter 3"),
            Some(vec![3])
        );
        assert_eq!(
            pick(
                "",
                "Princess Principal: Crown Handler - Chapter 1: BUSY EASY MONEY"
            ),
            Some(vec![0])
        );
    }

    #[test]
    fn another_shows_film_of_the_same_number_is_not_taken_with_the_targets() {
        // nyaa.si 952816.
        let files = strings(&[
            "MSG 0079 - Movie 01 of 03 - Mobile Suit Gundam (1981 - 720p TRI Audio).mkv",
            "MSG 0079 - Movie 02 of 03 - Soldiers of Sorrow (1981 - 720p TRI Audio).mkv",
            "MS ZETA Gundam - Movie 01 of 03 - Heirs to the Stars (2005 - 720p).mkv",
            "MS ZETA Gundam - Movie 02 of 03 - Lovers (2005 - 720p).mkv",
        ]);
        let film = detail_with_titles(
            "Mobile Suit Gundam II: Soldiers of Sorrow",
            "Kidou Senshi Gundam II: Ai Senshi-hen",
        );
        assert_eq!(pick_wanted_file_indices(&files, &film), Some(vec![1]));

        // nyaa.si 1393600, which the title gate also takes for the Cosmos
        // films.
        let files = strings(&[
            "[GST] Bishoujo Senshi Sailor Moon Eternal Movie 1 [1080p][Multi-Sub].mkv",
            "[GST] Bishoujo Senshi Sailor Moon Eternal Movie 2 [1080p][Multi-Sub].mkv",
        ]);
        let eternal = detail_with_titles(
            "Pretty Guardian Sailor Moon Eternal The Movie Part 2",
            "Bishoujo Senshi Sailor Moon: Eternal - Kouhen",
        );
        assert_eq!(pick_wanted_file_indices(&files, &eternal), Some(vec![1]));
        let cosmos = detail_with_titles(
            "Pretty Guardian Sailor Moon Cosmos The Movie: Part 2",
            "Bishoujo Senshi Sailor Moon: Cosmos - Kouhen",
        );
        assert_eq!(pick_wanted_file_indices(&files, &cosmos), None);
    }

    #[test]
    fn a_film_kept_in_an_extras_folder_is_still_the_parts() {
        // nyaa.si 1900397. Whole, the import files chapter 1 as chapter 8.
        let files = strings(&[
            "[Judas] Kara no Kyoukai - 01 - Fukan Fuukei.mkv",
            "[Judas] Kara no Kyoukai - 02 - Satsujin Kousatsu (Zen).mkv",
            "Extras/[Judas] Kara no Kyoukai - 08 - Satsujin Kousatsu (Go).mkv",
        ]);
        let film = detail_with_titles(
            "the Garden of sinners Chapter 8: The Final Chapter",
            "Kara no Kyoukai: Shuushou",
        );
        assert_eq!(pick_wanted_file_indices(&files, &film), Some(vec![2]));
    }

    #[test]
    fn an_episode_title_that_ends_in_the_numeral_is_not_the_film() {
        // nyaa.si 1344522, which does not hold the film.
        let files = strings(&[
            "Stage 02 - The White Knight Awakens.mkv",
            "Turn 02 - Plan for Independent Japan.mkv",
            "Turn 17 - The Taste of Humiliation.mkv",
            "Turn 18 - Final Battle Tokyo II.mkv",
        ]);
        let film = detail_with_titles(
            "Code Geass: Lelouch of the Rebellion II - Transgression",
            "Code Geass: Hangyaku no Lelouch II - Handou",
        );
        let picked = pick_wanted_file_indices(&files, &film).unwrap_or_default();
        assert!(!picked.contains(&3), "{picked:?}");
    }
}
