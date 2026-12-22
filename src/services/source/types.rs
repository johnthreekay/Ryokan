//! The source pipeline's primitive types, re-exported from
//! `services::source`.

use serde::{Deserialize, Serialize};

// ───────────────────────────────────────────────────────────────────────────
// Source
// ───────────────────────────────────────────────────────────────────────────

/// Source of a release, independent of resolution. `rank()` orders
/// `Unknown < Tv < Hdtv < Dvd < Web < BluRay`: BD encodes are the anime
/// community's reference, WEB a notch below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Source {
    Unknown,
    Tv,
    Hdtv,
    Dvd,
    Web,
    BluRay,
}

impl Source {
    pub fn rank(self) -> u8 {
        match self {
            Source::Unknown => 0,
            Source::Tv => 1,
            Source::Hdtv => 2,
            Source::Dvd => 3,
            Source::Web => 4,
            Source::BluRay => 5,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Unknown => "Unknown",
            Source::Tv => "TV",
            Source::Hdtv => "HDTV",
            Source::Dvd => "DVD",
            Source::Web => "Web",
            Source::BluRay => "BluRay",
        }
    }

    /// Parse the stored string, case-insensitively. `Unknown` when unrecognized.
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "tv" => Source::Tv,
            "hdtv" => Source::Hdtv,
            "dvd" => Source::Dvd,
            "web" | "webdl" | "web-dl" | "webrip" => Source::Web,
            "bluray" | "blu-ray" | "bd" | "bdrip" | "bdremux" | "bdmv" => Source::BluRay,
            _ => Source::Unknown,
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// // WebKind
// ───────────────────────────────────────────────────────────────────────────

/// The two kinds of `Source::Web` Sonarr's quality definitions separate:
/// WebDl (the platform's own file, no re-encode) and WebRip (captured and
/// re-encoded). `Unknown` is a title that says neither, which is not a third
/// quality: SubsPlease's Crunchyroll rips carry no token at all. The kind is
/// for Custom Formats, labels and scoring, never for
/// [`ClassificationResult::rank`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Default)]
pub enum WebKind {
    #[default]
    Unknown,
    WebRip,
    WebDl,
}

impl WebKind {
    /// Stored and label string. Empty for `Unknown`, so a bare-WEB label gets
    /// no suffix.
    pub fn as_str(self) -> &'static str {
        match self {
            WebKind::Unknown => "",
            WebKind::WebRip => "WEBRip",
            WebKind::WebDl => "WEB-DL",
        }
    }

    /// Parse the stored string, accepting `-`, `.` or no separator.
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "webdl" | "web-dl" | "web.dl" => WebKind::WebDl,
            "webrip" | "web-rip" | "web.rip" => WebKind::WebRip,
            _ => WebKind::Unknown,
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Resolution
// ───────────────────────────────────────────────────────────────────────────

/// Resolution tier, independent of source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum Resolution {
    Unknown,
    R480p,
    R576p,
    R720p,
    R1080p,
    R2160p,
}

impl Resolution {
    pub fn rank(self) -> u8 {
        match self {
            Resolution::Unknown => 0,
            Resolution::R480p => 1,
            Resolution::R576p => 2,
            Resolution::R720p => 3,
            Resolution::R1080p => 4,
            Resolution::R2160p => 5,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::Unknown => "Unknown",
            Resolution::R480p => "480p",
            Resolution::R576p => "576p",
            Resolution::R720p => "720p",
            Resolution::R1080p => "1080p",
            Resolution::R2160p => "2160p",
        }
    }

    /// Parse "1080", "1080p" or "1080i". `Unknown` when unrecognized.
    pub fn from_str(s: &str) -> Self {
        let trimmed = s.trim().trim_end_matches(['p', 'i', 'P', 'I']);
        match trimmed {
            "2160" | "4k" | "4K" | "UHD" | "uhd" => Resolution::R2160p,
            "1080" => Resolution::R1080p,
            "720" => Resolution::R720p,
            "576" => Resolution::R576p,
            "480" => Resolution::R480p,
            _ => Resolution::Unknown,
        }
    }

