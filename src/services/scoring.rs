use std::collections::HashSet;
use std::sync::LazyLock;

use regex_lite::Regex;
use serde::{Deserialize, Serialize};

use crate::services::custom_formats::{self, CompiledCustomFormat, EvalContext};
use crate::services::nyaa::{SearchOptions, SearchResult};
use crate::services::source::{ClassificationResult, Resolution, Source, WebKind};

// Whole words only: a substring match fires on "redub" or "dubbing". The plural
// only after a language ("English Dubs"), since groups are named "DB DUBS".
static DUB_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:dub|dubbed|english dubs|(?:funi|eng|english)dub(?:bed)?)\b")
        .expect("dub regex compiles")
});

/// Words that put the original audio beside the dub a title names, or leave it
/// open: Japanese named ("Japanese Dub", "aud[JP,EN,ES]"), a second track
/// ("[Dual]", "MULTi" but not "Multi-Subs", the scene's "German.Dubbed.DL"), or
/// a sub and a dub in one ("Sub & Dub"). Not a bare "ja", which is a word of
/// romaji titles ("... ja Nai").
static ORIGINAL_AUDIO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:japanese|jpn|jap|jp|dual|dualaudio)\b",
        r"|\bja ?[+/&,] ?eng?\b|\beng? ?[+/&,] ?ja\b",
        r"|\b(?:tri|triple|quad|multiple|multi)[ .-]?(?:audio|lang(?:uage)?s?|dubs?)\b",
        r"|\bmulti\b[ .-]*(?:[^s .-]|s[^u]|$)",
        r"|\b(?:dubbed|german)[ .-]+dl\b",
        r"|\bsub(?:s|bed)? *(?:[&+/]|and) *(?:\w+ +)?dub(?:s|bed)?\b",
        r"|\bdub(?:s|bed)? *(?:[&+/]|and) *(?:\w+ +)?sub(?:s|bed)?\b",
    ))
    .expect("original audio regex compiles")
});

/// One line of a score breakdown: what fired, what it contributed, and an
/// optional detail. Shown in search results and stored with grab history.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ScoreComponent {
    /// What counted, in sentence case ("Seeders", "Preferred group"): the
    /// names `docs/scoring.md` lists.
    pub label: String,
    /// Signed contribution. The deltas of a breakdown sum to its total.
    pub delta: i32,
    /// The value behind it, when the label doesn't already say it ("190"
    /// beside Seeders). Shown dim after the label.
    pub detail: Option<String>,
}

impl ScoreComponent {
    fn new(label: &str, delta: i32, detail: Option<String>) -> Self {
        Self {
            label: label.to_string(),
            delta,
            detail,
        }
    }

    /// The contribution with its sign: "+30", "-15", "0".
    pub fn signed(&self) -> String {
        if self.delta > 0 {
            format!("+{}", self.delta)
        } else {
            self.delta.to_string()
        }
    }

    /// The breakdown's color class for the contribution.
    pub fn sign_class(&self) -> &'static str {
        match self.delta {
            d if d > 0 => "sc-delta-pos",
            0 => "sc-delta-zero",
            _ => "sc-delta-neg",
        }
    }
}

/// A breakdown in display order: largest contribution first, penalties
/// last, ties in rule order. The stored order is rule order, which reads
/// as no order at all.
pub fn breakdown_by_size(parts: &[ScoreComponent]) -> Vec<&ScoreComponent> {
    let mut sorted: Vec<&ScoreComponent> = parts.iter().collect();
    sorted.sort_by_key(|c| std::cmp::Reverse(c.delta));
    sorted
}

/// A count with thousands separators ("10,562").
pub(crate) fn group_digits(n: i32) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// Score with subs preferred.
#[allow(dead_code)]
pub fn score_result(r: &SearchResult, opts: &SearchOptions) -> i32 {
    score_result_with_sub_pref(r, opts, true)
}

/// [`score_result_with_breakdown`]'s total alone.
pub fn score_result_with_sub_pref(
    r: &SearchResult,
    opts: &SearchOptions,
    prefer_subs: bool,
) -> i32 {
    score_result_with_breakdown(r, opts, prefer_subs).0
}

/// Bonus for a release revision: +10 for a v2 (or PROPER / REPACK), +5 per
/// further version, capped at +20. `None` for a plain release. Shared by
/// the Nyaa and RSS scorers.
pub fn revision_bonus(revision: crate::services::media::ReleaseRevision) -> Option<(i32, String)> {
    if revision.version < 2 {
        return None;
    }
    let delta = (10 + 5 * (revision.version as i32 - 2)).min(20);
    let detail = if revision.repack {
        format!("REPACK (v{})", revision.version)
    } else {
        format!("v{}", revision.version)
    };
    Some((delta, detail))
}

/// What audio a title says it carries beyond the original's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DubMarker {
    /// The original audio and a dub ("Dual-Audio", "Multi Audio"), or a dub
    /// whose title leaves open whether the original is in it too.
    WithOriginal,
    /// A dub and no word of the original audio ("[English Dub]"). With subs
    /// preferred, no automatic path takes one (`group_filter::GroupFilter`).
    DubOnly,
}

