//! Per-file parsing for the manual-import wizard: which series a file
//! belongs to, and which episode it is.
//!
//! Title, year and group come from `release_title`. A file name with no
//! title (`01.mkv`, `S01E05.mkv`, `Episode 07.mkv`) takes its parent
//! folder's, climbing past season-style folders, so
//! `Anime/Naruto/Season 01/01.mkv` reads "Naruto". Episode and season come
//! from `media::parse_episode_span`, the library scan's parser, so the
//! preview's `S01E07` is the one the import writes.

use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;

use super::matching::{is_quoted, name_mark, normalize_title, title_marks};
use crate::services::post_processing::SPECIALS_FOLDER;
use crate::services::{library_link, media};

/// Where a file's title hint came from, shown in the preview so a wrong
/// match can be explained.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum TitleSource {
    Filename,
    ParentFolder,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedFile {
    pub title: Option<String>,
    pub title_source: TitleSource,
    pub season: Option<i32>,
    /// The first (usually only) episode the file holds.
    pub episode: Option<i32>,
    /// How many episodes the file holds: 1 usually, 2 for `S01E05-E06`.
    pub episode_count: i32,
    /// The name marks a special (`OVA 01`, `SP1`) or a `Specials/`
    /// parent does. Whether that means the Specials folder depends on
    /// the matched entry's format (`media::is_tv_format`).
    pub special: bool,
    /// It is kept as a special: under `Season 00` or `Specials/`, or
    /// tagged `S00E01`. The number then counts the show's specials,
    /// whatever the entry's format, unless the match tells otherwise
    /// (`specials::settle`).
    pub special_by_place: bool,
    /// Year from the file name, else from the title's folder. Ranking input
    /// only.
    pub year: Option<i32>,
    pub group: Option<String>,
}

/// Folder names that group episodes rather than name a series. The
/// parent-folder fallback climbs past these.
static RE_SEASON_FOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:season|series|s)\s*\d{1,3}|specials?|extras?|ovas?|movies?|bonus|nc(?:op|ed)s?|disc\s*\d+|bd\s*\d+|vol(?:ume)?\.?\s*\d+|subs?|raws?|batch)$",
    )
    .expect("RE_SEASON_FOLDER compiles")
});

/// Trailing season marker on a title: `Title S3`, `Title S03`,
/// `Title Season 3`, `Title 3rd Season`, `Title II`. SubsPlease names
/// sequels `Title S3 - 18`, and with the `S3` left in, AniList's search
/// matches nothing.
static RE_TITLE_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\s._-]+(?:s(\d{1,2})|season\s*(\d{1,2})|(\d{1,2})(?:st|nd|rd|th)\s+season)\s*$",
    )
    .expect("RE_TITLE_SEASON compiles")
});

/// Roman-numeral sequels (`Overlord IV`, `Mob Psycho 100 II`), II to IV
/// only and uppercase only: `x` in `Hunter x Hunter` and the odd title
/// ending in a lone `V` or `X` must stay put.
static RE_TITLE_ROMAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+(II|III|IV)$").expect("RE_TITLE_ROMAN compiles"));

/// Trailing special marker on a title: `Title - OVA`, `Title OAD`,
/// `Title Specials`. The parsed title keeps a marker between show and
/// number (`Title - OVA 02`), which would group the file apart from its
/// series.
static RE_TITLE_SPECIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\s._-]+(?:ovas?|oads?|sp|specials?)\s*$").expect("RE_TITLE_SPECIAL compiles")
});

/// Number carried by a season-style folder (`Season 3`, `S03`,
/// `Series 2`). `Specials` and friends carry none.
static RE_FOLDER_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:season|series|s)\s*(\d{1,3})$").expect("RE_FOLDER_SEASON compiles")
});

/// A four-digit year in the 1900s/2000s standing by itself, so none of
/// `1080p`, `1920x1080`, `S2024E01` or a CRC's `D8F2048F` is one.
static RE_YEAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9A-Za-z])((?:19|20)\d{2})(?:[^0-9A-Za-z×]|$)").expect("RE_YEAR compiles")
});

/// Parsed "titles" that are really episode markers (`Episode 07.mkv`
/// reads as title "Episode"); they fall through to the folder.
const NOT_A_TITLE: &[&str] = &[
    "episode", "episodes", "ep", "e", "ova", "ona", "oad", "special", "specials", "movie",
    "season", "part", "volume", "vol", "disc", "bonus", "extra", "extras",
];

fn looks_like_title(s: &str) -> bool {
    let t = s.trim();
    if !t.chars().any(|c| c.is_alphabetic()) {
        return false;
    }
    let lower = t.to_lowercase();
    !NOT_A_TITLE.contains(&lower.as_str())
}

pub fn is_season_folder(name: &str) -> bool {
    RE_SEASON_FOLDER.is_match(name.trim().to_lowercase().as_str())
}

