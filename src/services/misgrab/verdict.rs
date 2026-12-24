//! The file-list verdict: does what a download client says is inside a
//! grab actually belong to the series it was grabbed for?
//!
//! The second line of defense behind the title gate: this judges the file
//! names, which a misleading release title cannot hide. Matching is
//! deliberately permissive (any own or sibling alias, verbatim or fuzzy,
//! on any one media file), because a match means "leave it alone". A
//! misgrab needs at least one file that clearly names something and no
//! file that names the series. Files with no title signal (`01.mkv`, a
//! bare `S01E01.mkv`) are unverifiable, never a misgrab.

use std::collections::{HashMap, HashSet};

use crate::models::grabbed_torrents::VerificationDetail;
use crate::services::auto_search::{
    distinctive_overlap_ratio, is_generic_title_token, is_media_filename, normalize_title,
    token_set,
};
use crate::services::{library_link, media, release_title};

/// A media file "names something" when this many content tokens survive
/// the noise filters.
pub const TITLE_SIGNAL_MIN_TOKENS: usize = 2;
/// How many file names the stored detail keeps for the review tab.
pub const SAMPLE_LIMIT: usize = 5;
/// Share of an alias's distinctive tokens a file must carry to count as
/// naming that alias. The title gate's figure.
pub const FILE_MATCH_RATIO: f32 = 0.6;
/// The shortest word [`joined_words`] gives. Shorter ones meet by chance:
/// "Togainu no Chi" is not "Ame Nochi Hare".
pub(crate) const JOINED_MIN_CHARS: usize = 6;
/// The most words [`joined_words`] joins, so a long name stays cheap.
pub(crate) const JOINED_MAX_WORDS: usize = 6;

/// Release-side words that appear in file names without saying which
/// series the file belongs to. `normalize_title` already drops bracket
/// groups, resolutions, and codecs; this list covers what survives.
pub(crate) const FILE_NOISE_TOKENS: &[&str] = &[
    "bd",
    "bdrip",
    "bdmv",
    "bluray",
    "remux",
    "dvd",
    "dvdrip",
    "webrip",
    "webdl",
    "hdtv",
    "flac",
    "opus",
    "aac",
    "ac3",
    "eac3",
    "dts",
    "truehd",
    "10bit",
    "8bit",
    "hi10p",
    "hi10",
    "h264",
    "h265",
    "x264",
    "x265",
    "av1",
    "hevc",
    "avc",
    "batch",
    "complete",
    "uncensored",
    "uncen",
    "uncut",
    "remaster",
    "remastered",
    "hdr",
    "sd",
    "hq",
    "censored",
    "raw",
    "raws",
    "sub",
    "subs",
    "subbed",
    "dub",
    "dubbed",
    "eng",
    "jpn",
    "english",
    "japanese",
    "spanish",
    "latino",
    "castellano",
    "french",
    "german",
    "italian",
    "portuguese",
    "jap",
    "multi",
    "dual",
    "ncop",
    "nced",
    "op",
    "ed",
    "pv",
    "cm",
    "extras",
    "extra",
    "specials",
    "special",
    "sp",
    "sample",
    "season",
    "saison",
    "temporada",
    "stagione",
    "ep",
    "eps",
    "vol",
    "volume",
    "disc",
    "disk",
    "final",
    "end",
    "v2",
    "v3",
    "v4",
    "mkv",
    "mp4",
    "avi",
    "mka",
    "ass",
    "srt",
    "web",
    "bluray",
];

/// The outcome of checking a grab's file list.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// At least one media file names the series or a related entry.
    Verified {
        matched_file: String,
        matched_alias: String,
        notes: Vec<String>,
    },
    /// At least one media file clearly names something, and none of
    /// them name the series.
    Misgrab {
        sample: Vec<String>,
        notes: Vec<String>,
    },
    /// Nothing to judge: no media files, or names with no title in them.
    Unverifiable { reason: &'static str },
}

impl Verdict {
    /// The `grabbed_torrents.verification` value.
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Verified { .. } => "verified",
            Verdict::Misgrab { .. } => "misgrab",
            Verdict::Unverifiable { .. } => "unverifiable",
        }
    }

    pub fn is_misgrab(&self) -> bool {
        matches!(self, Verdict::Misgrab { .. })
    }

    /// What gets stored alongside the verdict.
    pub fn detail(&self, filenames: &[String]) -> VerificationDetail {
        let file_count = filenames.iter().filter(|f| is_media_filename(f)).count();
        let files: Vec<String> = filenames
            .iter()
            .filter(|f| is_media_filename(f))
            .take(SAMPLE_LIMIT)
            .cloned()
            .collect();
        match self {
            Verdict::Verified {
                matched_file,
                matched_alias,
                notes,
            } => VerificationDetail {
                files,
                file_count,
                matched: Some(matched_file.clone()),
                reason: format!("file names {matched_alias:?}"),
                notes: notes.clone(),
            },
            Verdict::Misgrab { sample, notes } => VerificationDetail {
                files: sample.clone(),
                file_count,
                matched: None,
                reason: "no media file names the series or a related entry".to_string(),
                notes: notes.clone(),
            },
            Verdict::Unverifiable { reason } => VerificationDetail {
                files,
                file_count,
                matched: None,
                reason: (*reason).to_string(),
                notes: Vec::new(),
            },
        }
    }
}

/// Everything the verdict looks at. Aliases are raw (un-normalized)
/// titles; the series' own titles and synonyms in `own_aliases`, the
/// titles of related entries in `sibling_aliases`.
pub struct VerdictInput<'a> {
    pub own_aliases: &'a [String],
    pub sibling_aliases: &'a [String],
    pub filenames: &'a [String],
    /// The season number the series maps to (0 when unknown); only
    /// used for an advisory note.
    pub expected_season: i32,
    /// Title segments that name the series' franchise, not the series
    /// (`auto_search::franchise_names`). A colon or dash segment
    /// of an alias equal to one does not count as naming the series.
    pub franchise_names: &'a [String],
    /// The series' franchise (`services::identify`). It can only make a
    /// verdict less sure, never a misgrab: see [`apply_identity`].
    pub franchise: Option<&'a crate::services::identify::Franchise>,
}