/// The dub marker of a release title, or `None` for a plain one. Only the
/// real multi-audio spellings: a bare "multi" matches words like
/// "multimedia".
pub fn dub_marker(title: &str) -> Option<DubMarker> {
    const MULTI_AUDIO: &[&str] = &[
        "dual audio",
        "dual.audio",
        "dual-audio",
        "multi audio",
        "multi.audio",
        "multi-audio",
        "multiaudio",
    ];
    // `_` is a word character to a regex, and a space in a title.
    let lower = title.to_lowercase().replace('_', " ");
    if MULTI_AUDIO.iter().any(|m| lower.contains(m)) {
        Some(DubMarker::WithOriginal)
    } else if DUB_RE.is_match(&lower) {
        Some(if ORIGINAL_AUDIO_RE.is_match(&lower) {
            DubMarker::WithOriginal
        } else {
            DubMarker::DubOnly
        })
    } else {
        None
    }
}

/// What the "Audio preference" setting adds for a release: -15 for a dub or
/// dual audio when subs are preferred, +15 when dubs are. `None` for a title
/// with no dub marker. Shared by the Nyaa and RSS scorers.
pub fn audio_preference_delta(title: &str, prefer_subs: bool) -> Option<i32> {
    dub_marker(title).map(|_| if prefer_subs { -15 } else { 15 })
}

/// The score plus the components behind it, in evaluation order. A check
/// that changes nothing pushes no component, so the deltas always sum to
/// the total.
#[allow(clippy::cognitive_complexity)]
pub fn score_result_with_breakdown(
    r: &SearchResult,
    opts: &SearchOptions,
    prefer_subs: bool,
) -> (i32, Vec<ScoreComponent>) {
    let mut total: i32 = 0;
    let mut parts: Vec<ScoreComponent> = Vec::new();
    let mut add = |label: &str, delta: i32, detail: Option<String>| {
        total += delta;
        parts.push(ScoreComponent::new(label, delta, detail));
    };

    // Seeders.
    if r.seeders > 100 {
        add("Seeders", 30, Some(group_digits(r.seeders)));
    } else if r.seeders > 50 {
        add("Seeders", 25, Some(group_digits(r.seeders)));
    } else if r.seeders > 10 {
        add("Seeders", 20, Some(group_digits(r.seeders)));
    } else if r.seeders > 0 {
        add("Seeders", 10, Some(group_digits(r.seeders)));
    } else {
        add("Seeders", -10, Some("none".to_string()));
    }

    // Preferred group. Earlier entries are stronger preferences.
    if !opts.preferred_groups.is_empty() {
        if !r.group.is_empty() {
            let mut matched_index = None;
            for (idx, g) in opts.preferred_groups.iter().enumerate() {
                if g.eq_ignore_ascii_case(&r.group) {
                    matched_index = Some(idx as i32);
                    break;
                }
            }
            if let Some(idx) = matched_index {
                let delta = 140 - (idx * 20);
                add(
                    "Preferred group",
                    delta,
                    Some(format!("{}, number {} on your list", r.group, idx + 1)),
                );
            } else {
                add("Non-preferred group", -15, Some(r.group.clone()));
            }
        } else {
            add("No group tag", -10, None);
        }
    }

    // Release revision: a `v2` or PROPER / REPACK edges out the release it
    // fixes. Sized to beat the seeder tiers and lose to every quality and
    // group signal, as Sonarr's comparer reads the revision only after the
    // quality. Off under the `do_not_prefer` proper policy.
    if opts.prefer_revisions
        && let Some((delta, detail)) =
            revision_bonus(crate::services::media::parse_release_revision(&r.title))
    {
        add("Release revision", delta, Some(detail));
    }
    // Preferred resolution.
    if !opts.preferred_resolution.is_empty() && r.resolution == opts.preferred_resolution {
        add(
            "Preferred resolution",
            20,
            Some(format!("{}p", r.resolution)),
        );
    }

    // Batch bonus.
    if r.is_batch {
        add(BATCH_LABEL, 15, None);
    }

    // Trusted bonus.
    if r.is_trusted {
        add("Trusted uploader", 10, None);
    }

    // Encoding/source quality.
    let lower = r.title.to_lowercase();
    if lower.contains("10bit")
        || lower.contains("10-bit")
        || lower.contains("x265")
        || lower.contains("hevc")
        || lower.contains("bluray")
        || lower.contains("blu-ray")
        || lower.contains("bdrip")
        || lower.contains(" bd ")
        || lower.starts_with("bd ")
        || lower.contains("[bd")
        || lower.contains("(bd")
    {
        add(
            "Encoding / source quality",
            5,
            Some("10-bit, HEVC or BluRay in the title".to_string()),
        );
    }

    // Dub vs sub.
    if let Some(delta) = audio_preference_delta(&r.title, prefer_subs) {
        let (label, detail) = if prefer_subs {
            ("Dub / dual audio penalty", "you prefer subs")
        } else {
            ("Dub / dual audio bonus", "you prefer dubs")
        };
        add(label, delta, Some(detail.to_string()));
    }

    // Downloads popularity.
    if r.downloads > 10000 {
        add("Downloads", 15, Some(group_digits(r.downloads)));
    } else if r.downloads > 5000 {
        add("Downloads", 10, Some(group_digits(r.downloads)));
    } else if r.downloads > 1000 {
        add("Downloads", 5, Some(group_digits(r.downloads)));
    }

    // Compact batch bonus (under 25 GiB).
    if r.is_batch && r.size_bytes > 0 && r.size_bytes < 25 * 1024 * 1024 * 1024 {
        add(COMPACT_BATCH_LABEL, 10, Some("under 25 GiB".to_string()));
    }

    (total, parts)
}