/// Season number a `Season N` / `SN` folder names, if it names one.
pub fn folder_season(name: &str) -> Option<i32> {
    RE_FOLDER_SEASON
        .captures(name.trim().to_lowercase().as_str())
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

/// Split a trailing season marker off a title: `Enen no Shouboutai S3`
/// becomes `("Enen no Shouboutai", Some(3))`.
pub fn split_season_marker(title: &str) -> (String, Option<i32>) {
    let t = title.trim();
    if let Some(caps) = RE_TITLE_SEASON.captures(t) {
        let season = (1..=3)
            .filter_map(|i| caps.get(i))
            .find_map(|m| m.as_str().parse::<i32>().ok());
        let head = t[..caps.get(0).unwrap().start()].trim_end_matches([' ', '.', '_', '-']);
        if season.is_some() && looks_like_title(head) {
            return (head.to_string(), season);
        }
    }
    if let Some(caps) = RE_TITLE_ROMAN.captures(t) {
        let season = match caps.get(1).map(|m| m.as_str()) {
            Some("II") => 2,
            Some("III") => 3,
            Some("IV") => 4,
            _ => 0,
        };
        let head = t[..caps.get(0).unwrap().start()].trim_end();
        if season > 0 && looks_like_title(head) {
            return (head.to_string(), Some(season));
        }
    }
    (t.to_string(), None)
}

/// Drop a trailing special marker from a title that names a special:
/// `Mob Psycho 100 - OVA` becomes `Mob Psycho 100`. A title that is
/// nothing but the marker stays as it is.
pub fn strip_special_marker(title: &str) -> String {
    let t = title.trim();
    if let Some(m) = RE_TITLE_SPECIAL.find(t) {
        let head = t[..m.start()].trim_end_matches([' ', '.', '_', '-']);
        if looks_like_title(head) {
            return head.to_string();
        }
    }
    t.to_string()
}

/// Whether two titles name one show: one holds the other.
pub fn same_show(a: &str, b: &str) -> bool {
    let a = crate::services::manual_import::matching::normalize_title(a);
    let b = crate::services::manual_import::matching::normalize_title(b);
    !a.is_empty() && !b.is_empty() && (a.contains(&b) || b.contains(&a))
}

/// A folder named after a show.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ShowFolder {
    pub title: String,
    pub year: Option<i32>,
}

impl ShowFolder {
    fn read(name: &str) -> Option<Self> {
        let title = title_from_folder(name).filter(|_| !is_season_folder(name))?;
        Some(Self {
            title,
            year: year_hint(name),
        })
    }
}

/// The `Season 00` or `Specials` folder a file is kept in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpecialsFolder {
    /// The show whose specials it holds: the nearest folder above it.
    pub show: Option<ShowFolder>,
    /// The folders between it and the file, nearest the file first. A
    /// `Specials` folder can be a collection of shows
    /// (`Anime/Specials/Show OVA/01.mkv`). A `Season 00` is one show's,
    /// so it lists none.
    pub inside: Vec<ShowFolder>,
}

/// The specials folder that holds the file at `path`, whose path below the
/// scanned folder is `rel_path`. The scanned folder may be that folder
/// itself, and then its show is the folder above it.
pub fn specials_folder(path: &Path, rel_path: &Path) -> Option<SpecialsFolder> {
    let name = |dir: &Path| Some(dir.file_name()?.to_string_lossy().into_owned());
    let mut inside = Vec::new();
    for dir in path.ancestors().skip(1).take(rel_path.components().count()) {
        let folder = name(dir)?;
        let season_zero = folder_season(&folder) == Some(0);
        if season_zero || folder.eq_ignore_ascii_case(SPECIALS_FOLDER) {
            if season_zero {
                inside.clear();
            }
            let show = dir
                .ancestors()
                .skip(1)
                .map_while(name)
                .find(|n| !is_season_folder(n))
                .and_then(|n| ShowFolder::read(&n));
            return Some(SpecialsFolder { show, inside });
        }
        inside.extend(ShowFolder::read(&folder));
    }
    None
}

/// Season marker on the series folder when it names the same show as the
/// file (`Overlord IV/Overlord - 03.mkv` gives 4), climbing past
/// season-style folders. A folder naming another show is ignored, so a
/// mixed folder can't stamp its season on a stranger's files.
fn season_from_series_folder(rel_path: &Path, file_title: &str) -> Option<i32> {
    let mut cur = rel_path.parent();
    while let Some(dir) = cur {
        let name = dir.file_name().and_then(|n| n.to_str())?;
        if !is_season_folder(name) {
            let folder_title = title_from_folder(name)?;
            let (clean, marker) = split_season_marker(&folder_title);
            return marker.filter(|_| same_show(&clean, file_title));
        }
        cur = dir.parent();
    }
    None
}

/// Nearest season-style ancestor folder that names a number
/// (`Show/Season 3/01.mkv` gives 3). `None` when no ancestor does.
fn season_from_folders(rel_path: &Path) -> Option<i32> {
    let mut cur = rel_path.parent();
    while let Some(dir) = cur {
        let name = dir.file_name().and_then(|n| n.to_str())?;
        if let Some(n) = folder_season(name) {
            return Some(n);
        }
        cur = dir.parent();
    }
    None
}

