//! Subtitles imported next to the episode they belong to (Sonarr's
//! "Import Extra Files").
//!
//! A subtitle is written as `<episode file stem>[.N][.<lang>][.<tags>].<ext>`
//! with the video's file operation, so the recycle bin's `<stem>.`
//! companion sweep retires it with the video. The scanner never reads
//! these and nothing is recorded in the database.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::services::media;
use crate::services::release_title::SeriesAnchors;

/// The default for `config.extra_file_extensions`: SubRip and the
/// ASS/SSA styled subtitles fansub groups ship.
pub const DEFAULT_EXTRA_FILE_EXTENSIONS: &str = "srt,ass";

/// Below this many videos in the download a subtitle that matches no
/// video by name still belongs to the one video there.
const SINGLE_VIDEO_FALLBACK_MAX: usize = 1;

/// How deep under the video's folder subtitles are looked for: a
/// pack's `Subs/` subfolder, and one level below it.
const MAX_DEPTH: u32 = 2;

/// Lowercase, dot-less, deduplicated extensions from the comma list
/// the settings page stores.
pub fn parse_extensions(list: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in list.split(',') {
        let ext = raw.trim().trim_start_matches('.').to_ascii_lowercase();
        if ext.is_empty() || ext.contains(['/', '\\']) || out.contains(&ext) {
            continue;
        }
        // A video extension here would copy the pack's other episodes
        // into the season folder as phantom files.
        if super::is_video_file(&format!("x.{ext}")) {
            continue;
        }
        out.push(ext);
    }
    out
}

/// What one video's subtitle import did.
#[derive(Debug, Default)]
pub struct ExtrasReport {
    /// Destinations written.
    pub imported: Vec<PathBuf>,
    /// Matching files left alone because the destination already existed.
    pub skipped: usize,
    /// `source: error` lines.
    pub errors: Vec<String>,
}

/// Two-letter code for a language token in a subtitle file name, or
/// `None` for anything that is not a language.
fn language_code(token: &str) -> Option<&'static str> {
    Some(match token {
        "en" | "eng" | "english" => "en",
        "ja" | "jp" | "jpn" | "japanese" => "ja",
        "es" | "spa" | "spanish" | "es-la" | "es-es" | "es-419" | "lat" | "latino" => "es",
        "pt" | "por" | "portuguese" | "pt-br" | "pt-pt" | "ptbr" | "brazilian" => "pt",
        "fr" | "fre" | "fra" | "french" => "fr",
        "de" | "ger" | "deu" | "german" => "de",
        "it" | "ita" | "italian" => "it",
        "ru" | "rus" | "russian" => "ru",
        "ar" | "ara" | "arabic" => "ar",
        "zh" | "chi" | "zho" | "chinese" | "zh-cn" | "zh-tw" | "zh-hans" | "zh-hant" => "zh",
        "ko" | "kor" | "korean" => "ko",
        "nl" | "dut" | "nld" | "dutch" => "nl",
        "pl" | "pol" | "polish" => "pl",
        "tr" | "tur" | "turkish" => "tr",
        "id" | "ind" | "indonesian" => "id",
        "th" | "tha" | "thai" => "th",
        "vi" | "vie" | "vietnamese" => "vi",
        "sv" | "swe" | "swedish" => "sv",
        "da" | "dan" | "danish" => "da",
        "fi" | "fin" | "finnish" => "fi",
        "hu" | "hun" | "hungarian" => "hu",
        "cs" | "cze" | "ces" | "czech" => "cs",
        "el" | "gre" | "ell" | "greek" => "el",
        "he" | "heb" | "hebrew" => "he",
        "ms" | "may" | "msa" | "malay" => "ms",
        "ro" | "rum" | "ron" | "romanian" => "ro",
        "uk" | "ukr" | "ukrainian" => "uk",
        "hin" | "hindi" => "hi",
        "fil" | "tgl" | "filipino" | "tagalog" => "fil",
        _ => return None,
    })
}