    /// From Sonarr's `ResolutionSpecification` value: the pixel height, `0`
    /// for unknown. Sonarr's 360 and 540 fold to `Unknown`.
    pub fn from_int(value: i32) -> Self {
        match value {
            480 => Resolution::R480p,
            576 => Resolution::R576p,
            720 => Resolution::R720p,
            1080 => Resolution::R1080p,
            2160 => Resolution::R2160p,
            _ => Resolution::Unknown,
        }
    }

    /// From pixel dimensions (ffprobe, or a "1920x1080" in a title). Heights
    /// are loose lower bounds, so anamorphic and cropped pictures (NTSC and PAL
    /// DVD, anamorphic 720p) land in their tier.
    ///
    /// The HD tiers are reached by width too, as Sonarr's are: a 2.39:1 film
    /// from a 1080p disc is 1920 by about 800 and is 1080p. A width of 0 (a
    /// height read off a title) decides nothing. Below 720p the width says
    /// little (DVDs are 720 wide at every shape), so those go by height.
    pub fn from_dimensions(width: u32, height: u32) -> Self {
        if height >= 2000 || width >= 3200 {
            Resolution::R2160p
        } else if height >= 1000 || width >= 1800 {
            Resolution::R1080p
        } else if height >= 700 || width >= 1200 {
            Resolution::R720p
        } else if height >= 560 {
            Resolution::R576p
        } else if height >= 460 {
            Resolution::R480p
        } else {
            Resolution::Unknown
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Evidence & classification result
// ───────────────────────────────────────────────────────────────────────────

/// Which layer produced a piece of evidence. The per-origin cap and rule
/// 1's tie-break key off it. Serialized as the lowercase name, the form
/// stored in `episode_quality_tags.classification_evidence`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Filename,
    Description,
    Group,
    Temporal,
    Ffprobe,
    Dir,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Filename => "filename",
            Origin::Description => "description",
            Origin::Group => "group",
            Origin::Temporal => "temporal",
            Origin::Ffprobe => "ffprobe",
            Origin::Dir => "dir",
        }
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One piece of evidence from one layer. `origin` and `detail` are kept
/// through to the result as its audit trail.
///
/// `confidence` is evidence mass in the aggregator's per-source sum, in
/// `[0.0, 1.0]`, not a probability. The aggregator's thresholds
/// (`STRONG_THRESHOLD`, `CONFLICT_THRESHOLD`, `MIN_LEAD`, `MIN_TOTAL`,
/// `ORIGIN_MAX` in `services::source`) are tuned against what the layers
/// emit: filename tokens up to 0.95, the group table its row's value,
/// temporal inference at most 0.75 (a tie-breaker), and ffprobe and the
/// directory walk as measurements that can veto (rule 5). Raising a weak
/// layer's values lets it override stronger signals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceEvidence {
    pub source: Source,
    /// Evidence mass in the per-source sum, not a probability (see the type's
    /// docs).
    pub confidence: f32,
    pub origin: Origin,
    pub detail: String,
}

/// From this confidence up a release's page states the source: a `Source:`
/// line or a disc's name. A word anywhere in the text is less: web releases'
/// pages link to the group's "blu-ray encodes".
const PAGE_STATES: f32 = 0.80;

impl SourceEvidence {
    pub fn new(source: Source, confidence: f32, origin: Origin, detail: impl Into<String>) -> Self {
        Self {
            source,
            confidence: confidence.clamp(0.0, 1.0),
            origin,
            detail: detail.into(),
        }
    }