/// First plausible year in `s`.
pub fn year_hint(s: &str) -> Option<i32> {
    RE_YEAR
        .captures(s)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

/// Strip bracket and paren groups and collapse whitespace: the last
/// resort when the release-title reading finds no title in a folder name.
fn clean_folder_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut depth = 0i32;
    for c in name.chars() {
        match c {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Release-shaped tokens that mean a folder name carries more than a
/// title (`Naruto Shippuden 1080p BD`) and needs the release-title
/// reading to trim it.
static RE_RELEASE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[^a-z0-9])(?:\d{3,4}p|bd|bluray|blu-ray|bdrip|bdmv|web|webrip|web-dl|webdl|dvd|dvdrip|hdtv|x264|x265|h264|h265|h\.264|h\.265|hevc|avc|av1|flac|aac|opus|dual|remux|10bit|8bit|hi10p|batch|complete)(?:[^a-z0-9]|$)",
    )
    .expect("RE_RELEASE_TOKEN compiles")
});

/// Title hint from a folder name. Bracket groups are stripped first, and
/// when nothing release-shaped is left the rest is the title. The
/// release-title reading runs only when release tokens survive, because it
/// drops a number ending the title (`Mob Psycho 100` becomes `Mob Psycho`)
/// and folders carry no episode numbers.
fn title_from_folder(name: &str) -> Option<String> {
    let cleaned = clean_folder_name(name);
    if cleaned.is_empty() {
        return None;
    }
    if !RE_RELEASE_TOKEN.is_match(&cleaned) {
        return looks_like_title(&cleaned).then_some(cleaned);
    }
    if let Some(t) = library_link::extract_anime_title(&cleaned)
        && looks_like_title(&t)
    {
        return Some(with_closing_marks(&cleaned, &t));
    }
    looks_like_title(&cleaned).then_some(cleaned)
}

/// The nearest ancestor folder of `rel_path` that names a series, with
/// its raw name for the year hint.
fn parent_title(rel_path: &Path) -> Option<(String, String)> {
    let mut cur = rel_path.parent();
    while let Some(dir) = cur {
        if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
            if !is_season_folder(name)
                && let Some(t) = title_from_folder(name)
            {
                return Some((t, name.to_string()));
            }
        } else {
            break;
        }
        cur = dir.parent();
    }
    None
}

/// The folder above a file that names the show `title`, climbing past
/// season-style folders, with the title as the folder has it.
pub fn series_folder<'a>(rel_path: &'a Path, title: &str) -> Option<(&'a Path, String)> {
    let mut cur = rel_path.parent();
    while let Some(dir) = cur {
        let name = dir.file_name().and_then(|n| n.to_str())?;
        if !is_season_folder(name) {
            let (folder, _) = split_season_marker(&title_from_folder(name)?);
            return (normalize_title(&folder) == normalize_title(title)).then_some((dir, folder));
        }
        cur = dir.parent();
    }
    None
}

/// The folder one library keeps the show `title` in: its series folder, or
/// the scanned folder itself when that holds the `Season N` folders. `None`
/// for a file loose among others.
pub fn library_folder<'a>(rel_path: &'a Path, title: &str) -> Option<&'a Path> {
    if let Some((dir, _)) = series_folder(rel_path, title) {
        return Some(dir);
    }
    let mut dirs = rel_path.ancestors().skip(1).peekable();
    let in_season_folder = dirs.peek().is_some_and(|d| !d.as_os_str().is_empty());
    let above = dirs.find(|d| {
        d.file_name()
            .and_then(|n| n.to_str())
            .is_none_or(|n| !is_season_folder(n))
    })?;
    (in_season_folder && above.as_os_str().is_empty()).then_some(above)
}

/// The absolute number Sonarr's anime format puts after the episode tag
/// (`Show - S02E14 - 034 - Title.mkv`).
pub fn absolute_after_tag(file_name: &str) -> Option<i32> {
    RE_ABSOLUTE_AFTER_TAG
        .captures(file_name)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

static RE_ABSOLUTE_AFTER_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bS\d{1,2}E\d{1,4}\s+-\s+(\d{3,4})(?:\s+-\s|\s*[\[(.]|$)")
        .expect("RE_ABSOLUTE_AFTER_TAG compiles")
});

/// True when the file name itself carries an `S02E05` tag.
pub fn has_episode_tag(file_name: &str) -> bool {
    RE_EPISODE_TAG.is_match(file_name)
}

static RE_EPISODE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])S\d{1,2}[\s._-]?E\d").expect("RE_EPISODE_TAG compiles")
});

/// `title`, or the series folder's spelling of it when the folder has
/// punctuation the file leaves out (`New Game!!/New Game - 01.mkv`).
///
/// `Show!!/Show! - 01.mkv` may hold another season, so there the file's own
/// spelling stands.
pub fn spelled_as_folder(rel_path: &Path, title: &str) -> String {
    let marks = title_marks(title).concat();
    if let Some((_, folder)) = series_folder(rel_path, title)
        && let Some(more) = title_marks(&folder).concat().strip_prefix(&marks)
        && !more.is_empty()
        && (marks.is_empty() || !more.starts_with(['!', '?']))
    {
        return folder;
    }
    title.to_string()
}