const BATCH_LABEL: &str = "Batch release";
const COMPACT_BATCH_LABEL: &str = "Compact batch";

/// Turns a result scored as a batch into a single release: the flag, and
/// the points it earned as a batch. For a title that only the series'
/// names show to be one episode.
pub fn unmark_batch(result: &mut SearchResult) {
    result.is_batch = false;
    let SearchResult {
        score,
        score_breakdown,
        ..
    } = result;
    score_breakdown.retain(|part| {
        let batch_only = [BATCH_LABEL, COMPACT_BATCH_LABEL].contains(&part.label.as_str());
        if batch_only {
            *score -= part.delta;
        }
        !batch_only
    });
}

/// [`score_result_with_breakdown`] for a torznab / newznab result, subs
/// preference from `opts`. `has_peers` is false for Usenet: an NZB has no
/// seeders, so the seeder line is dropped rather than costing the "none"
/// penalty.
pub fn score_indexer_result(
    r: &SearchResult,
    opts: &SearchOptions,
    has_peers: bool,
) -> (i32, Vec<ScoreComponent>) {
    let (mut total, mut parts) = score_result_with_breakdown(r, opts, opts.prefer_subs);
    if !has_peers {
        parts.retain(|part| {
            if part.label == "Seeders" {
                total -= part.delta;
                false
            } else {
                true
            }
        });
    }
    (total, parts)
}

/// Whether a result's 0 seeders stands for a count its indexer never gave
/// (or a Usenet release, which has none): [`score_indexer_result`] left it
/// without a seeder line, where a count of 0 costs the "none" penalty.
pub fn seeders_unknown(r: &SearchResult) -> bool {
    r.seeders == 0 && r.score_breakdown.iter().all(|p| p.label != "Seeders")
}

/// A `ClassificationResult` rebuilt from a `SearchResult`'s display strings
/// for the CF evaluator. Confidence, evidence and the decision rule are
/// defaults: CF evaluation doesn't read them.
fn classification_from_search_result(r: &SearchResult) -> ClassificationResult {
    let web_kind = if r.web_kind.is_empty() {
        WebKind::Unknown
    } else {
        WebKind::from_str(&r.web_kind)
    };
    ClassificationResult {
        source: Source::from_str(&r.source),
        resolution: Resolution::from_str(&r.resolution),
        is_remux: r.is_remux,
        web_kind,
        is_bdmv: r.is_bdmv,
        confidence: 1.0,
        needs_review: false,
        evidence: Vec::new(),
        decision_rule: crate::services::source::DecisionRule::Empty,
    }
}

