//! Layer 1: filename token parsing.
//!
//! Extracts source, resolution and remux info from a release title or file
//! name and emits weighted evidence. Confidence is capped at 0.95 so
//! post-download layers can correct a misnamed release:
//!
//! | Signal                                        | Confidence |
//! |-----------------------------------------------|------------|
//! | Explicit source keyword (BDRip/WEB-DL/HDTV…)  | 0.95       |
//! | DVD resolution override of BD keyword         | 0.85       |
//! | Streaming platform tag (CR/AMZN/NF/…)         | 0.90       |
//! | BD-exclusive audio codec (FLAC, TrueHD, …)    | 0.85       |
//! | Web-typical audio codec (AAC, DDP, E-AC-3)    | 0.75       |
//!
//! Evidence is folded into a verdict by [`crate::services::source::aggregate`].

use crate::services::source::{Origin, Resolution, Source, SourceEvidence, WebKind, contains_word};

const ORIGIN: Origin = Origin::Filename;

/// Output of Layer 1. `evidence` is not yet aggregated.
#[derive(Debug, Clone)]
pub struct FilenameClassification {
    pub evidence: Vec<SourceEvidence>,
    pub resolution: Resolution,
    pub is_remux: bool,
    /// A raw disc release (`BDMV`, `BD-RAW`, `BDRAW`, `BDISO`): the disc
    /// structure, not an MKV remux. A separate, higher tier than `is_remux`.
    pub is_bdmv: bool,
    /// WEB-DL vs WEBRip. A bare `WEB` leaves it `Unknown`.
    pub web_kind: WebKind,
    /// Release group from the title, for Layer 3.
    pub release_group: Option<String>,
}

impl FilenameClassification {
    pub fn empty() -> Self {
        Self {
            evidence: Vec::new(),
            resolution: Resolution::Unknown,
            is_remux: false,
            is_bdmv: false,
            web_kind: WebKind::Unknown,
            release_group: None,
        }
    }
}

/// Parse a torrent title and emit classification evidence.
///
/// Resolution and group come from `release_title`; source and audio from
/// the title's own metadata tokens (`metadata_tokens`) and a raw-title
/// keyword scan, with weighted scoring rules on top.
pub fn classify_filename(title: &str) -> FilenameClassification {
    if title.trim().is_empty() {
        return FilenameClassification::empty();
    }

    // Strip NUL bytes a corrupted feed may carry
    // (`classify_filename_parsed` requires a title without them).
    let clean = if title.contains('\0') {
        title.replace('\0', "")
    } else {
        title.to_string()
    };
    let parsed = crate::services::release_title::parse(&clean);
    classify_filename_parsed(&clean, &parsed)
}