    /// Whether this only says what a release is likely to be: the show's
    /// dates, a lossy audio codec (BluRay encodes carry AAC and DDP too), a
    /// group whose row says it is not always so, or a word on its page. A
    /// source token in the title, a `Source:` line on the page, a disc folder
    /// and lossless audio say more.
    pub fn is_guess(&self) -> bool {
        match self.origin {
            Origin::Temporal => true,
            Origin::Ffprobe => self.source == Source::Web,
            Origin::Filename => {
                self.source == Source::Web && self.detail.starts_with("web audio (")
            }
            Origin::Group => self.confidence < super::STRONG_THRESHOLD,
            Origin::Description => self.confidence < PAGE_STATES,
            Origin::Dir => false,
        }
    }
}

/// The aggregator rule behind a result, set by `aggregate()` at the branch
/// that returns it (see its rules). `Empty` for no evidence and for results
/// not produced by the aggregator. `Rule5GroundTruthVeto` wins over
/// `Rule4Conflict` when both fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
pub enum DecisionRule {
    #[default]
    Empty,
    Rule1Strong,
    Rule2Sum,
    Rule3Weak,
    Rule4Conflict,
    Rule5GroundTruthVeto,
}

impl DecisionRule {
    /// Short identifier for logs.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Rule1Strong => "rule1-strong",
            Self::Rule2Sum => "rule2-sum",
            Self::Rule3Weak => "rule3-weak",
            Self::Rule4Conflict => "rule4-conflict",
            Self::Rule5GroundTruthVeto => "rule5-veto",
        }
    }
}

/// A classification: the source and resolution decision plus the evidence
/// trail.
#[derive(Debug, Clone, Serialize)]
pub struct ClassificationResult {
    pub source: Source,
    pub resolution: Resolution,
    /// A BluRay Remux: the disc's streams losslessly remuxed into MKV. A
    /// separate tier from `is_bdmv` (the whole disc structure).
    pub is_remux: bool,
    /// `WebKind::Unknown` unless `source` is `Source::Web`.
    #[serde(default)]
    pub web_kind: WebKind,
    /// A BDMV / BD-Raw release: the disc structure itself (`BDMV/STREAM/*.m2ts`
    /// or an ISO). BluRay tiers: plain encode < Remux < BDMV.
    #[serde(default)]
    pub is_bdmv: bool,
    /// Not a probability: the winner's share against the runner-up, near 1.0
    /// for a lopsided win and 0.5 for a tie.
    ///
    /// ```text
    /// confidence = winner_mass / max(winner_mass + runner_up_mass, winner_mass)
    /// ```
    ///
    /// For UI display and ordering. Code judging a decision reads
    /// `needs_review` and `decision_rule`. Under `Rule3Weak` this is the raw
    /// evidence mass instead (below `MIN_TOTAL`).
    pub confidence: f32,
    /// True when the aggregator couldn't decide confidently. The UI offers these
    /// for manual tagging.
    pub needs_review: bool,
    pub evidence: Vec<SourceEvidence>,
    #[serde(default)]
    pub decision_rule: DecisionRule,
}

impl ClassificationResult {
    pub fn unknown() -> Self {
        Self {
            source: Source::Unknown,
            resolution: Resolution::Unknown,
            is_remux: false,
            web_kind: WebKind::Unknown,
            is_bdmv: false,
            confidence: 0.0,
            needs_review: true,
            evidence: Vec::new(),
            decision_rule: DecisionRule::Empty,
        }
    }

    /// What a stored [`Self::label`] says. WebDl comes back without its kind,
    /// which the label leaves out.
    pub fn from_label(label: &str) -> Self {
        let (quality, tier) = label.split_once(' ').unwrap_or((label, ""));
        let (source, resolution) = quality.rsplit_once('-').unwrap_or((quality, quality));
        Self {
            source: Source::from_str(source),
            resolution: Resolution::from_str(resolution),
            is_remux: tier == "Remux",
            web_kind: WebKind::from_str(source),
            is_bdmv: tier == "RAW",
            ..Self::unknown()
        }
    }