/// Add each matching CF's score to `result.score` and push a `"CF: <name>"`
/// breakdown entry, so manual search shows CF deltas beside the base rules.
/// `seadex_hashes` may be empty (manual search has no series), and then
/// SeaDex specs never fire.
pub fn apply_cf_breakdown(
    results: &mut [SearchResult],
    cfs: &[CompiledCustomFormat],
    seadex_hashes: &HashSet<String>,
) {
    if cfs.is_empty() {
        return;
    }
    for r in results.iter_mut() {
        let classification = classification_from_search_result(r);
        // Compute the breakdown under a shared borrow before mutating the score.
        let (cf_total, breakdown) = {
            let ctx = EvalContext {
                result: r,
                classification: &classification,
                seadex_hashes,
            };
            custom_formats::total_cf_score_with_breakdown(cfs, &ctx)
        };
        if cf_total == 0 && breakdown.is_empty() {
            continue;
        }
        r.score = r.score.saturating_add(cf_total);
        for (name, delta) in breakdown {
            r.score_breakdown
                .push(ScoreComponent::new(&format!("CF: {name}"), delta, None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::nyaa::{SearchOptions, SearchResult};
    use rstest::rstest;

    #[test]
    fn revision_bonus_scales_and_caps() {
        use crate::services::media::ReleaseRevision;
        let r = |version, repack| ReleaseRevision { version, repack };
        assert_eq!(revision_bonus(r(1, false)), None);
        assert_eq!(revision_bonus(r(2, false)), Some((10, "v2".to_string())));
        assert_eq!(
            revision_bonus(r(2, true)),
            Some((10, "REPACK (v2)".to_string()))
        );
        assert_eq!(revision_bonus(r(3, false)).map(|b| b.0), Some(15));
        assert_eq!(revision_bonus(r(9, false)).map(|b| b.0), Some(20));
    }

    #[test]
    fn v2_release_outscores_the_plain_one_unless_revisions_are_not_preferred() {
        let plain = result(20, "[Group] Show - 05 (1080p) [ABCD1234].mkv");
        let v2 = result(20, "[Group] Show - 05v2 (1080p) [ABCD1234].mkv");
        let opts = SearchOptions::default();
        let (plain_score, _) = score_result_with_breakdown(&plain, &opts, true);
        let (v2_score, parts) = score_result_with_breakdown(&v2, &opts, true);
        assert_eq!(v2_score - plain_score, 10);
        assert!(
            parts
                .iter()
                .any(|p| p.label == "Release revision" && p.delta == 10)
        );
        let opts = SearchOptions {
            prefer_revisions: false,
            ..SearchOptions::default()
        };
        let (plain_score, _) = score_result_with_breakdown(&plain, &opts, true);
        let (v2_score, parts) = score_result_with_breakdown(&v2, &opts, true);
        assert_eq!(v2_score, plain_score);
        assert!(parts.iter().all(|p| p.label != "Release revision"));
    }

    fn result(seeders: i32, title: &str) -> SearchResult {
        SearchResult {
            usenet: None,
            match_provenance: None,
            title: title.to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders,
            leechers: 0,
            downloads: 0,
            group: String::new(),
            resolution: "1080p".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: false,
            is_trusted: false,
            score: 0,
            info_hash: String::new(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        }
    }

    fn opts() -> SearchOptions {
        SearchOptions::default()
    }

    #[test]
    fn a_usenet_result_is_not_scored_on_seeders() {
        let nzb = result(0, "[Group] Show - 05 (1080p).mkv");
        let (plain, _) = score_result_with_breakdown(&nzb, &opts(), true);
        let (score, parts) = score_indexer_result(&nzb, &opts(), false);
        assert!(parts.iter().all(|p| p.label != "Seeders"), "{parts:?}");
        assert_eq!(score, plain + 10, "the 'no seeders' penalty is not taken");
        assert_eq!(parts.iter().map(|p| p.delta).sum::<i32>(), score);
        // A torrent with no seeders still takes it.
        assert_eq!(score_indexer_result(&nzb, &opts(), true).0, plain);
    }

    #[test]
    fn every_spelling_of_dual_audio_gets_the_audio_line() {
        // `Dual-Audio` was once missed.
        for title in [
            "[Group] Show [Dual Audio][BDRip 1280x720 x264 FLAC]",
            "[Group] Show [Dual.Audio][BDRip 1280x720 x264 FLAC]",
            "[Group] Show [Dual-Audio][BDRip 1280x720 x264 FLAC]",
        ] {
            let r = result(20, title);
            for (prefer_subs, delta) in [(true, -15), (false, 15)] {
                let (_, parts) = score_result_with_breakdown(&r, &opts(), prefer_subs);
                assert!(
                    parts
                        .iter()
                        .any(|p| p.label.starts_with("Dub / dual audio") && p.delta == delta),
                    "{title} prefer_subs={prefer_subs}: {parts:?}"
                );
            }
        }
    }

    #[test]
    fn breakdown_sum_equals_total_always() {
        let cases: Vec<(SearchResult, SearchOptions, bool)> = vec![
            (
                result(
                    150,
                    "[SubsPlease] Sora wa Akai Kawa no Hotori - 17 (1080p) [0113A1E2].mkv",
                ),
                opts(),
                true,
            ),
            (result(0, "No Seeders Release"), opts(), true),
            (
                {
                    let mut r = result(55, "[Kaizoku] Jujutsu Kaisen Season 2 (BD 1080p)");
                    r.is_batch = true;
                    r.is_trusted = true;
                    r.size_bytes = 10 * 1024 * 1024 * 1024;
                    r.downloads = 15_000;
                    r.group = "Kaizoku".to_string();
                    r
                },
                SearchOptions {
                    preferred_groups: vec!["Kaizoku".to_string(), "smol".to_string()],
                    preferred_resolution: "1080p".to_string(),
                    ..SearchOptions::default()
                },
                true,
            ),
            (
                {
                    let mut r = result(5, "[Group] Series - 01 Dual Audio (1080p)");
                    r.group = "Group".to_string();
                    r
                },
                SearchOptions {
                    preferred_groups: vec!["smol".to_string()],
                    preferred_resolution: "1080p".to_string(),
                    ..SearchOptions::default()
                },
                true,
            ),
        ];
        for (r, opts_case, prefer_subs) in cases {
            let (total, parts) = score_result_with_breakdown(&r, &opts_case, prefer_subs);
            let sum: i32 = parts.iter().map(|c| c.delta).sum();
            assert_eq!(
                total, sum,
                "invariant violated for {:?} — total={} sum={} parts={:?}",
                r.title, total, sum, parts
            );
            for p in &parts {
                assert_ne!(p.delta, 0, "zero-delta component: {:?}", p);
            }
        }
    }

    #[test]
    fn scalar_score_matches_breakdown_total() {
        // The two public APIs must agree on the total.
        let mut r = result(75, "[Group] Cool Series - 01 (1080p) [BD].mkv");
        r.group = "Group".to_string();
        r.is_batch = false;
        r.downloads = 3000;
        let opts = SearchOptions {
            preferred_groups: vec!["Group".to_string()],
            preferred_resolution: "1080p".to_string(),
            ..SearchOptions::default()
        };
        let scalar = score_result_with_sub_pref(&r, &opts, true);
        let (breakdown_total, _) = score_result_with_breakdown(&r, &opts, true);
        assert_eq!(scalar, breakdown_total);
    }

    // Boundary cases: each case sits on one side of a threshold, so a
    // flipped comparison in a ladder fails a named case.

    /// `None` when the rule pushed no component.
    fn delta_of(parts: &[ScoreComponent], label: &str) -> Option<i32> {
        parts.iter().find(|c| c.label == label).map(|c| c.delta)
    }

    #[rstest]
    #[case(0, -10)] // zero seeders penalty
    #[case(1, 10)] // r.seeders > 0 → +10
    #[case(10, 10)] // 10 is NOT > 10, still in the >0 band → +10
    #[case(11, 20)] // crosses > 10 boundary → +20
    #[case(50, 20)] // 50 is NOT > 50, still in the >10 band → +20
    #[case(51, 25)] // crosses > 50 boundary → +25
    #[case(100, 25)] // 100 is NOT > 100, still in the >50 band → +25
    #[case(101, 30)] // crosses > 100 boundary → +30
    fn seeders_band_pins_each_threshold_boundary(
        #[case] seeders: i32,
        #[case] expected_delta: i32,
    ) {
        let r = result(seeders, "[G] Show - 01.mkv");
        let (_total, parts) = score_result_with_breakdown(&r, &opts(), true);
        assert_eq!(
            delta_of(&parts, "Seeders"),
            Some(expected_delta),
            "seeders={seeders} should land in band with delta={expected_delta}"
        );
    }

    #[rstest]
    #[case(0, None)] // no Downloads component when below all thresholds
    #[case(1000, None)] // 1000 is NOT > 1000 — still no entry
    #[case(1001, Some(5))] // crosses > 1000 → +5
    #[case(5000, Some(5))] // 5000 NOT > 5000, still in >1000 band
    #[case(5001, Some(10))] // crosses > 5000 → +10
    #[case(10000, Some(10))] // 10000 NOT > 10000, still in >5000 band
    #[case(10001, Some(15))] // crosses > 10000 → +15
    fn downloads_band_pins_each_threshold_boundary(
        #[case] downloads: i32,
        #[case] expected: Option<i32>,
    ) {
        // Seeders held in one band so only the Downloads entry varies.
        let mut r = result(25, "[G] Show - 01.mkv");
        r.downloads = downloads;
        let (_total, parts) = score_result_with_breakdown(&r, &opts(), true);
        assert_eq!(
            delta_of(&parts, "Downloads"),
            expected,
            "downloads={downloads} should produce {:?}",
            expected
        );
    }

    /// Spelled out so a mutation of `*` to `+` in the guard is caught even by
    /// the 1-byte case.
    const TWENTY_FIVE_GIB: i64 = 25 * 1024 * 1024 * 1024;

    #[rstest]
    // Not a batch: never, whatever the size.
    #[case(false, 1, None)]
    #[case(false, 5_000_000_000, None)]
    // Size 0 is unknown.
    #[case(true, 0, None)]
    #[case(true, 1, Some(10))]
    // Just under 25 GiB (the upper bound) → emit.
    #[case(true, TWENTY_FIVE_GIB - 1, Some(10))]
    // Exactly 25 GiB is out: `<`, not `<=`.
    #[case(true, TWENTY_FIVE_GIB, None)]
    // Over 25 GiB → no emit.
    #[case(true, TWENTY_FIVE_GIB + 1, None)]
    fn compact_batch_pins_size_thresholds_and_is_batch_guard(
        #[case] is_batch: bool,
        #[case] size_bytes: i64,
        #[case] expected: Option<i32>,
    ) {
        let mut r = result(25, "[G] Show - Batch.mkv");
        r.is_batch = is_batch;
        r.size_bytes = size_bytes;
        let (_total, parts) = score_result_with_breakdown(&r, &opts(), true);
        assert_eq!(
            delta_of(&parts, "Compact batch"),
            expected,
            "is_batch={is_batch} size_bytes={size_bytes} should produce {:?}",
            expected
        );
    }

    // One branch per test, so a flipped `||` or dropped `!` changes a score.

    #[rstest]
    // One keyword per case, so each `||` in the chain is pinned.
    #[case::ten_bit_word("[G] Show 01 10bit.mkv")]
    #[case::ten_bit_hyphen("[G] Show 01 10-bit.mkv")]
    #[case::x265("[G] Show 01 x265.mkv")]
    #[case::hevc("[G] Show 01 HEVC.mkv")]
    #[case::bluray("[G] Show 01 BluRay.mkv")]
    #[case::blu_ray_hyphen("[G] Show 01 Blu-Ray.mkv")]
    #[case::bdrip("[G] Show 01 BDRip.mkv")]
    #[case::space_bd_space("[G] Show 01 BD 1080p.mkv")]
    #[case::starts_with_bd("BD Show 01.mkv")]
    #[case::bracket_bd("[BD] Show 01.mkv")]
    #[case::paren_bd("(BD) Show 01.mkv")]
    fn encoding_keyword_each_alone_triggers_quality_bonus(#[case] title: &str) {
        let mut r = result(0, title);
        r.is_batch = false;
        r.is_trusted = false;
        r.downloads = 0;
        let (_total, parts) = score_result_with_breakdown(&r, &opts(), true);
        let encoding = parts
            .iter()
            .find(|c| c.label == "Encoding / source quality");
        assert!(
            encoding.is_some(),
            "title {title:?} must trigger the encoding-quality bonus"
        );
        assert_eq!(encoding.unwrap().delta, 5);
    }

    #[test]
    fn encoding_keyword_no_match_skips_quality_bonus() {
        let r = result(0, "[G] Show 01 (1080p).mkv");
        let (_total, parts) = score_result_with_breakdown(&r, &opts(), true);
        assert!(
            parts.iter().all(|c| c.label != "Encoding / source quality"),
            "no encoding keyword in title — bonus must not fire"
        );
    }

    #[rstest]
    // One case per dual-audio spelling.
    #[case::dual_audio_space("[G] Show 01 Dual Audio.mkv")]
    #[case::dual_audio_dot("[G] Show 01 Dual.Audio.mkv")]
    #[case::multi_audio_space("[G] Show 01 Multi Audio.mkv")]
    #[case::multi_audio_dot("[G] Show 01 Multi.Audio.mkv")]
    #[case::multi_audio_hyphen("[G] Show 01 Multi-Audio.mkv")]
    #[case::multiaudio("[G] Show 01 Multiaudio.mkv")]
    fn dual_audio_keyword_each_alone_triggers_dub_penalty(#[case] title: &str) {
        let r = result(0, title);
        let (_total, parts) = score_result_with_breakdown(&r, &opts(), true);
        let dub = parts.iter().find(|c| c.label == "Dub / dual audio penalty");
        assert!(
            dub.is_some(),
            "title {title:?} must trigger the dub/dual penalty"
        );
        assert_eq!(dub.unwrap().delta, -15, "dub penalty must be exactly -15");
    }

    #[rstest]
    // `DUB_RE` and the literal `english dub`, each alone.
    #[case::dub_word("[G] Show 01 Dub.mkv")]
    #[case::dubbed_word("[G] Show 01 Dubbed.mkv")]
    #[case::english_dub_literal("[G] Show 01 English Dub.mkv")]
    fn dub_word_or_english_dub_phrase_triggers_penalty(#[case] title: &str) {
        let r = result(0, title);
        let (_total, parts) = score_result_with_breakdown(&r, &opts(), true);
        assert!(
            parts.iter().any(|c| c.label == "Dub / dual audio penalty"),
            "title {title:?} must be detected as dub/dual"
        );
    }

    #[test]
    fn a_dub_alone_is_told_from_dual_audio() {
        // Real titles of one Crunchyroll episode.
        let marker = |title| dub_marker(title);
        assert_eq!(
            marker(
                "[Yameii] Magical Explorer - S01E13 [English Dub] [CR WEB-DL 1080p H264 AAC] [FAFD333F]"
            ),
            Some(DubMarker::DubOnly)
        );
        assert_eq!(
            marker(
                "[AnoZu] Magical Explorer S01E13 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264 | Magical★Explorer"
            ),
            Some(DubMarker::WithOriginal)
        );
        assert_eq!(
            marker("[SubsPlease] Magical Explorer - 13 (1080p) [B8B01FD5].mkv"),
            None
        );
        // Both words: the original audio is still in it.
        assert_eq!(
            marker("[G] Show - 01 [Dual Audio] [English Dub]"),
            Some(DubMarker::WithOriginal)
        );
    }

    #[rstest]
    // Real titles, from the vendored corpora.
    #[case(
        "[Yameii] Magical Explorer - S01E13 [English Dub] [CR WEB-DL 1080p H264 AAC] [FAFD333F]"
    )]
    #[case(
        "[Yameii] Tensei Kenja no Isekai Life: Daini no Shokugyou o Ete, Sekai Saikyou ni Narimashita - 10 | My Isekai Life [English Dub] [HIDIVE WEB-DL 1080p] [71B86487]"
    )]
    #[case("[KaiDubs] Hunter x Hunter (2011) - 107-125 [1080p] [English Dub] [CC] [AS-DL]")]
    #[case("[PHF] Aria the Scarlet Ammo AA S01E01-E02 [Funi-DL] [Dub] [720p]")]
    #[case("[Doomdos] - Mononoke - S01E04 [Dub] [720p OV WEB-DL]")]
    #[case(
        "[Doomdos] - Yomi no Tsugai - S01E22 [Dub Indo] [1080p BILIBILI INTERNATIONAL WEB-DL] [Daemons of the Shadow Realm]"
    )]
    #[case(
        "[RedBird] FX Senshi Kurumi-chan (FX Воин Куруми) - S01E01 [RUS+ENG DUB] [1080p CR WEB-DL DDP 2.0 H.264]"
    )]
    #[case(
        "Series.Title.E195.Zurueck.auf.die.Grand.Line.UNCUT.German.Dubbed.1999.ANiME.DVDRiP.XviD-Group"
    )]
    // Synthetic: subtitles in several languages say nothing of the audio, and
    // `ja` is a word of a romaji title.
    #[case("[G] Show - 01 [English Dub] [Multi-Subs]")]
    #[case("[G] Show - 01 [English Dub] [Multiple Subtitle]")]
    #[case("[G] Show - 01 [English Dub] (Token wa Token ja Nai)")]
    #[case("[G]_Show_-_01_[English_Dub]")]
    #[case("[G] Show - 01 [FuniDub 720p x264 AAC]")]
    fn a_title_that_names_only_a_dub_is_dub_only(#[case] title: &str) {
        assert_eq!(dub_marker(title), Some(DubMarker::DubOnly), "{title}");
    }

    #[rstest]
    // Real titles, from the vendored corpora.
    #[case(
        "[ToonsHub] Agate S01E04-E06 1080p AMZN WEB-DL DDP2.0 H.264 (Wu Nao Monü, Japanese Dub)"
    )]
    #[case(
        "[GhostYears] Steins;Gate 0 - 24 (OVA) (WEB 720p Hi444PP AAC) [English Dubbed Dual Audio]"
    )]
    #[case(
        "[Fansubber] [2006] [Dub-ES] ӨӨ9-1 v2 (Teta teta Nain-Wan 009-1) --- aud[JP,EN,ES] - sub[EN,ES,RU]"
    )]
    #[case(
        "[LostYears] The Dangers in My Heart - S02E05 (17) (BD 1080p x265 AAC Opus) (Japanese, English Dubs) [Dual-Audio] | Boku no Kokoro no Yabai Yatsu S2 - 05 (Vol. 5)"
    )]
    // Synthetic spellings of a second track, or of a sub and a dub in one.
    #[case("Show.S01E01.German.Dubbed.DL.1080p.WEB.H264-G")]
    #[case("Show.S01E01.MULTi.Dubbed.1080p.WEB.H264-G")]
    #[case("[G] Show - 01 [Dual] [English Dub]")]
    #[case("[G] Show - 01 [English Dub] [JA+EN]")]
    #[case("[G] Show - 01 [Sub & Dub]")]
    #[case("[G] Show - 01 [Dub+Sub]")]
    #[case("[G]_Show_-_01_[Dual_Audio]_[English_Dub]")]
    fn a_dub_whose_title_has_or_may_have_the_original_is_not_dub_only(#[case] title: &str) {
        assert_eq!(dub_marker(title), Some(DubMarker::WithOriginal), "{title}");
    }

    #[rstest]
    // Real titles. A title that says nothing about its audio says nothing.
    #[case("[SubsPlease] Magical Explorer - 13 (1080p) [B8B01FD5].mkv")]
    #[case("[Almighty] 86 Eighty-Six S2 [BD 1920x1080 x264 10bit FLAC AACx5][Multiple Subs&Dubs]")]
    #[case(
        "[DB DUBS] Dragon Ball Z: Movie 01 - 'Return my Gohan!!' [Multi-Language] [JPBD] [WB] [1080p]"
    )]
    fn a_title_that_does_not_say_is_no_dub(#[case] title: &str) {
        assert_eq!(dub_marker(title), None, "{title}");
    }

    #[test]
    fn dub_inverts_to_bonus_when_user_prefers_dubs() {
        let r = result(0, "[G] Show 01 English Dub.mkv");

        let (_, parts_subs) = score_result_with_breakdown(&r, &opts(), true);
        let penalty = parts_subs
            .iter()
            .find(|c| c.label == "Dub / dual audio penalty")
            .expect("penalty present");
        assert_eq!(penalty.delta, -15);

        let (_, parts_dubs) = score_result_with_breakdown(&r, &opts(), false);
        let bonus = parts_dubs
            .iter()
            .find(|c| c.label == "Dub / dual audio bonus")
            .expect("bonus present");
        assert_eq!(bonus.delta, 15);
    }

    #[rstest]
    // Empty preference, a match, and a mismatch.
    #[case::empty_preferred_skipped("", "1080p", false)]
    #[case::matching_preferred_adds_20("1080p", "1080p", true)]
    #[case::mismatched_preferred_skipped("720p", "1080p", false)]
    fn preferred_resolution_match_pins_guard_and_equality(
        #[case] preferred: &str,
        #[case] release_resolution: &str,
        #[case] expect_bonus: bool,
    ) {
        let mut r = result(0, "[G] Show - 01");
        r.resolution = release_resolution.to_string();
        let opts_case = SearchOptions {
            preferred_resolution: preferred.to_string(),
            ..SearchOptions::default()
        };
        let (_total, parts) = score_result_with_breakdown(&r, &opts_case, true);
        let pr = parts.iter().find(|c| c.label == "Preferred resolution");
        if expect_bonus {
            assert_eq!(
                pr.expect("Preferred resolution must be present").delta,
                20,
                "matching preferred must add exactly +20"
            );
        } else {
            assert!(
                pr.is_none(),
                "no Preferred Resolution component when guard is closed"
            );
        }
    }

    #[test]
    fn non_preferred_group_penalty_is_exactly_minus_15() {
        let mut r = result(50, "[OtherGroup] Show - 01.mkv");
        r.group = "OtherGroup".to_string();
        let opts_case = SearchOptions {
            preferred_groups: vec!["Kaizoku".to_string(), "smol".to_string()],
            ..SearchOptions::default()
        };
        let (_, parts) = score_result_with_breakdown(&r, &opts_case, true);
        let np = parts
            .iter()
            .find(|c| c.label == "Non-preferred group")
            .expect("Non-preferred group present");
        assert_eq!(np.delta, -15, "non-preferred-group penalty must be -15");
    }

    #[test]
    fn no_group_tag_penalty_is_exactly_minus_10() {
        let mut r = result(50, "Show - 01.mkv");
        r.group = String::new();
        let opts_case = SearchOptions {
            preferred_groups: vec!["Kaizoku".to_string()],
            ..SearchOptions::default()
        };
        let (_, parts) = score_result_with_breakdown(&r, &opts_case, true);
        let ng = parts
            .iter()
            .find(|c| c.label == "No group tag")
            .expect("No group tag present");
        assert_eq!(ng.delta, -10, "no-group-tag penalty must be -10");
    }

    #[test]
    fn score_result_wrapper_delegates_to_with_sub_pref_true() {
        let mut r = result(75, "[Group] Show - 01 (1080p) [BluRay].mkv");
        r.group = "Group".to_string();
        r.downloads = 3000;
        let opts_case = SearchOptions {
            preferred_groups: vec!["Group".to_string()],
            preferred_resolution: "1080p".to_string(),
            ..SearchOptions::default()
        };
        let via_wrapper = score_result(&r, &opts_case);
        let via_explicit = score_result_with_sub_pref(&r, &opts_case, true);
        assert_eq!(via_wrapper, via_explicit);
        assert!(
            via_wrapper.abs() > 1,
            "wrapper score must be non-trivial (got {via_wrapper})"
        );
    }

    #[test]
    fn apply_cf_breakdown_noop_with_empty_cf_list() {
        let mut r = result(30, "[Group] Series - 01 (1080p)");
        r.score = 42;
        let before_breakdown = r.score_breakdown.len();
        let mut batch = vec![r];
        apply_cf_breakdown(&mut batch, &[], &HashSet::new());
        assert_eq!(batch[0].score, 42);
        assert_eq!(batch[0].score_breakdown.len(), before_breakdown);
    }

    #[test]
    fn apply_cf_breakdown_appends_cf_prefixed_entries_and_bumps_score() {
        let cf = crate::services::custom_formats::compile_from_json(
            r#"{
                "name": "x265 bonus",
                "specifications": [{
                    "implementation": "ReleaseTitleSpecification",
                    "fields": [{"name": "value", "value": "x265"}]
                }]
            }"#,
            50,
            1,
        )
        .expect("test CF compiles");

        let mut hit = result(10, "[Group] Series - 01 (1080p) [x265].mkv");
        hit.score = 20;
        let base_breakdown_len = hit.score_breakdown.len();

        let mut miss = result(10, "[Group] Series - 02 (1080p).mkv");
        miss.score = 20;

        let mut batch = vec![hit, miss];
        apply_cf_breakdown(&mut batch, std::slice::from_ref(&cf), &HashSet::new());

        // Hit: score bumped, one new "CF: x265 bonus" entry.
        assert_eq!(batch[0].score, 70);
        assert_eq!(batch[0].score_breakdown.len(), base_breakdown_len + 1);
        let added = batch[0].score_breakdown.last().expect("new entry");
        assert_eq!(added.label, "CF: x265 bonus");
        assert_eq!(added.delta, 50);

        // Miss: untouched.
        assert_eq!(batch[1].score, 20);
    }

    #[test]
    fn preferred_group_rank_appears_in_detail() {
        let mut r = result(
            10,
            "[Beatrice-Raws] Maomao no Hitorigoto 01 [BDRip 1920x1080 HEVC TrueHD].mkv",
        );
        r.group = "Beatrice-Raws".to_string();
        let opts = SearchOptions {
            preferred_groups: vec!["smol".to_string(), "Beatrice-Raws".to_string()],
            preferred_resolution: String::new(),
            ..SearchOptions::default()
        };
        let (_, parts) = score_result_with_breakdown(&r, &opts, true);
        let group_comp = parts
            .iter()
            .find(|c| c.label == "Preferred group")
            .expect("preferred group component missing");
        assert_eq!(group_comp.delta, 120); // 140 - (1 * 20)
        assert!(
            group_comp
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("number 2")
        );
    }
}