/// [`classify_filename`] for a caller that already holds the title's
/// reading, so the title is parsed once. `parsed` must be
/// `release_title::parse(title)` of a title with no NUL byte.
pub fn classify_filename_parsed(
    clean: &str,
    parsed: &crate::services::release_title::ParsedTitle,
) -> FilenameClassification {
    let mut result = FilenameClassification::empty();
    if clean.trim().is_empty() {
        return result;
    }
    let tokens = metadata_tokens(clean);

    // ── Resolution and release group ──────────────────────────────────────
    // A height between the standard ones lands in the tier below it
    // (`540p` is the 480p tier).
    result.resolution = parsed
        .resolution
        .map(|h| Resolution::from_dimensions(0, h))
        .unwrap_or(Resolution::Unknown);
    result.release_group = parsed.group.clone();
    // The DVD override reads only a disc's own heights: `BD 540p` is a
    // downscaled BD encode in the 480p tier, not a DVD.
    let dvd_height = match parsed.resolution {
        Some(480) => Resolution::R480p,
        Some(576) => Resolution::R576p,
        _ => Resolution::Unknown,
    };

    let title_lower = clean.to_ascii_lowercase();

    // ── Remux detection ───────────────────────────────────────────────────
    // Substring, so `BDRemux` counts too.
    result.is_remux = title_lower.contains("remux");

    // ── BDMV / BD-Raw detection ───────────────────────────────────────────
    let bdmv_keyword = contains_word(&title_lower, "bdmv")
        || contains_word(&title_lower, "bd-raw")
        || contains_word(&title_lower, "bdraw")
        || contains_word(&title_lower, "bdiso");
    if bdmv_keyword {
        result.is_bdmv = true;
    }

    // ── WEB-DL vs WEBRip distinction ──────────────────────────────────────
    // Sonarr's quality definitions split WEB into these two tiers.
    if contains_word(&title_lower, "web-dl")
        || contains_word(&title_lower, "webdl")
        || contains_word(&title_lower, "web.dl")
    {
        result.web_kind = WebKind::WebDl;
    } else if contains_word(&title_lower, "webrip")
        || contains_word(&title_lower, "web-rip")
        || contains_word(&title_lower, "web.rip")
    {
        result.web_kind = WebKind::WebRip;
    }

    // ── Explicit source keyword ───────────────────────────────────────────
    // The first source keyword among the title's tokens (a bare `TV` is a
    // title word too often to count), then a raw-title scan for further
    // source tokens, which can find a second source in a multi-source title
    // for the aggregator's conflict rule.
    if let Some((src, conf, detail)) = token_words(&tokens)
        .filter(|w| {
            !matches!(
                w.to_ascii_lowercase().as_str(),
                // `R2` is a title word too (`Code Geass R2`); a bare `WEB`
                // is the fallback scan's weaker 0.85 (a title can say it).
                "tv" | "r2" | "web" | "bdmv" | "bdraw" | "bdiso" | "bd-raw"
            )
        })
        .find_map(|w| source_from_keyword(glued_source(w), dvd_height))
    {
        result
            .evidence
            .push(SourceEvidence::new(src, conf, ORIGIN, detail));
    }
    for (token, mapped_src) in SOURCE_FALLBACK_TOKENS {
        if !contains_word(&title_lower, token) {
            continue;
        }
        if result.evidence.iter().any(|e| e.source == *mapped_src) {
            continue;
        }
        // Apply the DVD-resolution override for BD-class tokens.
        let (final_src, final_conf, detail) = if *mapped_src == Source::BluRay
            && matches!(dvd_height, Resolution::R480p | Resolution::R576p)
        {
            (
                Source::Dvd,
                0.85,
                format!("{} + {} → DVD override", token, dvd_height.as_str()),
            )
        } else {
            // A bare "web" is weaker (0.85) so later layers can overrule it,
            // and one that may be a word of a name states no source.
            let bare_web = *token == "web";
            let conf = if bare_web { 0.85 } else { 0.95 };
            let detail = if bare_web && !web_is_a_source_tag(clean, parsed.series_title.as_deref())
            {
                "title word: web".to_string()
            } else {
                format!("keyword: {}", token)
            };
            (*mapped_src, conf, detail)
        };
        result
            .evidence
            .push(SourceEvidence::new(final_src, final_conf, ORIGIN, detail));
    }

    // A remux with no BD source token still means BluRay.
    if result.is_remux && !result.evidence.iter().any(|e| e.source == Source::BluRay) {
        result.evidence.push(SourceEvidence::new(
            Source::BluRay,
            0.95,
            ORIGIN,
            "Remux keyword".to_string(),
        ));
    }

    // Likewise a raw disc release ("[group] Series Vol1 BDMV").
    if result.is_bdmv && !result.evidence.iter().any(|e| e.source == Source::BluRay) {
        result.evidence.push(SourceEvidence::new(
            Source::BluRay,
            0.95,
            ORIGIN,
            "BDMV keyword".to_string(),
        ));
    }

    // ── Streaming platform tag ────────────────────────────────────────────
    if let Some(platform) = detect_platform_tag(&title_lower) {
        result.evidence.push(SourceEvidence::new(
            Source::Web,
            0.90,
            ORIGIN,
            format!("platform tag: {}", platform),
        ));
    }

    // ── Audio codec inference ─────────────────────────────────────────────
    // Every audio-codec token in the title (and part of a hyphenated one,
    // `1080p-AAC`), plus what the raw-title scan finds.
    let audio_terms: Vec<String> = token_words(&tokens).map(str::to_string).collect();
    if let Some((src, conf, detail)) = audio_signal(&audio_terms, &title_lower) {
        result
            .evidence
            .push(SourceEvidence::new(src, conf, ORIGIN, detail));
    }

    result
}

