//! Title and file-name helpers for search and pack narrowing: a target's
//! season and part number, its subtitle, picking a pack's wanted files,
//! and media-file detection.

use std::sync::LazyLock;

use regex_lite::Regex;

use crate::services::anilist::AnimeDetail;
use crate::services::release_title;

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

/// The indices of a pack's files that belong to the target, or `None`
/// when it can't be narrowed (keeping everything beats skipping the one
/// file wanted).
///
/// Tried in order: the part number ([`extract_part_number`]: files whose
/// episodes hold it), then the target's own subtitle
/// ([`extract_season_subtitle`]: "Stardust Crusaders" in a JoJo pack).
/// Non-media files are ignored, and a selection past the target's episode
/// count (`within_episode_slack`) is refused.
///
/// A franchise root with no subtitle of its own (JoJo S1) is deliberately
/// not narrowed: pack sibling detection downloads the whole pack and adds
/// the siblings instead, which doesn't depend on AniList listing every
/// sibling.
pub fn pick_wanted_file_indices(filenames: &[String], detail: &AnimeDetail) -> Option<Vec<usize>> {
    if let Some(part) = extract_part_number(detail)
        && let Some(ids) = pick_by_part_number(filenames, part, detail)
    {
        return Some(ids);
    }
    if let Some(subtitle) = extract_season_subtitle(detail)
        && let Some(ids) = pick_by_subtitle_include(filenames, &subtitle, detail)
    {
        return Some(ids);
    }
    None
}

/// The files whose episode number is the target's part number.
///
/// Assumes one part is one episode number (smol's Kizumonogatari I/II/III
/// as S09E01-E03); a part spread over several files picks wrong. `None`
/// when nothing matches, everything matches, or the match set is past the
/// target's episode count.
fn pick_by_part_number(
    filenames: &[String],
    part: i32,
    detail: &AnimeDetail,
) -> Option<Vec<usize>> {
    // Only for entries of a few episodes (each part one film). A season
    // titled with a numeral ("Mob Psycho 100 III") would otherwise narrow
    // its own 12-episode batch to episode 3.
    const MAX_EPISODES_FOR_PART_NARROWING: i32 = 3;
    if detail.effective_episode_count() > MAX_EPISODES_FOR_PART_NARROWING {
        return None;
    }

    let mut matches: Vec<usize> = Vec::new();
    let mut media_count = 0usize;
    for (idx, name) in filenames.iter().enumerate() {
        if !is_media_filename(name) {
            continue;
        }
        media_count += 1;
        let base = name.rsplit('/').next().unwrap_or(name);
        if release_title::parse(base)
            .release_episodes()
            .contains(&part)
        {
            matches.push(idx);
        }
    }
    if matches.is_empty() || matches.len() >= media_count {
        return None;
    }
    if !within_expected_episode_count(matches.len(), detail) {
        return None;
    }
    Some(matches)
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

fn pick_by_subtitle_include(
    filenames: &[String],
    subtitle: &str,
    detail: &AnimeDetail,
) -> Option<Vec<usize>> {
    let needle = normalize_subtitle(subtitle);
    if needle.is_empty() {
        return None;
    }
    let mut matches: Vec<usize> = Vec::new();
    let mut media_count = 0usize;
    for (idx, name) in filenames.iter().enumerate() {
        if !is_media_filename(name) {
            continue;
        }
        media_count += 1;
        if normalize_subtitle(name).contains(&needle) {
            matches.push(idx);
        }
    }
    if matches.is_empty() || matches.len() >= media_count {
        return None;
    }
    if !within_expected_episode_count(matches.len(), detail) {
        return None;
    }
    Some(matches)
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

pub(super) fn trailing_subtitle_of(title: &str) -> Option<String> {
    // A colon needs a space after it, so "Re:Zero" stays whole.
    let normalized = title
        .replace(['–', '—'], "|")
        .replace(": ", "|")
        .replace('：', "|")
        .replace(" - ", "|");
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
}