/// Tags that ride along after the language: forced, hearing-impaired
/// (`sdh`, `cc`, and Bazarr's / Plex's `hi`, which is therefore not
/// Hindi here).
fn is_subtitle_tag(token: &str) -> bool {
    matches!(token, "forced" | "sdh" | "cc" | "hi")
}

/// Language and tags read from the end of a subtitle's name, after
/// the video's own name when it carries it: `Show - 01.eng.forced.srt`
/// next to `Show - 01.mkv` reads `en` + `forced`. Only the trailing
/// tokens count, tags first and then one language, so a word inside a
/// title (`De Profundis`, the romaji `no`) is never read as one.
fn language_and_tags(subtitle_stem: &str, video_stem: &str) -> (Option<&'static str>, Vec<String>) {
    let lower = subtitle_stem.to_ascii_lowercase();
    let video_lower = video_stem.to_ascii_lowercase();
    let tail: &str = if !video_lower.is_empty() && lower.starts_with(&video_lower) {
        &lower[video_lower.len()..]
    } else {
        &lower
    };
    let tokens: Vec<&str> = tail
        .split(['.', '_', ' ', '[', ']', '(', ')'])
        .filter(|t| !t.is_empty())
        .collect();
    let mut tags: Vec<String> = Vec::new();
    let mut language = None;
    for token in tokens.iter().rev() {
        if is_subtitle_tag(token) {
            if !tags.iter().any(|t| t == token) {
                tags.insert(0, token.to_string());
            }
            continue;
        }
        language = language_code(token);
        break;
    }
    (language, tags)
}

/// Files under `dir` (up to [`MAX_DEPTH`]) with one of `extensions`,
/// for a download whose client gave no file list. Symlinks are not
/// followed: the walk stays inside the download.
pub fn walk_extras(dir: &Path, extensions: &[String]) -> Vec<PathBuf> {
    fn recurse(cur: &Path, depth: u32, extensions: &[String], out: &mut Vec<PathBuf>) {
        if depth > MAX_DEPTH {
            return;
        }
        let Ok(entries) = std::fs::read_dir(cur) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                recurse(&path, depth + 1, extensions, out);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .is_some_and(|e| extensions.contains(&e))
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    recurse(dir, 0, extensions, &mut out);
    out.sort();
    out
}

/// The lowercase name a subtitle is compared by.
fn stem_of(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// True when `name` (a file stem or a folder name) carries the video's:
/// it is the video's stem or starts with it followed by a separator
/// (`.en`, ` [CC]`). A bare prefix would let `Show - 01` claim
/// `Show - 010.en.ass`.
fn carries_name(name: &str, video_stem: &str) -> bool {
    !video_stem.is_empty()
        && name
            .strip_prefix(video_stem)
            .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()))
}

/// How many folders the paths of two files share, from the top.
fn folders_shared(a: &Path, b: &Path) -> usize {
    a.components()
        .zip(b.components())
        .take_while(|(a, b)| a == b)
        .count()
}