// ─────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────

/// The title's metadata-sized tokens: split on whitespace, brackets,
/// underscores, dots, commas, `+`, `|` and `/`, keeping hyphenated words
/// (`WEB-DL`, `Blu-ray`, `E-AC-3`) whole.
fn metadata_tokens(title: &str) -> Vec<String> {
    title
        .split(|c: char| c.is_whitespace() || "[](){}_.,+|/".contains(c))
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// Each token, then the parts of a hyphenated one (`DVD-480p` is
/// `DVD-480p`, `DVD`, `480p`), in title order.
fn token_words(tokens: &[String]) -> impl Iterator<Item = &str> {
    tokens.iter().flat_map(|t| {
        let parts = t
            .contains('-')
            .then(|| t.split('-').filter(|p| !p.is_empty()));
        std::iter::once(t.as_str()).chain(parts.into_iter().flatten())
    })
}

/// A source glued to a resolution (`BD1080p`, `DVD480p`) as its source word.
fn glued_source(word: &str) -> &str {
    for prefix in ["bd", "dvd"] {
        // `get` keeps a CJK token (`月面のイブ`) from being cut mid-character.
        if let (Some(head), Some(rest)) = (word.get(..prefix.len()), word.get(prefix.len()..))
            && !rest.is_empty()
            && head.eq_ignore_ascii_case(prefix)
            && !crate::services::release_title::release_fields(rest)
                .resolution
                .is_empty()
        {
            return head;
        }
    }
    word
}

/// Whether a bare `WEB` is the title's source tag: in brackets or in
/// capitals, and past the show's name (`Web Ghosts PiPoPa`). An episode
/// called `Web of Lies` is not one.
fn web_is_a_source_tag(title: &str, show_name: Option<&str>) -> bool {
    let is_web = |word: &str| word.eq_ignore_ascii_case("web");
    let boundary = |c: char| !c.is_ascii_alphabetic();
    let in_name = show_name
        .unwrap_or_default()
        .split(boundary)
        .filter(|w| is_web(w))
        .count();
    let mut depth = 0_i32;
    let mut tags = Vec::new();
    for piece in title.split_inclusive(boundary) {
        let word = piece.trim_end_matches(boundary);
        if is_web(word) {
            tags.push(depth > 0 || word == "WEB");
        }
        match piece.chars().last() {
            Some('(' | '[' | '{') => depth += 1,
            Some(')' | ']' | '}') => depth -= 1,
            _ => {}
        }
    }
    tags.into_iter().skip(in_name).any(|is_tag| is_tag)
}

/// Map one title token to a source and confidence.
///
/// A BD-class keyword with a 480p or 576p height (the NTSC / PAL DVD
/// heights) is a DVD: "BDRip 480p" usually means a DVD master shipped on BD.
fn source_from_keyword(keyword: &str, res: Resolution) -> Option<(Source, f32, String)> {
    let normalized: String = keyword
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '.')
        .collect::<String>()
        .to_ascii_lowercase();
    let (src, detail) = match normalized.as_str() {
        "bdrip" | "bluray" | "bd" | "bdremux" | "bdmv" | "bdraw" | "bdiso" => {
            (Source::BluRay, "BD keyword")
        }
        "remux" => (Source::BluRay, "Remux keyword"),
        "dvd" | "dvdrip" | "r2j" | "r2" => (Source::Dvd, "DVD keyword"),
        "webdl" | "web" | "webrip" => (Source::Web, "Web keyword"),
        "hdtv" => (Source::Hdtv, "HDTV keyword"),
        "tv" | "tvrip" | "pdtv" | "sdtv" => (Source::Tv, "TV keyword"),
        _ => return None,
    };

    if src == Source::BluRay && matches!(res, Resolution::R480p | Resolution::R576p) {
        return Some((
            Source::Dvd,
            0.85,
            format!("{} + {} → DVD override", detail, res.as_str()),
        ));
    }

    Some((src, 0.95, detail.to_string()))
}