/// `title` with the symbols that close it in `name` (`Show ♭ - 01`), which
/// the release-title reading takes for separators. One after a season marker
/// is not the name's.
fn with_closing_marks(name: &str, title: &str) -> String {
    let is_symbol = |c: char| name_mark(c).is_some_and(|m| !matches!(m, '!' | '?'));
    if !name.contains(is_symbol) || split_season_marker(title).1.is_some() {
        return title.to_string();
    }
    let wanted = normalize_title(title);
    let mut in_word = false;
    let title_end = name.char_indices().find_map(|(i, c)| {
        let word_ends = in_word && !c.is_alphanumeric();
        in_word = c.is_alphanumeric();
        (word_ends && normalize_title(&clean_folder_name(&name[..i])) == wanted).then_some(i)
    });
    let Some(title_end) = title_end else {
        return title.to_string();
    };

    let (named, after) = name.split_at(title_end);
    let quoted = is_quoted(named);
    let mut end = 0;
    let mut spaced = false;
    for (i, c) in after.char_indices() {
        match name_mark(c) {
            // `Show #5`, `Show + OVA`.
            Some('#' | '+') if spaced => break,
            Some('\'') if quoted => break,
            Some(_) => {
                end = i + c.len_utf8();
                spaced = false;
            }
            None if matches!(c, ' ' | '_' | '.') => spaced = true,
            // The symbol opens the next word (`Show ☆Special☆`).
            None if c.is_alphanumeric() && end > 0 && end == i => return title.to_string(),
            None => break,
        }
    }
    if end == 0 {
        return title.to_string();
    }
    let bare = title.trim_end_matches(|c: char| !c.is_alphanumeric());
    format!("{bare}{}", after[..end].replace(['_', '.'], " "))
}

/// The year `name` puts right after `title` (`Hunter x Hunter (2011) - 01`,
/// `Hunter.x.Hunter.2011.S01E01`), which says which of the shows called that
/// it is. A year further on belongs to the episode or the release.
fn year_after_title(name: &str, title: &str) -> Option<i32> {
    let title = normalize_title(title);
    let mut from = 0;
    while let Some(year) = RE_YEAR.captures(&name[from..]).and_then(|c| c.get(1)) {
        let (head, _) = split_season_marker(&clean_folder_name(&name[..from + year.start()]));
        if normalize_title(&head) == title {
            return year.as_str().parse().ok();
        }
        from += year.end();
    }
    None
}

/// The year that tells the file's show from another of the same title: its
/// series folder's, else the one after the title in its own name.
pub fn show_year(rel_path: &Path, title: &str) -> Option<i32> {
    let named = |p: &Path| {
        let name = p.file_name().and_then(|n| n.to_str())?;
        year_after_title(name, title)
    };
    series_folder(rel_path, title)
        .and_then(|(dir, _)| named(dir))
        .or_else(|| named(rel_path))
}

/// Parse one candidate file. `rel_path` is relative to the walk root
/// so the folder fallback never climbs above what the user pointed at.
pub fn parse_file(rel_path: &Path) -> ParsedFile {
    parse_file_under(Path::new(""), rel_path)
}