/// The subtitle files among `candidates` (the download's own files
/// with a wanted extension) that belong to `video_src`: by the video
/// name the file carries, or its parent folder (a pack's
/// `Subs/<episode>/`), by the episode either one numbers, or, when
/// nothing matched and the download holds at most one video, all of
/// them. `video_span` is the span the video's own name parsed to with
/// `anchors`, the names of its series; `videos` are the full paths of the
/// download's videos, this one included.
///
/// A name is asked before a number, because one number is several
/// videos' in a pack: `[SP01]`, `[01]` and the next season's `S2 [01]`
/// all read as 1. Of videos with one name (`Season 1/01.mkv`,
/// `Season 2/01.mkv`) the nearest takes the subtitle.
pub fn find_subtitles(
    video_src: &Path,
    video_span: Option<media::EpisodeSpan>,
    anchors: &SeriesAnchors,
    candidates: &[PathBuf],
    videos: &[&Path],
) -> Vec<PathBuf> {
    let video_stem = stem_of(video_src);
    let video_dir = video_src.parent();
    let videos: Vec<(String, &Path)> = videos.iter().map(|v| (stem_of(v), *v)).collect();
    // Whose name it is, the longest one winning (`Show - 01` begins
    // `Show - 01 OVA.ass` too). `None` when it carries no video's.
    let is_named_after_video = |name: &str, path: &Path| -> Option<bool> {
        let (named, _) = videos
            .iter()
            .filter(|(stem, _)| carries_name(name, stem))
            .max_by_key(|(stem, _)| stem.len())?;
        let nearness = folders_shared(video_src, path);
        Some(
            *named == video_stem
                && !videos.iter().any(|(stem, other)| {
                    *stem == video_stem && folders_shared(other, path) > nearness
                }),
        )
    };
    // A special by its name or by its place, as the import files it.
    let is_special =
        |span: media::EpisodeSpan, path: &Path| span.special || media::path_names_specials(path);
    let numbers_video = |name: &str, path: &Path| {
        let Some(video) = video_span else {
            return false;
        };
        media::parse_episode_span_for(name, anchors).is_some_and(|s| {
            s.first == video.first
                && s.last == video.last
                && s.season.unwrap_or(1) == video.season.unwrap_or(1)
                && is_special(s, path) == is_special(video, video_src)
        })
    };
    let mut matched: Vec<PathBuf> = candidates
        .iter()
        .filter(|p| {
            let stem = stem_of(p);
            // The parent folder names the episode (Erai-raws' Subs/
            // layout), and it is not the video's own folder.
            let folder = p
                .parent()
                .filter(|dir| Some(*dir) != video_dir)
                .and_then(|dir| dir.file_name())
                .and_then(|n| n.to_str())
                .map(str::to_ascii_lowercase);
            is_named_after_video(&stem, p)
                .or_else(|| folder.as_deref().and_then(|f| is_named_after_video(f, p)))
                .unwrap_or_else(|| {
                    numbers_video(&stem, p)
                        || folder.is_some_and(|folder| numbers_video(&folder, p))
                })
        })
        .cloned()
        .collect();
    if matched.is_empty() && videos.len() <= SINGLE_VIDEO_FALLBACK_MAX {
        matched = candidates.to_vec();
    }
    matched.sort();
    matched
}