/// Audio-based evidence. Lossless audio (FLAC, TrueHD, DTS-HD, PCM) is BD in
/// practice. DDP / E-AC-3 and AAC lean Web. Reads the title's tokens plus a
/// raw-title scan, for codecs packed into brackets.
fn audio_signal(audio_terms: &[String], title_lower: &str) -> Option<(Source, f32, String)> {
    let mut lossless_hits: Vec<&'static str> = Vec::new();
    let mut web_hits: Vec<&'static str> = Vec::new();

    for raw in audio_terms {
        classify_audio_token(raw, &mut lossless_hits, &mut web_hits);
    }

    // Raw-title fallback for codec tokens the token split didn't catch.
    for &token in LOSSLESS_TOKENS {
        if contains_word(title_lower, token) && !lossless_hits.contains(&token) {
            lossless_hits.push(token);
        }
    }
    for &token in WEB_AUDIO_TOKENS {
        if contains_word(title_lower, token) && !web_hits.contains(&token) {
            web_hits.push(token);
        }
    }

    if !lossless_hits.is_empty() {
        Some((
            Source::BluRay,
            0.85,
            format!("lossless audio ({})", lossless_hits.join(", ")),
        ))
    } else if !web_hits.is_empty() {
        Some((
            Source::Web,
            0.75,
            format!("web audio ({})", web_hits.join(", ")),
        ))
    } else {
        None
    }
}

fn classify_audio_token(raw: &str, lossless: &mut Vec<&'static str>, web: &mut Vec<&'static str>) {
    let normalized: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '.' && *c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    match normalized.as_str() {
        "flac" => push_unique(lossless, "flac"),
        "truehd" => push_unique(lossless, "truehd"),
        "dtshd" | "dtshdma" | "dtshdhra" => push_unique(lossless, "dts-hd"),
        "pcm" | "lpcm" => push_unique(lossless, "pcm"),
        "ddp" | "ddp51" | "ddp71" | "eac3" | "dd+" => push_unique(web, "ddp"),
        "aac" => push_unique(web, "aac"),
        _ => {}
    }
}

fn push_unique(list: &mut Vec<&'static str>, item: &'static str) {
    if !list.contains(&item) {
        list.push(item);
    }
}

const LOSSLESS_TOKENS: &[&str] = &["flac", "truehd", "dts-hd", "dtshd", "pcm", "lpcm"];
const WEB_AUDIO_TOKENS: &[&str] = &["ddp", "eac3", "e-ac-3"];

/// Raw-title fallback for source keywords the token scan leaves out or
/// misses (a bare `WEB`, `PDTV`, `SDTV`). Contributes only for a source not
/// already emitted.
const SOURCE_FALLBACK_TOKENS: &[(&str, Source)] = &[
    // BDMV / BD-RAW have their own `is_bdmv` evidence.
    ("bdrip", Source::BluRay),
    ("bdremux", Source::BluRay),
    ("bluray", Source::BluRay),
    ("blu-ray", Source::BluRay),
    // The bare "web" catches "(WEB 1080p AV1 EAC-3)" at the weaker 0.85.
    ("web-dl", Source::Web),
    ("webrip", Source::Web),
    ("webdl", Source::Web),
    ("web", Source::Web),
    // DVD variants
    ("dvdrip", Source::Dvd),
    // HDTV
    ("hdtv", Source::Hdtv),
    // OTA TV broadcast variants
    ("pdtv", Source::Tv),
    ("sdtv", Source::Tv),
    ("tvrip", Source::Tv),
];