/// Flatten a relative path so the top-level folder counts as part of
/// the name, then normalize the way the title gate does.
pub(crate) fn normalize_path(path: &str) -> String {
    normalize_title(&path.replace(['/', '\\'], " "))
}

/// The tokens of a normalized path that could name a series.
pub(crate) fn content_tokens(normalized_path: &str) -> HashSet<String> {
    token_set(normalized_path)
        .into_iter()
        .filter(|t| is_content_token(t))
        .collect()
}

fn is_content_token(t: &str) -> bool {
    !is_generic_title_token(t) && !FILE_NOISE_TOKENS.contains(&t) && !is_structural_token(t)
}

/// Every run of adjacent words of a normalized title, written as one word:
/// "nama anaru" gives "namaanaru". AniList and the groups disagree on where
/// a name has a space or a hyphen ("NamaAnaru" and "Nama-Anaru", "Aoashi"
/// and "Ao Ashi"). A run needs a content token, or "the animation" and
/// "season 2" would tie any two shows.
fn joined_words(normalized: &str) -> Vec<String> {
    let words: Vec<&str> = normalized.split_whitespace().collect();
    (2..=JOINED_MAX_WORDS)
        .flat_map(|len| words.windows(len))
        .filter(|run| run.iter().any(|word| is_content_token(word)))
        .map(|run| run.concat())
        .filter(|joined| joined.chars().count() >= JOINED_MIN_CHARS)
        .collect()
}