/// Import the subtitles that belong to `video_src` next to
/// `video_dest`, named after it. `mode` is `config.post_processing_mode`;
/// the rest is [`find_subtitles`]' own.
pub async fn import_subtitles(
    mode: &str,
    video_src: &Path,
    video_dest: &Path,
    video_span: Option<media::EpisodeSpan>,
    anchors: &SeriesAnchors,
    candidates: &[PathBuf],
    videos: &[&Path],
) -> ExtrasReport {
    let mut report = ExtrasReport::default();
    if candidates.is_empty() {
        return report;
    }
    let found = find_subtitles(video_src, video_span, anchors, candidates, videos);
    if found.is_empty() {
        return report;
    }
    let Some(dest_dir) = video_dest.parent() else {
        return report;
    };
    let dest_stem = video_dest
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let src_stem = video_src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    // Group by (language, tags, extension) so several copies of the
    // same kind get a running number, the way Sonarr names them.
    struct Candidate {
        path: PathBuf,
        language: Option<&'static str>,
        tags: Vec<String>,
        ext: String,
    }
    let mut groups: HashMap<String, Vec<Candidate>> = HashMap::new();
    for path in found {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let (language, tags) = language_and_tags(&stem, &src_stem);
        let key = format!("{}|{}|{}", language.unwrap_or(""), tags.join("."), ext);
        groups.entry(key).or_default().push(Candidate {
            path,
            language,
            tags,
            ext,
        });
    }
    let mut keys: Vec<String> = groups.keys().cloned().collect();
    keys.sort();
    for key in keys {
        let entries = groups.remove(&key).unwrap_or_default();
        let multiple = entries.len() > 1;
        for (copy, candidate) in entries.into_iter().enumerate() {
            let mut suffix = String::new();
            if multiple {
                suffix.push_str(&format!(".{}", copy + 1));
            }
            if let Some(code) = candidate.language {
                suffix.push('.');
                suffix.push_str(code);
            }
            for tag in &candidate.tags {
                suffix.push('.');
                suffix.push_str(tag);
            }
            let dest = dest_dir.join(format!("{dest_stem}{suffix}.{}", candidate.ext));
            if super::name_is_taken(&dest) {
                report.skipped += 1;
                continue;
            }
            match super::do_file_op(mode, &candidate.path, &dest).await {
                Ok(()) => report.imported.push(dest),
                Err(e) => report
                    .errors
                    .push(format!("{}: {e}", candidate.path.display())),
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TV series of this name.
    fn named(name: &str) -> SeriesAnchors {
        SeriesAnchors::new(&[name])
    }

    /// What the download's `video` takes of `subtitles`, `others` being
    /// its other videos. Paths are inside the download.
    fn taken(
        anchors: &SeriesAnchors,
        video: &str,
        others: &[&str],
        subtitles: &[&str],
    ) -> Vec<String> {
        let root = Path::new("/downloads/pack");
        let candidates: Vec<PathBuf> = subtitles.iter().map(|n| root.join(n)).collect();
        let videos: Vec<PathBuf> = std::iter::once(&video)
            .chain(others)
            .map(|n| root.join(n))
            .collect();
        let videos: Vec<&Path> = videos.iter().map(PathBuf::as_path).collect();
        let span = media::parse_file_path_for(video, anchors);
        find_subtitles(&root.join(video), span, anchors, &candidates, &videos)
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().display().to_string())
            .collect()
    }

    /// The names of nyaa 1947160: both seasons in one download, a pair of
    /// subtitles for each episode and each special. `[01]`, `[SP01]` and
    /// `S2 [01]` all read as 1.
    #[test]
    fn a_subtitle_named_after_another_video_is_that_videos() {
        let show = "[Nekomoe kissaten&VCB-Studio] Kage no Jitsuryokusha ni Naritakute!";
        let tags = "[Ma10p_1080p][x265_flac]";
        let stems = [
            format!("{show} {tags}/SPs/{show} [SP01]{tags}"),
            format!("{show} {tags}/{show} [01]{tags}"),
            format!("{show} S2 {tags}/SPs/{show} S2 [SP01]{tags}"),
            format!("{show} S2 {tags}/{show} S2 [01]{tags}"),
        ];
        let videos: Vec<String> = stems.iter().map(|s| format!("{s}.mkv")).collect();
        let subtitles: Vec<String> = stems
            .iter()
            .flat_map(|s| [format!("{s}.JPSC.ass"), format!("{s}.JPTC.ass")])
            .collect();
        let videos: Vec<&str> = videos.iter().map(String::as_str).collect();
        let subtitles: Vec<&str> = subtitles.iter().map(String::as_str).collect();
        let anchors = named("Kage no Jitsuryokusha ni Naritakute!");
        for (i, stem) in stems.iter().enumerate() {
            assert_eq!(
                taken(&anchors, videos[i], &videos, &subtitles),
                [format!("{stem}.JPSC.ass"), format!("{stem}.JPTC.ass")]
            );
        }
    }

    #[test]
    fn the_longest_video_name_a_subtitle_or_its_folder_carries_decides() {
        let anchors = named("Show");
        let subtitles = [
            "Show - 01.ass",
            "Show - 01 OVA.ass",
            "Subs/Show - 01/eng.ass",
            "Subs/Show - 01 OVA/eng.ass",
        ];
        assert_eq!(
            taken(
                &anchors,
                "Show - 01.mkv",
                &["Show - 01 OVA.mkv"],
                &subtitles
            ),
            ["Show - 01.ass", "Subs/Show - 01/eng.ass"]
        );
        assert_eq!(
            taken(
                &anchors,
                "Show - 01 OVA.mkv",
                &["Show - 01.mkv"],
                &subtitles
            ),
            ["Show - 01 OVA.ass", "Subs/Show - 01 OVA/eng.ass"]
        );
    }

    #[test]
    fn of_two_videos_with_one_name_the_nearest_takes_the_subtitle() {
        let anchors = named("Show Title");
        let videos = ["Season 1/01.mkv", "Season 2/01.mkv"];
        let subtitles = [
            "Season 1/01.ass",
            "Season 1/Subs/01/eng.ass",
            "Season 2/01.ass",
            "Season 2/Subs/01.eng.ass",
        ];
        assert_eq!(
            taken(&anchors, videos[0], &videos[1..], &subtitles),
            subtitles[..2]
        );
        assert_eq!(
            taken(&anchors, videos[1], &videos[..1], &subtitles),
            subtitles[2..]
        );
        // As near to one as to the other: both keep it.
        for (video, other) in [(0, 1), (1, 0)] {
            assert_eq!(
                taken(&anchors, videos[video], &[videos[other]], &["Subs/01.ass"]),
                ["Subs/01.ass"]
            );
        }
    }

    /// No video carries these names, so the number decides, and a
    /// special's is not the episode's: by its marker, by a marker only
    /// the series' name gives away, or by its folder.
    #[test]
    fn a_specials_number_is_not_the_episodes() {
        let subtitles = [
            "SPs/Show Title [SP01].ass",
            "Specials/Show Title - 01.ass",
            "Subs/Show Title - 01.ass",
            "Subs/Show Title OAD - 01.ass",
            "Subs/Show Title - SP01/eng.ass",
        ];
        assert_eq!(
            taken(
                &named("Show Title"),
                "[Group] Show Title - 01 (1080p).mkv",
                &["[Group] Show Title - 02 (1080p).mkv"],
                &subtitles
            ),
            ["Subs/Show Title - 01.ass"]
        );
        // An OVA entry's own file takes the OVA's, not the TV episode's.
        assert_eq!(
            taken(
                &named("Show Title OVA").with_specials_as_episodes(true),
                "[Group] Show Title OVA 01 (1080p).mkv",
                &["[Group] Show Title OVA 02 (1080p).mkv"],
                &["Subs/Show Title - 01.ass", "Subs/Show Title OVA 01.ass"]
            ),
            ["Subs/Show Title OVA 01.ass"]
        );
    }

    #[test]
    fn extensions_parse_lowercase_and_dedupe() {
        assert_eq!(
            parse_extensions("srt, .ASS,ass, ,sub"),
            vec!["srt", "ass", "sub"]
        );
        assert!(parse_extensions("").is_empty());
        // A video extension never rides along.
        assert_eq!(parse_extensions("mkv,srt,mp4"), vec!["srt"]);
    }

    #[test]
    fn language_and_tags_read_the_trailing_tokens_only() {
        let (lang, tags) = language_and_tags("Show - 01.eng.forced", "Show - 01");
        assert_eq!(lang, Some("en"));
        assert_eq!(tags, vec!["forced"]);
        let (lang, tags) = language_and_tags("Show - 01", "Show - 01");
        assert_eq!(lang, None);
        assert!(tags.is_empty());
        let (lang, _) = language_and_tags("Show - 01.pt-BR", "Show - 01");
        assert_eq!(lang, Some("pt"));
        // `hi` is the hearing-impaired tag, not Hindi.
        let (lang, tags) = language_and_tags("Show - 01.en.hi", "Show - 01");
        assert_eq!(lang, Some("en"));
        assert_eq!(tags, vec!["hi"]);
        // A title word is never a language: only the trailing tokens
        // count, and a language has to sit right before the tags.
        let (lang, _) = language_and_tags("Show - 01 - De Profundis", "Show - 01");
        assert_eq!(lang, None);
        let (lang, _) = language_and_tags("Sousou no Frieren - 01 [ja]", "Frieren - 01");
        assert_eq!(lang, Some("ja"));
        let (lang, _) = language_and_tags("Sousou no Frieren - 01", "Frieren - 01");
        assert_eq!(lang, None);
        // Erai-raws' per-episode folder: the file is just the language.
        let (lang, _) = language_and_tags("eng", "[Group] Show - 01 [1080p]");
        assert_eq!(lang, Some("en"));
    }

    #[test]
    fn a_longer_episode_number_is_not_the_videos_subtitle() {
        let root = Path::new("/downloads/pack");
        let video = root.join("Show - 01.mkv");
        let span = media::parse_episode_span("show - 01.mkv");
        let candidates: Vec<PathBuf> = ["Show - 01.en.ass", "Show - 010.en.ass", "Show - 01v2.ass"]
            .iter()
            .map(|n| root.join(n))
            .collect();
        let videos = [&*video, Path::new("Show - 02.mkv")];
        let found = find_subtitles(&video, span, &named("Show"), &candidates, &videos);
        assert_eq!(
            found,
            vec![root.join("Show - 01.en.ass"), root.join("Show - 01v2.ass")]
        );
    }

    /// The video's name is read with the series' names, and so is the
    /// subtitle's: `One Piece 151 - 100 Million Man!` is 151 in both.
    #[test]
    fn a_number_in_the_episode_title_keeps_the_subtitle_with_its_video() {
        let root = Path::new("/downloads/pack");
        let anchors = SeriesAnchors::new(&["ONE PIECE"]);
        let video = root.join("[Group] One Piece 151 - 100 Million Man! (1080p).mkv");
        let span = media::parse_episode_span_for(
            "[group] one piece 151 - 100 million man! (1080p).mkv",
            &anchors,
        );
        let candidates: Vec<PathBuf> = [
            "Subs/One Piece 151 - 100 Million Man!.ass",
            "Subs/One Piece 100 - Rebel Warrior Kohza!.ass",
        ]
        .iter()
        .map(|n| root.join(n))
        .collect();
        let videos = [&*video, Path::new("[Group] One Piece 100 (1080p).mkv")];
        assert_eq!(
            find_subtitles(&video, span, &anchors, &candidates, &videos),
            [root.join("Subs/One Piece 151 - 100 Million Man!.ass")]
        );
    }

    #[test]
    fn subtitles_match_by_name_folder_or_lone_video() {
        let root = Path::new("/downloads/pack");
        let video = root.join("[Group] Show - 01 (1080p).mkv");
        let span = media::parse_episode_span("[group] show - 01 (1080p).mkv");
        let candidates: Vec<PathBuf> = [
            "[Group] Show - 01 (1080p).eng.ass",
            "Subs/[Group] Show - 01 (1080p).jpn.ass",
            "Subs/Show - 01.srt",
            "Subs/Show - 02.srt",
            // Erai-raws: a folder named after the episode.
            "Subs/[Group] Show - 01 (1080p)/eng.ass",
            "Subs/[Group] Show - 02 (1080p)/eng.ass",
            "Subs/misc.srt",
        ]
        .iter()
        .map(|n| root.join(n))
        .collect();
        // Two videos in the download: only the matching ones.
        let videos = [&*video, Path::new("[Group] Show - 02 (1080p).mkv")];
        let found = find_subtitles(&video, span, &named("Show"), &candidates, &videos);
        let names: Vec<String> = found
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "Subs/Show - 01.srt".to_string(),
                "Subs/[Group] Show - 01 (1080p)/eng.ass".to_string(),
                "Subs/[Group] Show - 01 (1080p).jpn.ass".to_string(),
                "[Group] Show - 01 (1080p).eng.ass".to_string(),
            ]
        );
        // A lone video takes everything that matched nothing.
        let lone = Path::new("/downloads/one");
        let v = lone.join("Show - 01.mkv");
        let cands = vec![lone.join("english.srt")];
        let span = media::parse_episode_span("show - 01.mkv");
        assert_eq!(
            find_subtitles(&v, span, &named("Show"), &cands, &[&v]).len(),
            1
        );
        // The walk never follows a symlink.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.srt"), b"s").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("a.srt"), dir.path().join("link.srt")).unwrap();
        let walked = walk_extras(dir.path(), &parse_extensions("srt"));
        assert_eq!(walked.len(), 1);
    }

    /// A subtitle's name can be a link to a drive that is offline, as the
    /// episode's file can.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_subtitle_does_not_replace_a_link_whose_target_is_offline() {
        let src_dir = tempfile::tempdir().unwrap();
        let dest_dir = tempfile::tempdir().unwrap();
        let video = src_dir.path().join("[Group] Show - 01 (1080p).mkv");
        std::fs::write(&video, b"v").unwrap();
        std::fs::write(src_dir.path().join("[Group] Show - 01 (1080p).ass"), b"s").unwrap();
        let dest = dest_dir.path().join("Show - S01E01 - Title.mkv");
        let link = dest_dir.path().join("Show - S01E01 - Title.ass");
        std::os::unix::fs::symlink("/mnt/offline-drive/Show - 01.ass", &link).unwrap();
        let candidates = walk_extras(src_dir.path(), &parse_extensions("ass"));
        let span = media::parse_episode_span("[group] show - 01 (1080p).mkv");
        for mode in ["hardlink", "copy", "move"] {
            let names = named("Show");
            let report =
                import_subtitles(mode, &video, &dest, span, &names, &candidates, &[&video]).await;
            assert_eq!((report.imported.len(), report.skipped), (0, 1), "{mode}");
            assert!(link.is_symlink(), "{mode}");
        }
    }

    #[tokio::test]
    async fn subtitles_are_named_after_the_episode_file_with_language_and_copy() {
        let src_dir = tempfile::tempdir().unwrap();
        let dest_dir = tempfile::tempdir().unwrap();
        let video = src_dir.path().join("[Group] Show - 01 (1080p).mkv");
        std::fs::write(&video, b"v").unwrap();
        for name in [
            "[Group] Show - 01 (1080p).eng.ass",
            "[Group] Show - 01 (1080p).eng.forced.ass",
            "[Group] Show - 01 (1080p).ass",
            "[Group] Show - 01 (1080p)[2].ass",
        ] {
            std::fs::write(src_dir.path().join(name), b"s").unwrap();
        }
        let dest = dest_dir.path().join("Show - S01E01 - Title.mkv");
        std::fs::write(&dest, b"v").unwrap();
        let candidates = walk_extras(src_dir.path(), &parse_extensions("ass"));
        let span = media::parse_episode_span("[group] show - 01 (1080p).mkv");
        let names = named("Show");
        let report =
            import_subtitles("copy", &video, &dest, span, &names, &candidates, &[&video]).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let mut written: Vec<String> = report
            .imported
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        written.sort();
        assert_eq!(
            written,
            vec![
                "Show - S01E01 - Title.1.ass".to_string(),
                "Show - S01E01 - Title.2.ass".to_string(),
                "Show - S01E01 - Title.en.ass".to_string(),
                "Show - S01E01 - Title.en.forced.ass".to_string(),
            ]
        );
        // A second pass leaves the existing files alone.
        let again =
            import_subtitles("copy", &video, &dest, span, &names, &candidates, &[&video]).await;
        assert!(again.imported.is_empty());
        assert_eq!(again.skipped, 4);
    }
}