/// Detect streaming-platform tags in a lowercased title.
///
/// Whole words only, so "nf" matches "[NF]" but not "wolf". The first match
/// is the one logged.
fn detect_platform_tag(title_lower: &str) -> Option<&'static str> {
    PLATFORM_TAGS
        .iter()
        .find(|tag| contains_word(title_lower, tag))
        .copied()
}

const PLATFORM_TAGS: &[&str] = &[
    "crunchyroll",
    "cr",
    "amazon",
    "amzn",
    "disney+",
    "disney",
    "dsnp",
    "hidive",
    "hidi",
    "netflix",
    "nf",
    "funimation",
    "funi",
    "hmax",
    "appletv",
    "atvp",
    "adn",
];

// ─────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::source::aggregate;

    /// Layer 1 then the aggregator.
    fn classify(title: &str) -> (Source, Resolution, bool) {
        let res = classify_filename(title);
        let mut result = aggregate(&res.evidence);
        result.resolution = res.resolution;
        result.is_remux = res.is_remux;
        (result.source, result.resolution, result.is_remux)
    }

    // ── Realistic release titles ─────────────────────────────────────────

    #[test]
    fn subsplease_has_no_layer1_evidence() {
        // No platform tag or source keyword. Layer 3 (group table) has them.
        let fc = classify_filename(
            "[SubsPlease] Sora wa Akai Kawa no Hotori - 17 (1080p) [0113A1E2].mkv",
        );
        assert_eq!(fc.resolution, Resolution::R1080p);
        assert_eq!(fc.release_group.as_deref(), Some("SubsPlease"));
        assert!(
            fc.evidence.is_empty(),
            "expected no evidence for SubsPlease, got {:?}",
            fc.evidence
        );
    }

    #[test]
    fn erai_raws_cr_tag_classifies_as_web() {
        let title = "[Erai-raws] Sousou no Frieren 2nd Season - 06 [1080p CR WEB-DL AVC AAC][MultiSub][7D1A6110]";
        assert!(
            classify_filename(title)
                .evidence
                .iter()
                .any(|e| e.source == Source::Web && e.detail == "platform tag: cr"),
            "expected the CR platform tag as Web evidence"
        );
        let (src, res, _) = classify(title);
        assert_eq!(src, Source::Web);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn explicit_bdrip_classifies_as_bluray() {
        let (src, res, _) =
            classify("[Beatrice-Raws] Maomao no Hitorigoto 01 [BDRip 1920x1080 HEVC TrueHD].mkv");
        assert_eq!(src, Source::BluRay);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn explicit_web_dl_classifies_as_web() {
        let (src, res, _) = classify("Sousou.no.Frieren.S01E01.1080p.WEB-DL.DDP5.1.H.264-NTb.mkv");
        assert_eq!(src, Source::Web);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn bare_web_in_parens_classifies_as_web() {
        // A bare space-separated WEB inside parens is Web evidence.
        let (src, res, _) = classify(
            "[miniKaizoku] Jujutsu Kaisen Season 3 (WEB 1080p AV1 EAC-3) | The Culling Game Part 1",
        );
        assert_eq!(src, Source::Web);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn hdtv_keyword() {
        let (src, res, _) = classify("Dragon.Ball.Z.Kai.S01E01.720p.HDTV.x264-anon.mkv");
        assert_eq!(src, Source::Hdtv);
        assert_eq!(res, Resolution::R720p);
    }

    #[test]
    fn vcb_studio_flac_audio_bluray() {
        // No "BDRip" in VCB-Studio titles: the FLAC codec decides.
        let (src, res, _) =
            classify("[VCB-Studio] Mobile Suit Gundam Seed Freedom [Ma10p_1080p][x265_flac].mkv");
        assert_eq!(src, Source::BluRay);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn bluray_keyword_with_dimensions() {
        let (src, res, _) = classify("[Coalgirls] Strike Witches 2 (1920x1080 Blu-Ray FLAC)");
        assert_eq!(src, Source::BluRay);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn remux_flag_detected() {
        let fc =
            classify_filename("Sousou.no.Frieren.S01.1080p.BluRay.REMUX.AVC.DTS-HD.MA.5.1-FGT.mkv");
        assert!(fc.is_remux);
        let mut result = aggregate(&fc.evidence);
        result.resolution = fc.resolution;
        assert_eq!(result.source, Source::BluRay);
        assert_eq!(result.resolution, Resolution::R1080p);
    }

    #[test]
    fn netflix_2160p_web() {
        let (src, res, _) =
            classify("Sousou.no.Frieren.S01E01.2160p.NF.WEB-DL.DDP5.1.Atmos.HEVC-FLUX.mkv");
        assert_eq!(src, Source::Web);
        assert_eq!(res, Resolution::R2160p);
    }

    #[test]
    fn amzn_tag_web() {
        let (src, _, _) = classify("Show.Name.S01E01.1080p.AMZN.WEB-DL.DDP2.0.H.264-XYZ.mkv");
        assert_eq!(src, Source::Web);
    }

    #[test]
    fn disney_plus_tag_web() {
        let (src, _, _) = classify("Show.Name.S01E01.1080p.DSNP.WEB-DL.DDP5.1.H.264-ABC.mkv");
        assert_eq!(src, Source::Web);
    }

    #[test]
    fn hidive_tag_web() {
        let (src, _, _) = classify("Show.Name.S01E01.1080p.HIDI.WEB-DL.AAC2.0.H.264-DEF.mkv");
        assert_eq!(src, Source::Web);
    }

    #[test]
    fn dvdrip_480p() {
        let (src, res, _) = classify("Old.Anime.S01E01.DVDRip.480p.XviD-ABC.mkv");
        assert_eq!(src, Source::Dvd);
        assert_eq!(res, Resolution::R480p);
    }

    #[test]
    fn bdrip_480p_downgrades_to_dvd() {
        // BD keyword + 480p is the DVD override.
        let (src, res, _) = classify("[SomeGroup] Old Anime 01 [BDRip 480p AAC].mkv");
        assert_eq!(src, Source::Dvd);
        assert_eq!(res, Resolution::R480p);
    }

    #[test]
    fn pdtv_tv_source() {
        let (src, _, _) = classify("Sazae-san.Ep01.PDTV.x264-anon.mkv");
        assert_eq!(src, Source::Tv);
    }

    #[test]
    fn tvrip_classifies_as_tv() {
        let (src, _, _) = classify("Cowboy.Bebop.S01E01.TVRip.XviD-ABC.mkv");
        assert_eq!(src, Source::Tv);
    }

    #[test]
    fn dvdrip_ac3() {
        let (src, res, _) = classify("Neon.Genesis.Evangelion.S01E01.DVDRip.x264.AC3-ABC.mkv");
        assert_eq!(src, Source::Dvd);
        assert!(matches!(
            res,
            Resolution::R480p | Resolution::R576p | Resolution::Unknown
        ));
    }

    #[test]
    fn judas_bd_mini_encode() {
        let (src, res, _) = classify(
            "[Judas] Dan Da Dan (Season 1) [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs] (Batch)",
        );
        assert_eq!(src, Source::BluRay);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn kawaiika_bdrip() {
        let (src, res, _) =
            classify("[Kawaiika-Raws] (2018) Steins;Gate 0 [BDRip 1920x1080 HEVC FLAC]");
        assert_eq!(src, Source::BluRay);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn sam_bdrip_flac() {
        let (src, res, _) =
            classify("[sam] Hunter x Hunter (2011) - 059 [BD 1080p FLAC] [F6240800].mkv");
        assert_eq!(src, Source::BluRay);
        assert_eq!(res, Resolution::R1080p);
    }

    #[test]
    fn horriblesubs_is_unclassifiable_by_layer1() {
        // No source token in the title. Layer 3 has the group.
        let fc = classify_filename("[HorribleSubs] Chihayafuru S3 - 01 [720p].mkv");
        assert_eq!(fc.resolution, Resolution::R720p);
        assert!(fc.evidence.is_empty());
    }

    #[test]
    fn empty_title_produces_empty_classification() {
        let fc = classify_filename("");
        assert!(fc.evidence.is_empty());
        assert_eq!(fc.resolution, Resolution::Unknown);
        assert!(fc.release_group.is_none());
    }

    #[test]
    fn a_title_word_r2_or_web_is_no_strong_source() {
        let geass = classify_filename("[G] Code Geass R2 - 05 [BD 1080p]");
        assert!(!geass.evidence.iter().any(|e| e.source == Source::Dvd));
        assert!(geass.evidence.iter().any(|e| e.source == Source::BluRay));
        let web = classify_filename("Show - S01E05 - Spider's Web [Bluray-1080p].mkv");
        assert!(
            web.evidence
                .iter()
                .filter(|e| e.source == Source::Web)
                .all(|e| e.confidence < 0.9)
        );
    }

    #[test]
    fn a_bd_encode_at_540p_is_still_bluray() {
        let fc = classify_filename("[FAV] Chihayafuru 1-3 [BD 540p x264 AAC]");
        assert_eq!(fc.resolution, Resolution::R480p);
        assert!(fc.evidence.iter().any(|e| e.source == Source::BluRay));
        assert!(!fc.evidence.iter().any(|e| e.source == Source::Dvd));
        // A disc height is still the DVD override.
        let dvd = classify_filename("[Group] Show 01 [BD 480p x264 AAC]");
        assert!(dvd.evidence.iter().any(|e| e.source == Source::Dvd));
    }

    #[test]
    fn a_cjk_token_is_never_cut_mid_character() {
        let fc = classify_filename("(OVA) BOUNTY DOG -月面のイブ- (LD 640x480)");
        assert_eq!(fc.resolution, Resolution::R480p);
        assert!(
            classify_filename("[Group] 月 BD1080p")
                .evidence
                .iter()
                .any(|e| e.source == Source::BluRay)
        );
    }

    #[test]
    fn resolution_from_raw_dimensions() {
        let fc = classify_filename(
            "[Beatrice-Raws] Maomao no Hitorigoto 02 [BDRip 1920x1080 HEVC TrueHD].mkv",
        );
        assert_eq!(fc.resolution, Resolution::R1080p);
    }

    #[test]
    fn dvd_dimensions_classify_as_480p() {
        // 720x480 is NTSC DVD.
        let fc = classify_filename("[Group] Old Show 01 [DVD 720x480 AC3].mkv");
        assert_eq!(fc.resolution, Resolution::R480p);
    }

    #[test]
    fn aac_alone_gives_web_signal() {
        // AAC alone: one Web signal at 0.75, above MIN_TOTAL but below
        // STRONG_THRESHOLD, so a post-download signal can still override it.
        let fc = classify_filename("[Group] Show 01 [720p AAC].mkv");
        assert_eq!(fc.resolution, Resolution::R720p);
        let result = aggregate(&fc.evidence);
        assert_eq!(result.source, Source::Web);
        assert!(!result.needs_review);
    }

    #[test]
    fn release_group_extracted() {
        let fc = classify_filename(
            "[Beatrice-Raws] Maomao no Hitorigoto 03 [BDRip 1920x1080 HEVC TrueHD].mkv",
        );
        assert_eq!(fc.release_group.as_deref(), Some("Beatrice-Raws"));
    }

    #[test]
    fn platform_tag_boundary_rejects_false_positives() {
        // "wolf" contains "nf" but must not match the NF platform tag.
        assert!(!contains_word("wolf children", "nf"));
        assert!(contains_word("[nf].web-dl", "nf"));
        // "CR" should not match the middle of "MKVCRUSH" etc.
        assert!(!contains_word("mkvcrush", "cr"));
        assert!(contains_word("[cr]", "cr"));
    }

    #[test]
    fn contains_word_case_insensitive() {
        assert!(contains_word("[AMZN].WEB-DL", "amzn"));
        assert!(contains_word("[amzn].web-dl", "amzn"));
    }

    // ── Aggregator integration with Layer 1 ──────────────────────────────

    #[test]
    fn conflict_between_bdrip_and_aac_resolves_to_bluray() {
        // BDRip (0.95, at or above STRONG_THRESHOLD) beats AAC (0.75).
        let (src, _, _) = classify("[Group] Show 01 [BDRip 1080p HEVC AAC].mkv");
        assert_eq!(src, Source::BluRay);
    }

    #[test]
    fn two_conflicting_strong_signals_flag_for_review() {
        // Both signals reach the evidence, for the aggregator to flag.
        let fc = classify_filename("[Group] Show - 01 [WEB-DL 1080p] [BDRip Re-encode] [FLAC].mkv");
        let has_web = fc.evidence.iter().any(|e| e.source == Source::Web);
        let has_bd = fc.evidence.iter().any(|e| e.source == Source::BluRay);
        assert!(
            has_web && has_bd,
            "expected both Web and BluRay evidence, got {:?}",
            fc.evidence
        );
    }

    // ── Sonarr-parity sub-classification ─────────────────────────────────

    #[test]
    fn web_dl_filename_sets_webdl_kind() {
        let fc = classify_filename("Sousou.no.Frieren.S01E01.1080p.WEB-DL.DDP5.1.H.264-NTb.mkv");
        assert_eq!(fc.web_kind, WebKind::WebDl);
        assert!(!fc.is_bdmv);
    }

    #[test]
    fn webrip_filename_sets_webrip_kind() {
        let fc = classify_filename("Show.Name.S01E01.1080p.WEBRip.x264-XYZ.mkv");
        assert_eq!(fc.web_kind, WebKind::WebRip);
        assert!(!fc.is_bdmv);
    }

    #[test]
    fn bare_web_keyword_leaves_kind_unknown() {
        // A bare "WEB" is Web evidence with web_kind Unknown.
        let fc = classify_filename("Show.Name.S01E01.1080p.WEB.x264-XYZ.mkv");
        assert_eq!(fc.web_kind, WebKind::Unknown);
    }

    #[test]
    fn bdmv_keyword_sets_is_bdmv_and_emits_bluray() {
        let fc = classify_filename("[Group] Sousou no Frieren Vol.1 BDMV [Bluray ISO 1080p]");
        assert!(fc.is_bdmv, "BDMV token should set is_bdmv");
        let result = aggregate(&fc.evidence);
        assert_eq!(result.source, Source::BluRay);
    }

    #[test]
    fn bdraw_token_sets_is_bdmv() {
        let fc = classify_filename("[Group] Sousou no Frieren Vol.1 [BD-RAW 1080p]");
        assert!(fc.is_bdmv);
    }

    #[test]
    fn remux_does_not_set_is_bdmv() {
        // A remux is not a raw disc release.
        let fc =
            classify_filename("Sousou.no.Frieren.S01.1080p.BluRay.REMUX.AVC.DTS-HD.MA.5.1-FGT.mkv");
        assert!(fc.is_remux);
        assert!(!fc.is_bdmv);
    }

    #[test]
    fn bdmv_does_not_set_is_remux() {
        let fc = classify_filename("[Group] Sousou no Frieren Vol.1 BDMV [1080p]");
        assert!(fc.is_bdmv);
        assert!(!fc.is_remux);
    }
}