    /// Ranking tuple, higher is better. Resolution leads, so Web-1080p beats
    /// BluRay-720p. Then source and BluRay tier (plain < Remux < BDMV).
    ///
    /// Every web release of one resolution is the same quality, as in Sonarr's
    /// "WEB 1080p" group. The web kind only says which token the title happened
    /// to carry, so ranking on it would replace each episode with another
    /// group's copy of the same stream. Custom Formats decide between them.
    pub fn rank(&self) -> (u8, u8, u8) {
        (
            self.resolution.rank(),
            self.source.rank(),
            self.bluray_tier(),
        )
    }

    /// Whether nothing states the source: it is `Unknown`, or every piece of
    /// evidence for it is a guess ([`SourceEvidence::is_guess`]). One guess
    /// alone comes out of the aggregator at confidence 1.0 with no review
    /// flag, so neither of those tells. A source with no evidence for it (set
    /// by hand, or stored before evidence was) is taken as stated.
    pub fn source_is_a_guess(&self) -> bool {
        if self.source == Source::Unknown {
            return true;
        }
        let mut evidence = self
            .evidence
            .iter()
            .filter(|e| e.source == self.source)
            .peekable();
        evidence.peek().is_some() && evidence.all(SourceEvidence::is_guess)
    }

    /// 0 plain encode, 1 Remux, 2 BDMV. BDMV wins when both flags are set.
    pub fn bluray_tier(&self) -> u8 {
        if self.is_bdmv {
            2
        } else if self.is_remux {
            1
        } else {
            0
        }
    }