/// Episode, season, version, resolution, and checksum tokens.
fn is_structural_token(t: &str) -> bool {
    if t.chars().count() < 2 {
        return true;
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    // `2nd`, `4th`: a season's ordinal (`2nd Season`).
    if let Some(at) = t.find(|c: char| !c.is_ascii_digit())
        && at > 0
        && matches!(&t[at..], "st" | "nd" | "rd" | "th")
    {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    let strip =
        |s: &str, prefix: &str| -> Option<String> { s.strip_prefix(prefix).map(|r| r.to_string()) };
    // s01, e07, s01e07, v2, 1080p, 10bit, 1920x1080
    if let Some(rest) = strip(&lower, "s") {
        let (digits, tail) = rest.split_at(
            rest.find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len()),
        );
        if !digits.is_empty()
            && (tail.is_empty()
                || tail
                    .strip_prefix('e')
                    .is_some_and(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_digit())))
        {
            return true;
        }
    }
    for prefix in ["e", "v"] {
        if let Some(rest) = strip(&lower, prefix)
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    for suffix in ["p", "bit"] {
        if let Some(rest) = lower.strip_suffix(suffix)
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    if let Some((w, h)) = lower.split_once('x')
        && !w.is_empty()
        && !h.is_empty()
        && w.chars().all(|c| c.is_ascii_digit())
        && h.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    // CRC32 and similar hex runs. Six or more so ordinary words that
    // happen to be hex ("bead", "face") survive.
    lower.len() >= 6 && lower.chars().all(|c| c.is_ascii_hexdigit())
}

/// What a path claims as its title: the series title from the file name
/// and every folder above it, tokenized the way an alias is. Only these
/// words may condemn a download. Descriptors ("Dual Audio"), the group
/// and episode titles are real words too, and for a series titled with a
/// number ("86") they can be the only Latin words in the path.
///
/// A word of `known` (see [`alias_words`]) that the title writes as several
/// is claimed too.
///
/// `memo` shares the per-segment parse across files of one pack, which sit
/// under the same folders.
pub(crate) fn claimed_title_tokens(
    path: &str,
    known: &HashSet<String>,
    memo: &mut HashMap<String, HashSet<String>>,
) -> HashSet<String> {
    let mut out = HashSet::new();
    for segment in path.split(['/', '\\']).filter(|s| !s.trim().is_empty()) {
        if let Some(cached) = memo.get(segment) {
            out.extend(cached.iter().cloned());
            continue;
        }
        let tokens = segment_title_tokens(segment, known);
        out.extend(tokens.iter().cloned());
        memo.insert(segment.to_string(), tokens);
    }
    out
}

/// Whether a word labels a part of a disc pack: what its extras are called
/// (`menu`, `trailer`), or the episodes and medium of a volume (`21-24TV`,
/// normalized to `2124tv`). In a pack named in Chinese these can be the only
/// Latin words, and they name no other show.
fn is_pack_label(t: &str) -> bool {
    let medium = t.trim_start_matches(|c: char| c.is_ascii_digit());
    (medium.len() < t.len() && matches!(medium, "tv" | "bd" | "dvd" | "ova"))
        || media::path_names_extras(&format!("{t}/"))
}

/// The title tokens one folder or file name claims.
fn segment_title_tokens(segment: &str, known: &HashSet<String>) -> HashSet<String> {
    let Some(title) = library_link::extract_anime_title(segment) else {
        return HashSet::new();
    };
    let normalized = normalize_title(&title);
    // "S01E21-All That's Left": a name opening with an episode or season
    // marker (or a bare number) goes on to an episode title, which no
    // parser can tell from a series title. Not a claim about the show.
    if normalized
        .split_whitespace()
        .next()
        .is_none_or(is_structural_token)
    {
        return HashSet::new();
    }
    let mut tokens = content_tokens(&normalized);
    tokens.retain(|t| known.contains(t) || !is_pack_label(t));
    tokens.extend(
        joined_words(&normalized)
            .into_iter()
            .filter(|word| known.contains(word)),
    );
    tokens
}

/// Whether a file's own name opens with its episode number (`01 - Special
/// Training.mkv`), so that what follows is the episode's title.
fn opens_with_number(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    normalize_title(name)
        .split_whitespace()
        .next()
        .is_some_and(is_structural_token)
}

/// Only tokens written with Latin letters count as signal. A file named
/// only in a script the aliases lack (a Chinese raw group's "死神
/// 千年血战篇 - 01" for a Japanese series) matches none of them even when
/// it is the right show, so it is unverifiable instead.
pub(crate) fn has_title_signal(tokens: &HashSet<String>) -> bool {
    tokens
        .iter()
        .filter(|t| t.chars().any(|c| c.is_ascii_alphabetic()))
        .count()
        >= TITLE_SIGNAL_MIN_TOKENS
}

/// An alias plus its multi-word segments split at a colon or dash, so a
/// file that carries only the subtitle ("Stardust Crusaders - 01")
/// still names "JoJo's Bizarre Adventure: Stardust Crusaders".
fn alias_forms(alias: &str) -> Vec<String> {
    let mut forms = vec![alias.to_string()];
    let split = alias
        .replace(['\u{2013}', '\u{2014}'], "|")
        .replace(": ", "|")
        .replace(" - ", "|");
    for part in split.split('|') {
        let part = part.trim();
        if part.len() >= 5 && part.split_whitespace().count() >= 2 && part != alias {
            forms.push(part.to_string());
        }
    }
    forms
}

/// An alias normalized and tokenized once per verdict rather than once
/// per file.
pub(crate) struct PreparedAlias {
    alias: String,
    /// `(normalized form, its token set)` for the alias and each of its
    /// subtitle segments.
    forms: Vec<(String, HashSet<String>)>,
}

/// A segment form equal to one of `franchise_names` is left out:
/// "JoJo no Kimyou na Bouken - 01" is the 2012 series, and the head of
/// Steel Ball Run's "JoJo no Kimyou na Bouken: Steel Ball Run" must not
/// verify it. The alias itself is always kept.
pub(crate) fn prepare_aliases(
    aliases: &[String],
    franchise_names: &[String],
) -> Vec<PreparedAlias> {
    let heads: HashSet<String> = franchise_names
        .iter()
        .map(|h| normalize_title(h))
        .filter(|h| !h.is_empty())
        .collect();
    aliases
        .iter()
        .map(|alias| PreparedAlias {
            alias: alias.clone(),
            forms: alias_forms(alias)
                .into_iter()
                .enumerate()
                .map(|(i, form)| (i, normalize_title(&form)))
                .filter(|(i, normalized)| *i == 0 || !heads.contains(normalized))
                .map(|(_, normalized)| normalized)
                .filter(|normalized| !normalized.is_empty())
                .map(|normalized| {
                    let tokens = token_set(&normalized);
                    (normalized, tokens)
                })
                .collect(),
        })
        .collect()
}

/// The first alias the file names, verbatim or by distinctive-token
/// overlap. No surplus budget on purpose: a file with the title plus
/// more words is still the series' file.
pub(crate) fn file_matches_any(
    normalized_path: &str,
    path_tokens: &HashSet<String>,
    aliases: &[PreparedAlias],
) -> Option<String> {
    for prepared in aliases {
        for (normalized_alias, alias_tokens) in &prepared.forms {
            if normalized_path.contains(normalized_alias.as_str()) {
                return Some(prepared.alias.clone());
            }
            if distinctive_overlap_ratio(path_tokens, alias_tokens) >= FILE_MATCH_RATIO {
                return Some(prepared.alias.clone());
            }
        }
    }
    None
}

/// Every content token any alias contributes, and its [`joined_words`]. A
/// file that shares even one of these is ambiguous (abbreviated fansub names
/// like "JoJo Stardust"), never a misgrab.
fn alias_words(aliases: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for alias in aliases {
        let normalized = normalize_title(alias);
        out.extend(content_tokens(&normalized));
        out.extend(joined_words(&normalized));
    }
    out
}

pub fn assess(input: &VerdictInput<'_>) -> Verdict {
    let verdict = assess_names(input);
    match input.franchise {
        Some(franchise) => apply_identity(verdict, input.filenames, franchise),
        None => verdict,
    }
}

/// What `identify` makes of one file: its own name, else the folder it
/// sits in (`Show S01/01.mkv`).
fn identify_file(
    path: &str,
    franchise: &crate::services::identify::Franchise,
) -> crate::services::identify::Verdict {
    use crate::services::identify::{self, Verdict as Identity};
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let folder = path
        .contains(['/', '\\'])
        .then(|| path.split(['/', '\\']).next())
        .flatten();
    match identify::identify(franchise, name) {
        Identity::Neither => folder
            .map(|folder| identify::identify(franchise, folder))
            .unwrap_or(Identity::Neither),
        verdict => verdict,
    }
}

/// The franchise's say over a verdict, one way only: a false misgrab
/// (deleting a correct download) is worse than a missed one, so
/// `identify` never condemns a grab. A misgrab whose files `identify`
/// reads as the series, a tie or a pack across its entries becomes
/// unverifiable, and so does a verified grab whose every titled file is
/// another entry's by name or structure (tiers A and S).
pub(crate) fn apply_identity(
    verdict: Verdict,
    filenames: &[String],
    franchise: &crate::services::identify::Franchise,
) -> Verdict {
    use crate::services::identify::{Tier, Verdict as Identity};
    let media: Vec<&String> = filenames.iter().filter(|f| is_media_filename(f)).collect();
    match verdict {
        Verdict::Misgrab { .. }
            if media.iter().any(|f| {
                matches!(
                    identify_file(f, franchise),
                    Identity::Target | Identity::Ambiguous { .. } | Identity::Spans
                )
            }) =>
        {
            Verdict::Unverifiable {
                reason: "a file names an entry of the series' franchise",
            }
        }
        Verdict::Verified { .. } => {
            let mut memo: HashMap<String, HashSet<String>> = HashMap::new();
            let no_aliases = HashSet::new();
            let titled: Vec<&&String> = media
                .iter()
                .filter(|f| has_title_signal(&claimed_title_tokens(f, &no_aliases, &mut memo)))
                .collect();
            let all_rivals = !titled.is_empty()
                && titled.iter().all(|f| {
                    matches!(
                        identify_file(f, franchise),
                        Identity::Rival(r) if matches!(r.tier, Tier::NamesMore | Tier::Structure)
                    )
                });
            if all_rivals {
                Verdict::Unverifiable {
                    reason: "every titled file fits another entry of the series' franchise better",
                }
            } else {
                verdict
            }
        }
        verdict => verdict,
    }
}

fn assess_names(input: &VerdictInput<'_>) -> Verdict {
    let media: Vec<&String> = input
        .filenames
        .iter()
        .filter(|f| is_media_filename(f))
        .collect();
    if media.is_empty() {
        return Verdict::Unverifiable {
            reason: "no media files in the download",
        };
    }

    let mut notes: Vec<String> = Vec::new();
    if input.expected_season > 0 {
        let explicit: Vec<i32> = media
            .iter()
            .filter_map(|f| release_title::parse(f).season_hint())
            .filter(|s| *s > 0)
            .collect();
        if !explicit.is_empty() && explicit.iter().all(|s| *s != input.expected_season) {
            notes.push(format!(
                "season mismatch: files say season {}, the series is season {}",
                explicit[0], input.expected_season
            ));
        }
    }

    let aliases: Vec<String> = input
        .own_aliases
        .iter()
        .chain(input.sibling_aliases.iter())
        .cloned()
        .collect();

    let known = alias_words(&aliases);
    let prepared = prepare_aliases(&aliases, input.franchise_names);
    let mut claimed_memo: HashMap<String, HashSet<String>> = HashMap::new();
    let mut titled = 0;
    let mut numbered = 0;
    let mut shares_a_word = false;
    for file in &media {
        let normalized = normalize_path(file);
        let mut path_tokens = token_set(&normalized);
        if let Some(alias) = file_matches_any(&normalized, &path_tokens, &prepared) {
            return Verdict::Verified {
                matched_file: (*file).clone(),
                matched_alias: alias,
                notes,
            };
        }
        // The claimed title words count as path words too. Some groups
        // bracket every field (`[Group][Show Title][05][1080p].mkv`), and
        // the normalized path drops bracketed text: without this a file
        // naming the series exactly would read "a title, and not ours".
        let claimed = claimed_title_tokens(file, &known, &mut claimed_memo);
        if !claimed.is_subset(&path_tokens) {
            path_tokens.extend(claimed.iter().cloned());
            if let Some(alias) = file_matches_any(&normalized, &path_tokens, &prepared) {
                return Verdict::Verified {
                    matched_file: (*file).clone(),
                    matched_alias: alias,
                    notes,
                };
            }
        }
        if has_title_signal(&claimed) {
            titled += 1;
        } else if claimed.is_empty() && opens_with_number(file) {
            numbered += 1;
        }
        let content = content_tokens(&normalized);
        if content
            .iter()
            .chain(claimed.iter())
            .any(|t| known.contains(t))
        {
            shares_a_word = true;
        }
    }

    // A pack that names its episodes by number and title (`02 - Present.mkv`)
    // names its extras and specials by their titles too (`Clean Opening.mkv`,
    // `EX - Dream (Yume).mkv`). With no number to tell those few by, they
    // read as another show's name.
    if titled == 0 || numbered > titled {
        Verdict::Unverifiable {
            reason: "file names carry no title to check",
        }
    } else if shares_a_word {
        // "JoJo Stardust - 01" against "JoJo's Bizarre Adventure:
        // Stardust Crusaders": too abbreviated to match, too related to
        // condemn.
        Verdict::Unverifiable {
            reason: "file names share words with the series but do not match it",
        }
    } else {
        Verdict::Misgrab {
            sample: media
                .iter()
                .take(SAMPLE_LIMIT)
                .map(|f| (*f).clone())
                .collect(),
            notes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn run(own: &[&str], siblings: &[&str], files: &[&str], season: i32) -> Verdict {
        let own = strs(own);
        let siblings = strs(siblings);
        let files = strs(files);
        assess(&VerdictInput {
            own_aliases: &own,
            sibling_aliases: &siblings,
            filenames: &files,
            expected_season: season,
            franchise_names: &[],
            franchise: None,
        })
    }

    const KOWAREMONO: &[&str] = &[
        "Kowaremono: Risa THE ANIMATION",
        "コワレモノ:璃沙 THE ANIMATION",
        "Risa THE ANIMATION",
    ];

    #[test]
    fn a_franchise_name_does_not_name_a_later_entry() {
        // Other JoJo entries' files must not name Steel Ball Run through the
        // franchise head. AniList 210482's titles and synonyms, and its
        // relations' titles (the 1st STAGE and the manga) as siblings.
        let own = strs(&[
            "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE",
            "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE",
            "JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run",
            "SBR",
        ]);
        let siblings = strs(&[
            "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
            "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
            "JoJo no Kimyou na Bouken: Steel Ball Run",
            "JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run",
        ]);
        let heads = strs(&["JoJo no Kimyou na Bouken", "JoJo's Bizarre Adventure"]);
        let judge = |files: &[&str], heads: &[String]| {
            assess(&VerdictInput {
                own_aliases: &own,
                sibling_aliases: &siblings,
                filenames: &strs(files),
                expected_season: 0,
                franchise_names: heads,
                franchise: None,
            })
        };
        // The 1993 OVA's file, named by the head alone, and the 2012
        // series' by the English head.
        let ova = ["[Mangamannn] JoJo no Kimyou na Bouken 1 (1993-1994) [DVD R2 Remux].mkv"];
        let tv = [
            "[Sergio00166]  Jojo's Bizarre Adventure  S01E01  (BD 1080p AV1 OPUS) [Dual Audio] [Multi Subs].mkv",
        ];
        for files in [&ova[..], &tv[..]] {
            assert_eq!(judge(files, &[]).as_str(), "verified", "{files:?}");
            // Too related to condemn, no longer verified.
            assert_eq!(judge(files, &heads).as_str(), "unverifiable", "{files:?}");
        }
        let own_files = [
            "[Erai-raws] JoJo no Kimyou na Bouken - Steel Ball Run - 06 [1080p NF WEBRip HEVC AAC][MultiSub][01519664].mkv",
        ];
        assert_eq!(judge(&own_files, &heads).as_str(), "verified");
    }

    #[test]
    fn a_title_written_only_in_brackets_names_the_series() {
        // Every field in brackets: the bracketed title must count for the
        // match as it does for the "claims a title" check.
        let v = run(
            &["Yuru Camp△ SEASON 3", "Laid-Back Camp Season 3"],
            &[],
            &["[Airota][Yuru Camp Season 3][05][BDRip 1080p AVC AAC][CHS].mp4"],
            0,
        );
        assert_eq!(v.as_str(), "verified", "{v:?}");
        // One word of the title is enough to make it no misgrab.
        let v = run(
            &["JoJo's Bizarre Adventure: Stardust Crusaders"],
            &[],
            &["[Group][JoJo Stardust][05][1080p].mkv"],
            0,
        );
        assert_eq!(v.as_str(), "unverifiable", "{v:?}");
    }

    /// AnimeTosho 239409, as qBittorrent lists it when it is set to create
    /// no subfolder.
    const MINI_TOJI: &[&str] = &[
        "00 - 205-Second Introduction Special.mkv",
        "01 - Special Training.mkv",
        "02 - Present.mkv",
        "03 - Evening Cherry Blossoms.mkv",
        "04 - Getting Along.mkv",
        "05 - Big Sister.mkv",
        "06 - Omusubi.mkv",
        "07 - Horizon Alliance.mkv",
        "08 - Sulking.mkv",
        "09 - Festival.mkv",
        "10 - Fireworks.mkv",
        "Bluray Extras/Clean Opening.mkv",
        "Bluray Extras/Preview 1.mkv",
        "Bluray Extras/Preview 6.mkv",
        "EX - Dream (Yume).mkv",
        "[DmonHiro] Mini Toji (BD, 720p).7z",
    ];

    #[test]
    fn a_pack_of_episode_titles_is_not_condemned_by_its_extras() {
        for own in [
            &["Mini Toji: Yume"][..],
            &["Mini Toji", "Katana Maidens ~ Mini Toji"],
        ] {
            let v = run(own, &["Katana Maidens ~ Toji No Miko"], MINI_TOJI, 0);
            assert_eq!(v.as_str(), "unverifiable", "{own:?}: {v:?}");
            // With the torrent's own folder it names the series.
            let in_folder: Vec<String> = MINI_TOJI
                .iter()
                .map(|file| format!("[DmonHiro] Mini Toji (BD, 720p)/{file}"))
                .collect();
            let in_folder: Vec<&str> = in_folder.iter().map(String::as_str).collect();
            let v = run(own, &[], &in_folder, 0);
            assert_eq!(v.as_str(), "verified", "{own:?}: {v:?}");
        }
        // Another show's pack still says so in most of its files, or in
        // its folder's name.
        for files in [
            &[
                "[Group] Other Show - 01.mkv",
                "[Group] Other Show - 02.mkv",
                "Extras/01 - Interview.mkv",
            ][..],
            &[
                "Other Show/01 - Present.mkv",
                "Other Show/02 - Festival.mkv",
            ],
        ] {
            let v = run(&["Mini Toji: Yume"], &[], files, 0);
            assert_eq!(v.as_str(), "misgrab", "{files:?}: {v:?}");
        }
    }

    #[test]
    fn a_bracketed_title_of_another_show_is_still_a_misgrab() {
        let v = run(
            KOWAREMONO,
            &[],
            &["[DBD-Raws][Blue Archive the Animation][01][1080P][BDRip][HEVC-10bit][FLAC].mkv"],
            0,
        );
        assert_eq!(v.as_str(), "misgrab", "{v:?}");
    }

    #[test]
    fn a_name_spaced_unlike_the_alias_is_not_a_misgrab() {
        // Real files whose whole title is a name AniList writes as one word.
        let v = run(
            &[
                "Seitokai ni mo Ana wa Aru!",
                "Even the Student Council Has Its Holes!",
                "生徒会にも穴はある！",
                "生穴る",
                "NamaAnaru",
                "สภานักเรียนฉบับรั่ว!",
            ],
            &[],
            &["[Judas] Nama-Anaru - S01E11.mkv"],
            1,
        );
        match v {
            Verdict::Verified { matched_alias, .. } => assert_eq!(matched_alias, "NamaAnaru"),
            other => panic!("expected verified, got {other:?}"),
        }
        for file in [
            "[Erai-raws] Ao Ashi Season 2 - 03 [1080p CR WEB-DL AVC AAC][MultiSub][B0682CF9].mkv",
            "[SubsPlease] Ao Ashi S2 - 01 (1080p) [6DCF3E95].mkv",
            "[Onalrie] Ao Ashi - S02E03 [1080p WEBRip AV1].mkv",
        ] {
            let v = run(
                &["Aoashi 2nd Season", "Aoashi Season 2", "アオアシ 第2期"],
                &["Aoashi", "アオアシ"],
                &[file],
                2,
            );
            assert_eq!(v.as_str(), "verified", "{file}: {v:?}");
        }
        // One word of a longer title: related, not a match.
        let v = run(
            &["Let's Go Kaikigumi", "Let's go KAIKIGUMI"],
            &[],
            &["[Judas] Kaiki-gumi - S01E01.mkv"],
            1,
        );
        assert_eq!(v.as_str(), "unverifiable", "{v:?}");
        // The file writes as one what the alias writes apart.
        let v = run(
            &["HUNTER×HUNTER: Phantom Rouge"],
            &[],
            &["[Group] HunterxHunter PhantomRouge - 01 [1080p].mkv"],
            0,
        );
        assert_eq!(v.as_str(), "unverifiable", "{v:?}");
    }

    #[test]
    fn words_joined_by_chance_do_not_spare_another_show() {
        for (own, file) in [
            // "Season 2" in the file is no word of the name.
            (
                "Kowaremono Season2",
                "[Group] Grisaia Phantom Trigger Season 2 - 01 [1080p].mkv",
            ),
            (
                "Kowaremono TheAnimation",
                "[Group] Grisaia Phantom Trigger The Animation - 01 [1080p].mkv",
            ),
            (
                "Togainu no Chi",
                "[Group] Senpai wa Otokonoko - Ame Nochi Hare - 01 [1080p].mkv",
            ),
        ] {
            let v = run(&[own], &[], &[file], 0);
            assert!(v.is_misgrab(), "{own} / {file}: {v:?}");
        }
    }

    #[test]
    fn grisaia_pack_against_kowaremono_aliases_is_misgrab() {
        // A Grisaia Phantom Trigger pack, its files named with the words of
        // the release's title.
        let v = run(
            KOWAREMONO,
            &[
                "Kowaremono THE ANIMATION",
                "Kowaremono: Risa PLUS THE ANIMATION",
            ],
            &[
                "[Group] Grisaia Phantom Trigger The Animation/[Group] Grisaia Phantom Trigger The Animation - 01 (BD 1920p x.264-10Bit Flac) [2E112DAF].mkv",
                "[Group] Grisaia Phantom Trigger The Animation/[Group] Grisaia Phantom Trigger The Animation - 02 (BD 1920p x.264-10Bit Flac) [02964F5A].mkv",
            ],
            0,
        );
        match v {
            Verdict::Misgrab { sample, .. } => assert_eq!(sample.len(), 2),
            other => panic!("expected misgrab, got {other:?}"),
        }
    }

    #[test]
    fn legit_pack_with_titled_files_is_verified() {
        let v = run(
            KOWAREMONO,
            &[],
            &[
                "[Group] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01 (BDRip 1080p HEVC AAC).mkv",
            ],
            0,
        );
        assert!(matches!(v, Verdict::Verified { .. }), "{v:?}");
    }

    #[test]
    fn generic_filenames_inside_titled_folder_are_verified() {
        let v = run(
            &["Sousou no Frieren"],
            &[],
            &[
                "[Group] Sousou no Frieren (BD 1080p)/01.mkv",
                "[Group] Sousou no Frieren (BD 1080p)/02.mkv",
                "[Group] Sousou no Frieren (BD 1080p)/fonts/readme.txt",
            ],
            0,
        );
        assert!(matches!(v, Verdict::Verified { .. }), "{v:?}");
    }

    #[test]
    fn file_named_only_in_another_script_is_unverifiable_not_misgrab() {
        // A correct BLEACH release from a Chinese raw group, named only in
        // Chinese: it shares no token with any alias and must not be
        // condemned.
        let bleach = &[
            "BLEACH: Thousand-Year Blood War - The Conflict",
            "Bleach: Sennen Kessen-hen - Soukoku-tan",
            "BLEACH 千年血戦篇-相剋譚-",
        ];
        let v = run(
            bleach,
            &[],
            &["[Group] 死神 千年血战篇 - 01 (B-Global 3840x2160 HEVC AAC MKV) [9C7F9E70].mkv"],
            0,
        );
        assert!(matches!(v, Verdict::Unverifiable { .. }), "{v:?}");
        // The same file with the romaji title alongside verifies.
        let v = run(
            bleach,
            &[],
            &[
                "[Group] 死神 千年血战篇 / Bleach - Sennen Kessen-hen - 01 (B-Global 3840x2160 HEVC AAC MKV).mkv",
            ],
            0,
        );
        assert!(matches!(v, Verdict::Verified { .. }), "{v:?}");
        // A Latin-named wrong series is still a misgrab.
        let v = run(
            bleach,
            &[],
            &["Grisaia.Phantom.Trigger.S01E01.1080p.WEB-DL-VARYG.mkv"],
            0,
        );
        assert!(matches!(v, Verdict::Misgrab { .. }), "{v:?}");
    }

    #[test]
    fn a_disc_packs_labels_do_not_name_another_show() {
        // A real volume (nyaa.si/view/1842675), its videos only. Everything
        // but the labels is Chinese.
        const ROOT: &str =
            "[DBD-Raws][葬送的芙莉莲][21-24TV][BOX6][1080P][BDRip][HEVC-10bit][FLAC][MKV]";
        let frieren = &[
            "Sousou no Frieren",
            "Frieren: Beyond Journey's End",
            "葬送のフリーレン",
            "Frieren at the Funeral",
        ];
        let related = &[
            "Sousou no Frieren: ●● no Mahou",
            "Sousou no Frieren 2nd Season",
        ];
        let files = [
            "PV/[DBD-Raws][葬送的芙莉莲][PV][25][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "PV/[DBD-Raws][葬送的芙莉莲][PV][26][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "PV/[DBD-Raws][葬送的芙莉莲][PV][27][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "PV/[DBD-Raws][葬送的芙莉莲][PV][28][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "PV/[DBD-Raws][葬送的芙莉莲][PV][29][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "menu/[DBD-Raws][葬送的芙莉莲][menu][06][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "～●●的魔法/[DBD-Raws][葬送的芙莉莲][～●●的魔法][09][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "～●●的魔法/[DBD-Raws][葬送的芙莉莲][～●●的魔法][10][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "[DBD-Raws][葬送的芙莉莲][21][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "[DBD-Raws][葬送的芙莉莲][22][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "[DBD-Raws][葬送的芙莉莲][23][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            "[DBD-Raws][葬送的芙莉莲][24][1080P][BDRip][HEVC-10bit][FLACx2].mkv",
        ]
        .map(|file| format!("{ROOT}/{file}"));
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let v = run(frieren, related, &files, 1);
        assert!(matches!(v, Verdict::Unverifiable { .. }), "{v:?}");

        // The same labels around another show's name spare nothing.
        let v = run(
            frieren,
            related,
            &[
                "[Group][Grisaia Phantom Trigger][01-12TV][1080P]/menu/[Group][Grisaia Phantom Trigger][menu][06][1080P].mkv",
                "[Group][Grisaia Phantom Trigger][01-12TV][1080P]/[Group][Grisaia Phantom Trigger][01][1080P].mkv",
            ],
            1,
        );
        assert!(matches!(v, Verdict::Misgrab { .. }), "{v:?}");
    }

    #[test]
    fn a_label_word_in_the_shows_own_name_still_names_it() {
        let v = run(
            &[
                "Emiya-san Chi no Kyou no Gohan",
                "Today's Menu for the Emiya Family",
            ],
            &[],
            &["[Group][Emiya Menu][01][1080P].mkv"],
            0,
        );
        assert!(!v.is_misgrab(), "{v:?}");
    }

    #[test]
    fn numeric_title_batch_with_descriptor_words_is_unverifiable_not_misgrab() {
        // EMBER's "86" batch: the only word naming the series is a number,
        // which the tokenizer drops, and the rest is descriptors, the group
        // and episode titles. Those are no claim to be another show.
        let eighty_six = &["86 EIGHTY-SIX", "86: Eighty Six", "86－エイティシックス－"];
        let files = &[
            "86 S01+SP 1080p Dual Audio BDRip 10 bits DD+ x265-EMBER/86 S01P02+SP 1080p Dual Audio BDRip 10 bits DD+ x265-EMBER/S01E21-All That's Left [B97854B3].mkv",
            "86 S01+SP 1080p Dual Audio BDRip 10 bits DD+ x265-EMBER/86 S01P01 1080p Dual Audio BDRip 10 bits DD+ x265-EMBER/S01E01-Undertaker [1A2B3C4D].mkv",
        ];
        let v = run(eighty_six, &[], files, 0);
        assert!(!matches!(v, Verdict::Misgrab { .. }), "{v:?}");
        // The same layout under a different series name is still a misgrab.
        let v = run(
            eighty_six,
            &[],
            &[
                "Grisaia Phantom Trigger S01 1080p Dual Audio BDRip x265-EMBER/S01E01-Mothers Cradle [1A2B3C4D].mkv",
            ],
            0,
        );
        assert!(matches!(v, Verdict::Misgrab { .. }), "{v:?}");
    }

    #[test]
    fn terse_single_file_without_signal_is_unverifiable() {
        let v = run(&["Kimetsu no Yaiba"], &[], &["KnY - 01.mkv"], 0);
        assert_eq!(
            v,
            Verdict::Unverifiable {
                reason: "file names carry no title to check"
            }
        );
        let v = run(&["Kimetsu no Yaiba"], &[], &["S01E01.mkv"], 0);
        assert!(matches!(v, Verdict::Unverifiable { .. }), "{v:?}");
    }

    #[test]
    fn sibling_subtitle_files_are_verified() {
        // A JoJo pack whose files name the arc, not the root title.
        let v = run(
            &["JoJo no Kimyou na Bouken", "JoJo's Bizarre Adventure"],
            &["JoJo's Bizarre Adventure: Stardust Crusaders"],
            &["[Group] Stardust Crusaders - 01 (1080p).mkv"],
            0,
        );
        assert!(matches!(v, Verdict::Verified { .. }), "{v:?}");
    }

    #[test]
    fn abbreviated_filenames_sharing_a_title_word_are_unverifiable() {
        // Fansub abbreviations share a word with the title without
        // matching it. Related enough that removal would be wrong.
        let v = run(
            &["JoJo's Bizarre Adventure: Stardust Crusaders"],
            &["JoJo's Bizarre Adventure: Stardust Crusaders - Egypt-hen"],
            &["[Group] JoJo Stardust - 01 [720p].mkv"],
            0,
        );
        assert_eq!(
            v,
            Verdict::Unverifiable {
                reason: "file names share words with the series but do not match it"
            }
        );
        // Sharing only generic words is not sharing.
        let v = run(
            &["Kowaremono: Risa THE ANIMATION"],
            &[],
            &["[G] Grisaia Phantom Trigger The Animation - 01.mkv"],
            0,
        );
        assert!(v.is_misgrab(), "{v:?}");
        // "Persona 5" leaves one content token, below the signal floor:
        // unverifiable, not a misgrab.
        let v = run(
            &["Kowaremono: Risa THE ANIMATION"],
            &[],
            &["[G] Persona 5 The Animation - 01.mkv"],
            0,
        );
        assert!(matches!(v, Verdict::Unverifiable { .. }), "{v:?}");
    }

    #[test]
    fn one_matching_file_verifies_a_mixed_pack() {
        let v = run(
            &["Sousou no Frieren"],
            &[],
            &[
                "[Group] Something Else Entirely - 01.mkv",
                "[Group] Sousou no Frieren - 01.mkv",
            ],
            0,
        );
        assert!(matches!(v, Verdict::Verified { .. }), "{v:?}");
    }

    #[test]
    fn multi_episode_file_names_the_series() {
        // A range in the episode slot is structural, not a title word, in
        // both the dash and the SxxExx shapes.
        let v = run(
            &["Magi: Sinbad no Bouken"],
            &[],
            &["[Cleo]Magi_Sinbad_no_Bouken_-_12-13_(Dual Audio_10bit_1080p_x265).mkv"],
            0,
        );
        assert!(matches!(v, Verdict::Verified { .. }), "{v:?}");
        let v = run(
            &["Sousou no Frieren"],
            &[],
            &["Sousou no Frieren - S01E05-E06 - Two Titles.mkv"],
            0,
        );
        assert!(matches!(v, Verdict::Verified { .. }), "{v:?}");
        // The range alone carries no title signal for another show.
        let v = run(
            &["Sousou no Frieren"],
            &[],
            &["Something Else - 05-06 [1080p].mkv"],
            0,
        );
        assert!(matches!(v, Verdict::Misgrab { .. }), "{v:?}");
    }

    #[test]
    fn no_media_files_is_unverifiable() {
        let v = run(&["Sousou no Frieren"], &[], &["readme.txt", "cover.jpg"], 0);
        assert_eq!(
            v,
            Verdict::Unverifiable {
                reason: "no media files in the download"
            }
        );
    }

    #[test]
    fn content_tokens_strip_episode_resolution_codec_and_crc() {
        let normalized = normalize_path(
            "[Group] Grisaia Phantom Trigger The Animation - 02 (BD 1920p x.264-10Bit Flac) [02964F5A].mkv",
        );
        let tokens = content_tokens(&normalized);
        let mut got: Vec<&str> = tokens.iter().map(|s| s.as_str()).collect();
        got.sort_unstable();
        assert_eq!(got, vec!["grisaia", "phantom", "trigger"]);
        assert!(
            !content_tokens(&normalize_path(
                "S01E07 v2 1080p 10bit 1920x1080 deadbeef.mkv"
            ))
            .iter()
            .any(|_| true)
        );
    }

    #[test]
    fn season_mismatch_is_a_note_not_a_verdict() {
        let v = run(
            &["Sousou no Frieren"],
            &[],
            &["[Group] Sousou no Frieren S03E01 (1080p).mkv"],
            1,
        );
        match v {
            Verdict::Verified { notes, .. } => {
                assert_eq!(notes.len(), 1, "{notes:?}");
                assert!(notes[0].starts_with("season mismatch"), "{notes:?}");
            }
            other => panic!("expected verified with a note, got {other:?}"),
        }
    }

    #[test]
    fn detail_records_sample_and_reason() {
        let files = strs(&[
            "[G] Other Show - 01.mkv",
            "[G] Other Show - 02.mkv",
            "[G] Other Show - 03.mkv",
            "[G] Other Show - 04.mkv",
            "[G] Other Show - 05.mkv",
            "[G] Other Show - 06.mkv",
            "readme.txt",
        ]);
        let v = assess(&VerdictInput {
            own_aliases: &strs(&["Sousou no Frieren"]),
            sibling_aliases: &[],
            filenames: &files,
            expected_season: 0,
            franchise_names: &[],
            franchise: None,
        });
        let d = v.detail(&files);
        assert_eq!(v.as_str(), "misgrab");
        assert_eq!(d.files.len(), SAMPLE_LIMIT);
        assert!(d.matched.is_none());
        assert!(d.reason.contains("no media file names"));
        let json = serde_json::to_string(&d).unwrap();
        let back: VerificationDetail = serde_json::from_str(&json).unwrap();
        assert_eq!(back.files, d.files);
    }

    mod identity {
        use super::*;
        use crate::services::identify::{Franchise, FranchiseGraph, GraphEdge, GraphNode};

        fn node(id: i64, romaji: &str, english: &str, episodes: i32, year: i32) -> GraphNode {
            GraphNode {
                id,
                title_romaji: romaji.to_string(),
                title_english: english.to_string(),
                format: "TV".to_string(),
                episodes: Some(episodes),
                season_year: Some(year),
                ..GraphNode::default()
            }
        }

        fn franchise(nodes: Vec<GraphNode>, target: i64) -> Franchise {
            let edges = nodes
                .windows(2)
                .map(|w| GraphEdge {
                    from: w[1].id,
                    to: w[0].id,
                    relation: "PREQUEL".to_string(),
                })
                .collect();
            FranchiseGraph {
                nodes,
                edges,
                ..FranchiseGraph::default()
            }
            .build(target, &[])
            .unwrap()
        }

        fn judge(own: &[&str], files: &[&str], franchise: Option<&Franchise>) -> Verdict {
            assess(&VerdictInput {
                own_aliases: &strs(own),
                sibling_aliases: &[],
                filenames: &strs(files),
                expected_season: 0,
                franchise_names: &[],
                franchise,
            })
        }

        fn kny() -> Franchise {
            franchise(
                vec![
                    node(
                        1,
                        "Kimetsu no Yaiba",
                        "Demon Slayer: Kimetsu no Yaiba",
                        26,
                        2019,
                    ),
                    node(
                        2,
                        "Kimetsu no Yaiba: Yuukaku-hen",
                        "Demon Slayer: Kimetsu no Yaiba Entertainment District Arc",
                        11,
                        2021,
                    ),
                ],
                2,
            )
        }

        fn jjk() -> Franchise {
            franchise(
                vec![
                    node(1, "Jujutsu Kaisen", "", 24, 2020),
                    node(2, "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen", "", 12, 2026),
                ],
                1,
            )
        }

        #[test]
        fn a_file_the_franchise_reads_as_the_series_is_no_misgrab() {
            // The aliases the verdict holds lack the English title the
            // franchise knows (a detail from a fallback provider).
            let own = ["Kimetsu no Yaiba: Yuukaku-hen"];
            let files = ["[G] Demon Slayer Entertainment District Arc - 05 [1080p].mkv"];
            assert!(judge(&own, &files, None).is_misgrab());
            assert_eq!(
                judge(&own, &files, Some(&kny())),
                Verdict::Unverifiable {
                    reason: "a file names an entry of the series' franchise"
                }
            );
        }

        #[test]
        fn a_grab_whose_files_are_another_entrys_is_no_longer_verified() {
            let own = ["Jujutsu Kaisen"];
            let files = [
                "[G] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 06 (1080p).mkv",
                "[G] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 07 (1080p).mkv",
            ];
            assert_eq!(judge(&own, &files, None).as_str(), "verified");
            assert_eq!(judge(&own, &files, Some(&jjk())).as_str(), "unverifiable");
            // One file of the series' own keeps the grab verified.
            let mixed = [files[0], "[G] Jujutsu Kaisen - 06 (1080p).mkv"];
            assert_eq!(judge(&own, &mixed, Some(&jjk())).as_str(), "verified");
        }

        #[test]
        fn the_franchise_never_makes_a_misgrab() {
            // Files that are another entry's, and no alias words: whatever
            // identify says, the names alone decide a misgrab.
            let own = ["Jujutsu Kaisen"];
            for files in [
                &["[G] Totally Different Show - 01.mkv"][..],
                &["[G] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 06.mkv"][..],
                &["01.mkv", "02.mkv"][..],
            ] {
                let without = judge(&own, files, None);
                let with = judge(&own, files, Some(&jjk()));
                assert!(
                    !with.is_misgrab() || without.is_misgrab(),
                    "{files:?}: {without:?} -> {with:?}"
                );
            }
        }
    }
}