/// [`parse_file`] for a file of the scanned folder `root`, whose own name
/// is read only to tell a `Season 00` or `Specials` folder.
pub fn parse_file_under(root: &Path, rel_path: &Path) -> ParsedFile {
    let file_name = rel_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    let stem = Path::new(&file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&file_name)
        .to_string();

    let parsed = crate::services::release_title::parse(&file_name);
    // `Interview 04.mkv` names an extra of the folder's show. Only asked of
    // file names: `Picture Drama/01.mkv` must not become the show's own 1.
    let names_a_show = !parsed.names_only_an_extra();
    let mut title = parsed
        .series_title
        .map(|s| with_closing_marks(&stem, s.trim()))
        .filter(|s| names_a_show && looks_like_title(s));
    let mut year = parsed.year.or_else(|| year_hint(&stem));
    let group = parsed
        .group
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty());

    // A file under an extras folder (`Show/Extras/Preview 01.mkv`) holds
    // no episode, whatever it is called.
    let (season, episode, episode_count, mut special) =
        match media::parse_file_path(&rel_path.to_string_lossy()) {
            Some(span) => (span.season, Some(span.first), span.count(), span.special),
            None => (None, None, 1, false),
        };
    let mut title_source = if title.is_some() {
        TitleSource::Filename
    } else {
        TitleSource::None
    };
    if title.is_none()
        && let Some((t, folder_raw)) = parent_title(rel_path)
    {
        title = Some(t);
        title_source = TitleSource::ParentFolder;
        if year.is_none() {
            year = year_hint(&folder_raw);
        }
    }

    // A season marker in the title leaves it (AniList can't match it) and
    // names the season. An explicit `S03E18` wins over it; a `Season N`
    // folder is the last resort.
    //
    // Beside an `S01` (or `S00`) the marker stays: `Show Season 4 - S01E05`
    // is a library with one series per AniList entry, Ryokan's own naming
    // included. The S01 counts within that entry, and the title is all that
    // says which entry it is.
    let tagged_season = season;
    let mut season = season;
    if let Some(t) = title.take() {
        let (clean, marker) = split_season_marker(&t);
        if marker.is_some_and(|m| m > 1) && season.is_some_and(|s| s <= 1) {
            title = Some(t);
        } else {
            title = Some(clean);
            if season.is_none() {
                season = marker;
            }
        }
    }
    // A `Specials/` or `Season 00` parent is authoritative whatever
    // the file is called (the Sonarr / Jellyfin layout).
    let special_by_place =
        tagged_season == Some(0) || specials_folder(&root.join(rel_path), rel_path).is_some();
    special |= media::path_names_specials(rel_path);
    // The marker that flagged the special (`- OVA 02`) names the Specials
    // folder, not the show; left in, it groups the file apart.
    if (special || special_by_place)
        && let Some(t) = title.take()
    {
        title = Some(strip_special_marker(&t));
    }
    if season.is_none()
        && title_source == TitleSource::Filename
        && let Some(t) = title.as_deref()
    {
        season = season_from_series_folder(rel_path, t);
    }
    if season.is_none() {
        season = season_from_folders(rel_path);
    }

    ParsedFile {
        title,
        title_source,
        season,
        episode,
        episode_count,
        special,
        special_by_place,
        year,
        group,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> ParsedFile {
        parse_file(Path::new(s))
    }

    #[test]
    fn the_symbols_that_close_a_title_stay_with_it() {
        for (name, title) in [
            (
                "Saenai Heroine no Sodatekata ♭ - S01E01 - Episode 1.mkv",
                "Saenai Heroine no Sodatekata ♭",
            ),
            ("[G] Gintama° - 05 [1080p].mkv", "Gintama°"),
            ("[G] Dog Days' - 05 [1080p].mkv", "Dog Days'"),
            (
                "Kamisama.Hajimemashita◎.S01E01.1080p.WEB-DL.mkv",
                "Kamisama Hajimemashita◎",
            ),
            ("[G]_Yuru_Yuri♪♪_-_05.mkv", "Yuru Yuri♪♪"),
            ("SHOW BY ROCK!!# S01E01.mkv", "SHOW BY ROCK!!#"),
            ("Working'!! - 05.mkv", "Working'!!"),
            ("Show♭ S2 - 05.mkv", "Show♭"),
            (
                "Go-toubun no Hanayome ∬ 1080p BD/01.mkv",
                "Go-toubun no Hanayome ∬",
            ),
            // A symbol of what follows, in brackets, or that ends a quote.
            ("[G] 'Show' Episode 31 'Title' (1080p).mkv", "Show"),
            ("[G] 'Show Season 2' Episode 09 Title (1080p).mkv", "Show"),
            ("Show #5 [1080p].mkv", "Show"),
            ("Show - ♪ Song ♪ - 05.mkv", "Show - ♪ Song ♪"),
            ("Show (BD 1920×1080) - 05.mkv", "Show"),
            ("Show - 05 ★.mkv", "Show"),
        ] {
            assert_eq!(p(name).title.as_deref(), Some(title), "{name}");
        }
    }

    #[test]
    fn a_folder_with_more_of_the_name_spells_it() {
        let spelled = |rel: &str, title: &str| spelled_as_folder(Path::new(rel), title);
        assert_eq!(spelled("Show ♭/Show - 01.mkv", "Show"), "Show ♭");
        assert_eq!(spelled("Show!!#/Show!! - 01.mkv", "Show!!"), "Show!!#");
        assert_eq!(
            spelled("Show! Sub!!/Show! Sub - 01.mkv", "Show! Sub"),
            "Show! Sub!!"
        );
        // Two seasons are called so.
        assert_eq!(spelled("Show!!/Show! - 01.mkv", "Show!"), "Show!");
        assert_eq!(spelled("Show/Show!! - 01.mkv", "Show!!"), "Show!!");
        assert_eq!(spelled("Other ♭/Show - 01.mkv", "Show"), "Show");
        // Nothing more in it.
        assert_eq!(
            spelled("Show_ Sub/Show Sub - 01.mkv", "Show Sub"),
            "Show Sub"
        );
    }

    #[test]
    fn a_show_is_kept_in_its_own_folder_or_the_scanned_one() {
        let folder = |rel: &'static str| {
            library_folder(Path::new(rel), "Show").map(|d| d.to_str().unwrap().to_string())
        };
        assert_eq!(
            folder("a/Show/Season 2/Show - S02E01.mkv").as_deref(),
            Some("a/Show")
        );
        assert_eq!(
            folder("Show (2004)/Show - S02E01.mkv").as_deref(),
            Some("Show (2004)")
        );
        assert_eq!(folder("Season 2/Show - S02E01.mkv").as_deref(), Some(""));
        assert_eq!(folder("Show - S02E01.mkv"), None);
        assert_eq!(folder("downloads/Show - S02E01.mkv"), None);
        assert_eq!(folder("downloads/Season 2/Show - S02E01.mkv"), None);
    }

    #[test]
    fn the_number_after_the_tag_is_the_absolute_one() {
        for (name, want) in [
            ("Bleach (2004) - S02E14 - 034 - Title [BD].mkv", Some(34)),
            ("Show - S02E01 - 009.mkv", Some(9)),
            ("Show - S02E01 - 1071 (1080p).mkv", Some(1071)),
            // The start of an episode's title.
            ("Show - S02E01 - 100 Years Later.mkv", None),
            ("Show - S02E01 - Title.mkv", None),
            ("Show - 034.mkv", None),
        ] {
            assert_eq!(absolute_after_tag(name), want, "{name}");
        }
        assert!(has_episode_tag("Bleach.S17E02.MULTi.1080p.mkv"));
        assert!(!has_episode_tag("[G] Fairy Tail S2 - 05 [1080p].mkv"));
    }

    #[test]
    fn special_marker_leaves_the_title_so_the_file_groups_with_its_series() {
        let f = p("Mob Psycho 100/Mob Psycho 100 - OVA 02 [1080p].mkv");
        assert_eq!(f.title.as_deref(), Some("Mob Psycho 100"));
        assert!(f.special);
        assert_eq!(f.episode, Some(2));
        let f = p("Anime/Sound! Euphonium - Specials/Sound! Euphonium - SP 01.mkv");
        assert_eq!(f.title.as_deref(), Some("Sound! Euphonium"));
        assert!(f.special);
        // The marker alone is no title; it stays for the folder fallback to judge.
        assert_eq!(strip_special_marker("OVA"), "OVA");
        assert_eq!(
            strip_special_marker("Mob Psycho 100 - OVA"),
            "Mob Psycho 100"
        );
        assert_eq!(strip_special_marker("Kowaremono"), "Kowaremono");
    }

    #[test]
    fn a_special_by_place_is_told_from_one_by_name() {
        let by_place = |root: &str, rel: &str| {
            let f = parse_file_under(Path::new(root), Path::new(rel));
            f.special_by_place
        };
        let named = "[SubsPlease] Lord of Mysteries - Specials - 02 (1080p) [94F7C2CE].mkv";
        for (root, rel) in [
            // The tag alone, wherever the file is.
            (
                "/dl",
                "Lord of Mysteries (2025) - S00E12 (WEBRip-1080p AV1 AAC)-NOGRP.mkv",
            ),
            // The folder alone, whatever the file is called.
            ("/tv", "Show/Season 00/Show - 02.mkv"),
            ("/tv", "Show/Season 0/Disc 1/02.mkv"),
            ("/tv", &format!("Lord of Mysteries (2025)/Specials/{named}")),
            ("/tv/Lord of Mysteries (2025)", &format!("specials/{named}")),
            // A release's own folder inside it.
            (
                "/tv/Lord of Mysteries (2025)",
                &format!("Specials/[SubsPlease] Lord of Mysteries - Specials (1080p)/{named}"),
            ),
            // The scanned folder is the show's specials.
            ("/tv/Lord of Mysteries (2025)/Season 00", named),
            ("/tv/Lord of Mysteries (2025)/Specials", named),
        ] {
            assert!(by_place(root, rel), "{root} {rel}");
        }
        for (root, rel) in [
            ("/tv", "Show OVA/Show OVA 01.mkv"),
            ("/tv", "Show/Season 01/Show - S01E02.mkv"),
            ("/tv", named),
            // Above the scanned folder.
            ("/anime/Specials/Show OVA", "Show OVA - 01.mkv"),
        ] {
            assert!(!by_place(root, rel), "{root} {rel}");
        }
    }

    #[test]
    fn a_specials_folder_names_its_show_and_the_shows_in_it() {
        let read = |root: &str, rel: &str| {
            let rel = Path::new(rel);
            let folder = specials_folder(&Path::new(root).join(rel), rel).unwrap();
            let inside: Vec<String> = folder.inside.into_iter().map(|s| s.title).collect();
            (folder.show.map(|s| (s.title, s.year)), inside.join(", "))
        };
        let show = Some(("Show".to_string(), Some(2025)));
        for (root, rel, inside) in [
            ("/tv", "Show (2025)/Specials/01.mkv", ""),
            ("/tv", "Show (2025)/Season 01/Specials/01.mkv", ""),
            (
                "/tv",
                "Show (2025)/Specials/Side OVA/Disc 1/01.mkv",
                "Side OVA",
            ),
            ("/tv", "Show (2025)/Season 00/Side OVA/01.mkv", ""),
            // The show is above the scanned folder.
            ("/tv/Show (2025)/Season 00", "01.mkv", ""),
            ("/tv/Show (2025)/Specials", "Side OVA/01.mkv", "Side OVA"),
        ] {
            assert_eq!(
                read(root, rel),
                (show.clone(), inside.into()),
                "{root} {rel}"
            );
        }
    }

    #[test]
    fn release_style_filename_parses_title_episode_group_from_name() {
        let f = p("Downloads/[SubsPlease] Tempal - Item no Chikara - 05 (1080p) [6B7CE65D].mkv");
        assert_eq!(f.title.as_deref(), Some("Tempal - Item no Chikara"));
        assert_eq!(f.title_source, TitleSource::Filename);
        assert_eq!(f.episode, Some(5));
        assert_eq!(f.group.as_deref(), Some("SubsPlease"));
    }

    #[test]
    fn bare_number_filename_falls_back_to_parent_folder_past_season_dir() {
        let f = p("Anime/Naruto/Season 01/01.mkv");
        assert_eq!(f.title.as_deref(), Some("Naruto"));
        assert_eq!(f.title_source, TitleSource::ParentFolder);
        assert_eq!(f.episode, Some(1));
    }

    #[test]
    fn sxxexx_filename_uses_folder_title_and_keeps_season() {
        let f = p("Mob Psycho 100/S02E03.mkv");
        assert_eq!(f.title.as_deref(), Some("Mob Psycho 100"));
        assert_eq!(f.title_source, TitleSource::ParentFolder);
        assert_eq!(f.season, Some(2));
        assert_eq!(f.episode, Some(3));
    }

    #[test]
    fn an_extras_label_is_not_a_title() {
        for name in ["Interview 04.mkv", "Picture Drama 01.mkv", "Omake.mkv"] {
            let f = p(&format!("DAN DA DAN/{name}"));
            assert_eq!(f.title.as_deref(), Some("DAN DA DAN"), "{name}");
            assert_eq!(f.title_source, TitleSource::ParentFolder);
        }
        // A folder's label stays a title: `01` is not the show's own.
        let f = p("DAN DA DAN/Picture Drama/01.mkv");
        assert_eq!(f.title.as_deref(), Some("Picture Drama"));
    }

    #[test]
    fn episode_word_is_not_a_title() {
        let f = p("Cowboy Bebop/Episode 07.mkv");
        assert_eq!(f.title.as_deref(), Some("Cowboy Bebop"));
        assert_eq!(f.title_source, TitleSource::ParentFolder);
        assert_eq!(f.episode, Some(7));
    }

    #[test]
    fn year_hint_comes_from_filename_then_folder() {
        let f = p("Hunter x Hunter (2011)/Specials/01.mkv");
        assert_eq!(f.title.as_deref(), Some("Hunter x Hunter"));
        assert_eq!(f.year, Some(2011));

        let f = p("Show/[Group] Show (2019) - 01 [1080p].mkv");
        assert_eq!(f.year, Some(2019));
        assert_eq!(f.episode, Some(1));
    }

    #[test]
    fn resolution_is_not_a_year() {
        assert_eq!(year_hint("Show - 01 [1080p x264]"), None);
        assert_eq!(year_hint("Show 2160p"), None);
        assert_eq!(year_hint("Show (2016) 1080p"), Some(2016));
        let name =
            "[BlurayDesuYo] Noragami Aragoto - NCED02 (BD 1920x1080 10bit FLAC) [D8F2048F].mkv";
        assert_eq!(year_hint(name), None);
        let file = "[BlurayDesuYo] Noragami Aragoto - 01 (BD 1920x1080 10bit FLAC) [304EC063].mkv";
        assert_eq!(show_year(Path::new(file), "Noragami Aragoto"), None);
    }

    #[test]
    fn no_title_anywhere_yields_none() {
        let f = p("Season 01/01.mkv");
        assert_eq!(f.title, None);
        assert_eq!(f.title_source, TitleSource::None);
        assert_eq!(f.episode, Some(1));
    }

    #[test]
    fn season_folder_detection() {
        for s in [
            "Season 01",
            "season 2",
            "S1",
            "Specials",
            "Extras",
            "OVA",
            "Disc 1",
            "Vol. 3",
        ] {
            assert!(is_season_folder(s), "{s} should be a season-style folder");
        }
        for s in ["Naruto", "Season of Love", "86 Eighty Six", "S.A.O"] {
            assert!(
                !is_season_folder(s),
                "{s} should not be a season-style folder"
            );
        }
    }

    #[test]
    fn bracketed_folder_names_clean_up() {
        let f = p("[Judas] Vinland Saga (2019) [BD 1080p]/01.mkv");
        assert_eq!(f.title.as_deref(), Some("Vinland Saga"));
        assert_eq!(f.year, Some(2019));
    }

    #[test]
    fn folder_names_with_release_tokens_but_no_brackets_get_trimmed() {
        let f = p("Naruto Shippuden 1080p BD Dual Audio/01.mkv");
        assert_eq!(f.title.as_deref(), Some("Naruto Shippuden"));
    }

    #[test]
    fn folder_trailing_number_is_part_of_the_title() {
        let f = p("86 Eighty Six/01.mkv");
        assert_eq!(f.title.as_deref(), Some("86 Eighty Six"));
        let f = p("Steins;Gate 0/S01E01.mkv");
        assert_eq!(f.title.as_deref(), Some("Steins;Gate 0"));
    }

    #[test]
    fn subsplease_sequel_naming_reads_the_season_out_of_the_title() {
        // Real file names AniList matched nothing for with `S3` in the query.
        let cases = [
            (
                "Fire Force/Season 3/[SubsPlease] Enen no Shouboutai S3 - 24 (1080p) [20715E99].mkv",
                "Enen no Shouboutai",
                3,
                24,
            ),
            (
                "Oshi no Ko/Season 3/[SubsPlease] Oshi no Ko S3 - 08 (1080p) [C123E2B2].mkv",
                "Oshi no Ko",
                3,
                8,
            ),
            (
                "Frieren/[SubsPlease] Sousou no Frieren S2 - 06 (1080p) [31F231BC].mkv",
                "Sousou no Frieren",
                2,
                6,
            ),
            (
                "Tanya/[SubsPlease] Youjo Senki S2 - 05 (1080p) [CAA6CA3D].mkv",
                "Youjo Senki",
                2,
                5,
            ),
        ];
        for (path, title, season, ep) in cases {
            let f = p(path);
            assert_eq!(f.title.as_deref(), Some(title), "{path}");
            assert_eq!(f.season, Some(season), "{path}");
            assert_eq!(f.episode, Some(ep), "{path}");
        }
    }

    #[test]
    fn a_later_seasons_own_name_keeps_its_marker_beside_s01() {
        // Ryokan's own file names, and folders that hold them.
        for (path, title) in [
            (
                "Re_ZERO -Starting Life in Another World- Season 4/Season 01/Re_ZERO -Starting Life in Another World- Season 4 - S01E01.mkv",
                "Re ZERO Starting Life in Another World- Season 4",
            ),
            (
                "The Apothecary Diaries Season 3/Season 01/Kusuriya no Hitorigoto 3rd Season - S01E12 - Episode 12.mkv",
                "Kusuriya no Hitorigoto 3rd Season",
            ),
            (
                "The Detective Is Already Dead Season 2/Season 01/The Detective Is Already Dead Season 2 - S01E08 - Episode 8.mkv",
                "The Detective Is Already Dead Season 2",
            ),
            (
                "Mob Psycho 100 II/Season 01/S01E05.mkv",
                "Mob Psycho 100 II",
            ),
        ] {
            let f = p(path);
            assert_eq!(f.title.as_deref(), Some(title), "{path}");
            assert_eq!(f.season, Some(1), "{path}");
        }
        // Its specials belong to the same entry.
        let f = p("Mob Psycho 100 II/Specials/Mob Psycho 100 II - S00E01.mkv");
        assert_eq!(f.title.as_deref(), Some("Mob Psycho 100 II"));
        assert!(f.special);
        // A season that agrees with the marker, or a marker of season 1,
        // says nothing the title has to keep.
        let f = p("Mob Psycho 100/Season 02/Mob Psycho 100 II - S02E05.mkv");
        assert_eq!(f.title.as_deref(), Some("Mob Psycho 100"));
        assert_eq!(f.season, Some(2));
        let f = p("Mob Psycho 100 Season 1/Mob Psycho 100 Season 1 - S01E05.mkv");
        assert_eq!(f.title.as_deref(), Some("Mob Psycho 100"));
        assert_eq!(f.season, Some(1));
    }

    #[test]
    fn season_markers_in_folder_titles_and_roman_numerals() {
        let f = p("Mob Psycho 100 II/01.mkv");
        assert_eq!(f.title.as_deref(), Some("Mob Psycho 100"));
        assert_eq!(f.season, Some(2));
        let f = p("Overlord IV/Overlord - 03.mkv");
        assert_eq!(f.title.as_deref(), Some("Overlord"));
        assert_eq!(
            f.season,
            Some(4),
            "series-folder marker applies to a matching file title"
        );
        let f = p("Overlord IV/Bleach - 03.mkv");
        assert_eq!(
            f.season, None,
            "a different show's folder does not stamp its season"
        );
        let f = p("Yuru Camp 2nd Season/01.mkv");
        assert_eq!(f.title.as_deref(), Some("Yuru Camp"));
        assert_eq!(f.season, Some(2));
        let f = p("Mob Psycho 100 Season 3/01.mkv");
        assert_eq!(f.title.as_deref(), Some("Mob Psycho 100"));
        assert_eq!(f.season, Some(3));
    }

    #[test]
    fn season_comes_from_a_season_folder_when_the_name_has_none() {
        let f = p("Show/Season 3/Show - 18.mkv");
        assert_eq!(f.title.as_deref(), Some("Show"));
        assert_eq!(f.season, Some(3));
        // Ryokan's own layout is always Season 01: reads as season 1.
        let f = p("Show/Season 01/Show - 01.mkv");
        assert_eq!(f.season, Some(1));
        // An explicit SxxExx beats a disagreeing folder.
        let f = p("Show/Season 3/Show - S02E04.mkv");
        assert_eq!(f.season, Some(2));
    }

    #[test]
    fn non_markers_stay_in_the_title() {
        for (path, title) in [
            ("Hunter x Hunter/01.mkv", "Hunter x Hunter"),
            ("Steins;Gate 0/01.mkv", "Steins;Gate 0"),
            ("Gundam X/01.mkv", "Gundam X"),
            (
                "Girls und Panzer das Finale/01.mkv",
                "Girls und Panzer das Finale",
            ),
        ] {
            let f = p(path);
            assert_eq!(f.title.as_deref(), Some(title), "{path}");
            assert_eq!(f.season, None, "{path}");
        }
        assert_eq!(
            split_season_marker("S2"),
            ("S2".to_string(), None),
            "no title left"
        );
        assert_eq!(folder_season("Specials"), None);
        assert_eq!(folder_season("S02"), Some(2));
    }

    #[test]
    fn ncop_files_have_no_episode_but_keep_title() {
        let f = p("Show/[Group] Show - NCOP1 [1080p].mkv");
        assert_eq!(f.episode, None);
        assert!(f.title.is_some());
    }
}