    /// Label for logs, the UI and `episode_quality_tags.quality_tag`:
    /// Sonarr-style `SOURCE-RES` with an optional BluRay suffix (`BD-1080p`,
    /// `BD-1080p Remux`, `BD-1080p RAW`, `WEB-1080p`, `WEBRip-1080p`). The
    /// resolution stays next to the source as in Sonarr's quality names.
    ///
    /// WebDl renders as bare `WEB`: showing `WEBDL-1080p` only when the title
    /// happened to carry the token confused more than it told. WEBRip stays
    /// visible because it names a re-encode. `web_kind` is still kept for
    /// Custom Format matching and scoring.
    pub fn label(&self) -> String {
        let source_label: String = match self.source {
            Source::Unknown => String::new(),
            Source::Web => match self.web_kind {
                WebKind::WebRip => "WEBRip".to_string(),
                WebKind::Unknown | WebKind::WebDl => "WEB".to_string(),
            },
            Source::BluRay => "BD".to_string(),
            other => other.as_str().to_string(),
        };

        // Either part alone when the other is unknown.
        let base = match (source_label.as_str(), self.resolution) {
            ("", Resolution::Unknown) => "Unknown".to_string(),
            (s, Resolution::Unknown) => s.to_string(),
            ("", r) => r.as_str().to_string(),
            (s, r) => format!("{}-{}", s, r.as_str()),
        };

        if matches!(self.source, Source::BluRay) {
            if self.is_bdmv {
                return format!("{} RAW", base);
            }
            if self.is_remux {
                return format!("{} Remux", base);
            }
        }

        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Guesses ───────────────────────────────────────────────────────

    #[test]
    fn a_source_is_stated_once_one_piece_of_evidence_is_more_than_a_guess() {
        let ev = SourceEvidence::new;
        let read = |evidence: Vec<SourceEvidence>| super::super::aggregate(&evidence);
        let guesses = [
            ev(Source::Web, 0.75, Origin::Filename, "web audio (aac)"),
            ev(Source::Web, 0.85, Origin::Group, "group table: EMBER"),
            ev(
                Source::Web,
                0.75,
                Origin::Temporal,
                "airing + single episode",
            ),
            ev(
                Source::Web,
                0.80,
                Origin::Ffprobe,
                "E-AC-3 / DD+ audio codec",
            ),
            ev(Source::Web, 0.70, Origin::Description, "keyword: web-dl"),
        ];
        assert!(read(guesses.to_vec()).source_is_a_guess());
        for stated in [
            ev(Source::Web, 0.85, Origin::Filename, "keyword: web"),
            ev(Source::Web, 0.90, Origin::Filename, "platform tag: cr"),
            ev(Source::Web, 0.95, Origin::Group, "group table: SubsPlease"),
            ev(Source::Web, 0.85, Origin::Description, "source: web-dl"),
        ] {
            let detail = stated.detail.clone();
            let evidence = guesses.iter().cloned().chain([stated]).collect();
            assert!(!read(evidence).source_is_a_guess(), "{detail}");
        }
        // Evidence for another source states nothing about this one.
        let bd = read(vec![
            ev(
                Source::BluRay,
                0.65,
                Origin::Temporal,
                "finished 1+ year ago + batch",
            ),
            ev(Source::Dvd, 0.40, Origin::Description, "keyword: dvd"),
        ]);
        assert_eq!(bd.source, Source::BluRay);
        assert!(bd.source_is_a_guess());
        assert!(ClassificationResult::unknown().source_is_a_guess());
    }

    #[test]
    fn evidence_reads_back_from_its_stored_form() {
        let evidence = vec![SourceEvidence::new(
            Source::Web,
            0.85,
            Origin::Ffprobe,
            "AAC audio without lossless track",
        )];
        let stored = serde_json::to_string(&evidence).unwrap();
        let read = |evidence: &str| {
            super::super::classification_from_stored_full(
                "Web",
                "1080p",
                false,
                false,
                WebKind::Unknown,
                1.0,
                false,
                evidence,
            )
        };
        assert_eq!(read(&stored).evidence, evidence);
        assert!(read(&stored).source_is_a_guess());
        // A row written before evidence was stored.
        assert!(!read("").source_is_a_guess());
    }

    // ── Source ────────────────────────────────────────────────────────

    #[test]
    fn source_rank_orders_correctly() {
        // Strict total order; ties only between equal variants.
        assert!(Source::BluRay.rank() > Source::Web.rank());
        assert!(Source::Web.rank() > Source::Dvd.rank());
        assert!(Source::Dvd.rank() > Source::Hdtv.rank());
        assert!(Source::Hdtv.rank() > Source::Tv.rank());
        assert!(Source::Tv.rank() > Source::Unknown.rank());
    }

    #[test]
    fn source_from_str_accepts_canonical_and_variant_forms() {
        // TRaSH CFs and stored Ryokan rows both feed strings through here.
        assert_eq!(Source::from_str("BluRay"), Source::BluRay);
        assert_eq!(Source::from_str("blu-ray"), Source::BluRay);
        assert_eq!(Source::from_str("BD"), Source::BluRay);
        assert_eq!(Source::from_str("bdrip"), Source::BluRay);
        assert_eq!(Source::from_str("BDRemux"), Source::BluRay);
        assert_eq!(Source::from_str("bdmv"), Source::BluRay);
        assert_eq!(Source::from_str("WEB"), Source::Web);
        assert_eq!(Source::from_str("Web-DL"), Source::Web);
        assert_eq!(Source::from_str("WebDl"), Source::Web);
        assert_eq!(Source::from_str("WEBRip"), Source::Web);
        assert_eq!(Source::from_str("DVD"), Source::Dvd);
        assert_eq!(Source::from_str("HDTV"), Source::Hdtv);
        assert_eq!(Source::from_str("TV"), Source::Tv);
    }

    #[test]
    fn source_from_str_unknown_for_garbage() {
        // An unrecognized tag can't become a real source.
        assert_eq!(Source::from_str(""), Source::Unknown);
        assert_eq!(Source::from_str("not-a-source"), Source::Unknown);
        assert_eq!(Source::from_str("4K"), Source::Unknown); // resolution, not source
    }

    #[test]
    fn source_from_str_trims_whitespace() {
        // Stored tags can carry trailing whitespace.
        assert_eq!(Source::from_str("  bluray  "), Source::BluRay);
        assert_eq!(Source::from_str("\tweb\n"), Source::Web);
    }

    // ── WebKind ───────────────────────────────────────────────────────

    #[test]
    fn web_kind_from_str_accepts_canonical_and_punctuated() {
        // Real tags carry every separator: `WEB-DL`, `WEBDL`, `WEB.DL`.
        assert_eq!(WebKind::from_str("WEB-DL"), WebKind::WebDl);
        assert_eq!(WebKind::from_str("webdl"), WebKind::WebDl);
        assert_eq!(WebKind::from_str("web.dl"), WebKind::WebDl);
        assert_eq!(WebKind::from_str("WEBRip"), WebKind::WebRip);
        assert_eq!(WebKind::from_str("web-rip"), WebKind::WebRip);
        assert_eq!(WebKind::from_str("web.rip"), WebKind::WebRip);
    }

    #[test]
    fn web_kind_unknown_renders_as_empty_string() {
        // Empty, so bare-WEB labels get no stray suffix.
        assert_eq!(WebKind::Unknown.as_str(), "");
        assert_eq!(WebKind::WebDl.as_str(), "WEB-DL");
        assert_eq!(WebKind::WebRip.as_str(), "WEBRip");
    }

    // ── Resolution ────────────────────────────────────────────────────

    #[test]
    fn resolution_from_str_accepts_bare_and_suffixed() {
        // Settings send `"1080"`, episode tags `"1080p"`.
        assert_eq!(Resolution::from_str("1080"), Resolution::R1080p);
        assert_eq!(Resolution::from_str("1080p"), Resolution::R1080p);
        assert_eq!(Resolution::from_str("1080P"), Resolution::R1080p);
        assert_eq!(Resolution::from_str("1080i"), Resolution::R1080p);
        assert_eq!(Resolution::from_str("720"), Resolution::R720p);
        assert_eq!(Resolution::from_str("720p"), Resolution::R720p);
        assert_eq!(Resolution::from_str("480"), Resolution::R480p);
        assert_eq!(Resolution::from_str("576p"), Resolution::R576p);
    }

    #[test]
    fn resolution_from_str_accepts_4k_aliases() {
        // `4k` / `UHD` are user-facing aliases for 2160p.
        for alias in ["2160", "2160p", "4k", "4K", "uhd", "UHD"] {
            assert_eq!(
                Resolution::from_str(alias),
                Resolution::R2160p,
                "alias {alias} should map to 2160p"
            );
        }
    }

    #[test]
    fn resolution_from_str_unknown_for_garbage() {
        assert_eq!(Resolution::from_str(""), Resolution::Unknown);
        assert_eq!(Resolution::from_str("not-a-res"), Resolution::Unknown);
        // Sonarr's 360 / 540 don't get tier'd by Ryokan.
        assert_eq!(Resolution::from_str("360p"), Resolution::Unknown);
        assert_eq!(Resolution::from_str("540p"), Resolution::Unknown);
    }

    #[test]
    fn resolution_from_dimensions_loose_lower_bounds() {
        assert_eq!(Resolution::from_dimensions(3840, 2160), Resolution::R2160p);
        assert_eq!(Resolution::from_dimensions(1920, 1080), Resolution::R1080p);
        assert_eq!(Resolution::from_dimensions(1280, 720), Resolution::R720p);
        // Anamorphic 704×480 lands in the 480 band.
        assert_eq!(Resolution::from_dimensions(704, 480), Resolution::R480p);
        // PAL DVD (720×576).
        assert_eq!(Resolution::from_dimensions(720, 576), Resolution::R576p);
        // Below the floor → Unknown.
        assert_eq!(Resolution::from_dimensions(640, 360), Resolution::Unknown);
        // Boundary case: exactly the threshold.
        assert_eq!(Resolution::from_dimensions(0, 460), Resolution::R480p);
        assert_eq!(Resolution::from_dimensions(0, 459), Resolution::Unknown);
    }

    #[test]
    fn a_cropped_wide_picture_is_graded_by_its_width() {
        // A 2.39:1 film from a 1080p disc (1920 by about 800) is 1080p, not 720p.
        assert_eq!(Resolution::from_dimensions(1920, 816), Resolution::R1080p);
        assert_eq!(Resolution::from_dimensions(1920, 800), Resolution::R1080p);
        assert_eq!(Resolution::from_dimensions(3840, 1600), Resolution::R2160p);
        assert_eq!(Resolution::from_dimensions(1280, 536), Resolution::R720p);
        // Narrow pictures are still graded by their height.
        assert_eq!(Resolution::from_dimensions(1440, 1080), Resolution::R1080p);
        assert_eq!(Resolution::from_dimensions(960, 720), Resolution::R720p);
        assert_eq!(Resolution::from_dimensions(1024, 576), Resolution::R576p);
        assert_eq!(Resolution::from_dimensions(854, 480), Resolution::R480p);
    }

    // ── ClassificationResult::label ──────────────────────────────────

    fn cr(source: Source, res: Resolution, is_remux: bool, is_bdmv: bool) -> ClassificationResult {
        ClassificationResult {
            source,
            resolution: res,
            is_remux,
            web_kind: WebKind::Unknown,
            is_bdmv,
            confidence: 1.0,
            needs_review: false,
            evidence: Vec::new(),
            decision_rule: DecisionRule::Empty,
        }
    }

    #[test]
    fn label_canonical_sonarr_shapes() {
        // The shapes the user sees most, which the Sonarr shims match against.
        assert_eq!(
            cr(Source::BluRay, Resolution::R1080p, false, false).label(),
            "BD-1080p"
        );
        assert_eq!(
            cr(Source::BluRay, Resolution::R1080p, true, false).label(),
            "BD-1080p Remux"
        );
        assert_eq!(
            cr(Source::BluRay, Resolution::R1080p, false, true).label(),
            "BD-1080p RAW"
        );
        assert_eq!(
            cr(Source::Web, Resolution::R1080p, false, false).label(),
            "WEB-1080p"
        );
        assert_eq!(
            cr(Source::Hdtv, Resolution::R1080p, false, false).label(),
            "HDTV-1080p"
        );
        assert_eq!(
            cr(Source::Dvd, Resolution::R480p, false, false).label(),
            "DVD-480p"
        );
    }

    #[test]
    fn a_label_reads_back_as_what_it_was_made_from() {
        use Resolution::*;
        for source in [
            Source::Unknown,
            Source::Tv,
            Source::Hdtv,
            Source::Dvd,
            Source::Web,
            Source::BluRay,
        ] {
            for resolution in [Unknown, R480p, R576p, R720p, R1080p, R2160p] {
                for (remux, bdmv) in [(false, false), (true, false), (false, true)] {
                    if source != Source::BluRay && (remux || bdmv) {
                        continue;
                    }
                    let made = cr(source, resolution, remux, bdmv);
                    let read = ClassificationResult::from_label(&made.label());
                    assert_eq!(
                        (read.source, read.resolution, read.is_remux, read.is_bdmv),
                        (source, resolution, remux, bdmv),
                        "{}",
                        made.label()
                    );
                }
            }
        }
        let rip = ClassificationResult::from_label("WEBRip-1080p");
        assert_eq!((rip.source, rip.web_kind), (Source::Web, WebKind::WebRip));
        for nothing in ["", "Unknown", "SDTV", "[G] Show - 01"] {
            let read = ClassificationResult::from_label(nothing);
            assert_eq!(
                (read.source, read.resolution),
                (Source::Unknown, Unknown),
                "{nothing}"
            );
        }
    }

    #[test]
    fn label_collapses_webdl_to_bare_web() {
        // WebDl renders as bare WEB; WebRip stays distinct.
        let mut webdl = cr(Source::Web, Resolution::R1080p, false, false);
        webdl.web_kind = WebKind::WebDl;
        assert_eq!(webdl.label(), "WEB-1080p");

        let mut webrip = cr(Source::Web, Resolution::R1080p, false, false);
        webrip.web_kind = WebKind::WebRip;
        assert_eq!(webrip.label(), "WEBRip-1080p");
    }

    #[test]
    fn label_bdmv_takes_precedence_over_remux_when_both_set() {
        // Both set: BDMV wins.
        let cr = cr(Source::BluRay, Resolution::R1080p, true, true);
        assert_eq!(cr.label(), "BD-1080p RAW");
    }

    #[test]
    fn label_unknown_source_falls_back_to_resolution_only() {
        // No source: the resolution alone, not "Unknown-1080p".
        assert_eq!(
            cr(Source::Unknown, Resolution::R1080p, false, false).label(),
            "1080p"
        );
    }

    #[test]
    fn label_all_unknown_is_unknown() {
        assert_eq!(
            cr(Source::Unknown, Resolution::Unknown, false, false).label(),
            "Unknown"
        );
    }

    #[test]
    fn label_known_source_unknown_resolution_drops_resolution_suffix() {
        // BD-Unknown isn't useful; just `BD` is what the UI wants.
        assert_eq!(
            cr(Source::BluRay, Resolution::Unknown, false, false).label(),
            "BD"
        );
        // Sub-tier still lands.
        assert_eq!(
            cr(Source::BluRay, Resolution::Unknown, true, false).label(),
            "BD Remux"
        );
    }

    // ── ClassificationResult::rank ───────────────────────────────────

    #[test]
    fn rank_resolution_dominates_over_source() {
        // Web-1080p > BluRay-720p (resolution dominates the tuple).
        let web = cr(Source::Web, Resolution::R1080p, false, false);
        let bd = cr(Source::BluRay, Resolution::R720p, false, false);
        assert!(web.rank() > bd.rank());
    }

    #[test]
    fn rank_bluray_tier_breaks_ties() {
        // Same source + resolution, BDMV > Remux > plain.
        let plain = cr(Source::BluRay, Resolution::R1080p, false, false);
        let remux = cr(Source::BluRay, Resolution::R1080p, true, false);
        let bdmv = cr(Source::BluRay, Resolution::R1080p, false, true);
        assert!(remux.rank() > plain.rank());
        assert!(bdmv.rank() > remux.rank());
    }

    #[test]
    fn rank_ignores_the_web_kind() {
        // One quality, so none of the three is an upgrade of another.
        let mut webdl = cr(Source::Web, Resolution::R1080p, false, false);
        webdl.web_kind = WebKind::WebDl;
        let mut webrip = cr(Source::Web, Resolution::R1080p, false, false);
        webrip.web_kind = WebKind::WebRip;
        let untagged = cr(Source::Web, Resolution::R1080p, false, false);
        assert_eq!(webdl.rank(), webrip.rank());
        assert_eq!(webrip.rank(), untagged.rank());
    }

    // ── SourceEvidence::new clamps confidence to 0..=1 ───────────────

    #[test]
    fn source_evidence_new_clamps_confidence() {
        // A buggy 1.5 must not dominate, nor a -0.1 subtract.
        assert_eq!(
            SourceEvidence::new(Source::BluRay, 1.5, Origin::Filename, "").confidence,
            1.0
        );
        assert_eq!(
            SourceEvidence::new(Source::BluRay, -0.1, Origin::Filename, "").confidence,
            0.0
        );
        assert_eq!(
            SourceEvidence::new(Source::BluRay, 0.5, Origin::Filename, "").confidence,
            0.5
        );
    }
}
