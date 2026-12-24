//! Property-based tests for pure-function invariants.
//!
//! Inline tests pin (input, expected) pairs; these assert what holds for
//! every generated input. 256 cases per `proptest!` block by default; set
//! `PROPTEST_CASES` (e.g. `PROPTEST_CASES=10000 cargo nextest run --test
//! proptest_invariants`) to chase a flake.

use proptest::prelude::*;
use ryokan::services::custom_formats::{compile_from_json, total_cf_score_for_release};
use ryokan::services::nyaa::{SearchOptions, SearchResult};
use ryokan::services::quality::nyaa_categories_for_format;
use ryokan::services::release_title::{self, SeriesAnchors};
use ryokan::services::scoring::{ScoreComponent, score_result_with_breakdown};
use ryokan::services::source::{
    self, ClassificationResult, DecisionRule, Resolution, Source, SourceEvidence, WebKind,
    aggregate, score_classification,
};
use ryokan::services::source_filename::classify_filename;
use std::collections::HashSet;

// ─── Helpers ──────────────────────────────────────────────────────

/// Minimal `SearchResult`; other fields take their `Default` values.
fn search_result(seeders: i32, title: &str) -> SearchResult {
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

fn classification(source: Source, resolution: Resolution) -> ClassificationResult {
    ClassificationResult {
        source,
        resolution,
        is_remux: false,
        is_bdmv: false,
        web_kind: WebKind::Unknown,
        confidence: 1.0,
        needs_review: false,
        evidence: vec![],
        decision_rule: DecisionRule::Empty,
    }
}

/// A `Source` that's never `Unknown`: `score_classification` returns a
/// flat -5 for an unknown source and resolution, whatever the inputs.
fn known_source() -> impl Strategy<Value = Source> {
    prop_oneof![
        Just(Source::Tv),
        Just(Source::Hdtv),
        Just(Source::Dvd),
        Just(Source::Web),
        Just(Source::BluRay),
    ]
}

fn known_resolution() -> impl Strategy<Value = Resolution> {
    prop_oneof![
        Just(Resolution::R480p),
        Just(Resolution::R576p),
        Just(Resolution::R720p),
        Just(Resolution::R1080p),
        Just(Resolution::R2160p),
    ]
}

// ─── scoring invariants ───────────────────────────────────────────

proptest! {
    /// The breakdown's per-component deltas sum to the returned total,
    /// or the score-breakdown tooltip shows wrong numbers.
    #[test]
    fn breakdown_deltas_always_sum_to_total(
        seeders in any::<i32>(),
        downloads in any::<i32>(),
        size_bytes in any::<i64>(),
        is_batch in any::<bool>(),
        is_trusted in any::<bool>(),
        prefer_subs in any::<bool>(),
        // Bounded so each case doesn't spend its time in the title parser.
        title in "[a-zA-Z0-9 \\-\\[\\]\\(\\)\\.]{0,80}",
    ) {
        let mut r = search_result(seeders, &title);
        r.downloads = downloads;
        r.size_bytes = size_bytes;
        r.is_batch = is_batch;
        r.is_trusted = is_trusted;
        let opts = SearchOptions::default();
        let (total, parts) = score_result_with_breakdown(&r, &opts, prefer_subs);
        let sum: i32 = parts.iter().map(|c: &ScoreComponent| c.delta).sum();
        prop_assert_eq!(
            total,
            sum,
            "sum-of-deltas invariant violated for {:?}, parts={:?}",
            r.title,
            parts
        );
    }

    /// More seeders never give a lower `Seeders` delta, all else fixed.
    #[test]
    fn seeders_band_is_monotonically_non_decreasing(
        a in 0_i32..=10_000,
        b in 0_i32..=10_000,
    ) {
        let r_a = search_result(a, "[G] Show - 01.mkv");
        let r_b = search_result(b, "[G] Show - 01.mkv");
        let opts = SearchOptions::default();
        let delta_a = score_result_with_breakdown(&r_a, &opts, true)
            .1
            .into_iter()
            .find(|c| c.label == "Seeders")
            .map(|c| c.delta)
            .unwrap_or(0);
        let delta_b = score_result_with_breakdown(&r_b, &opts, true)
            .1
            .into_iter()
            .find(|c| c.label == "Seeders")
            .map(|c| c.delta)
            .unwrap_or(0);
        if a >= b {
            prop_assert!(
                delta_a >= delta_b,
                "{} seeders ({}) should score >= {} seeders ({})",
                a, delta_a, b, delta_b
            );
        } else {
            prop_assert!(delta_a <= delta_b);
        }
    }
}

// ─── source classification invariants ────────────────────────────

proptest! {
    /// `aggregate` of no evidence is Unknown: the layered pipeline's
    /// "no signal" base case.
    #[test]
    fn aggregate_empty_evidence_is_always_unknown(
        _filler in any::<bool>(),
    ) {
        let result = aggregate(&[]);
        prop_assert_eq!(result.source, Source::Unknown);
        prop_assert_eq!(result.resolution, Resolution::Unknown);
    }

    /// `score_classification` peaks at the exact-match resolution: at
    /// fixed source and preferences, `preferred_resolution` scores >=
    /// every other resolution.
    ///
    /// Score is deliberately not monotonic in resolution rank: the +15
    /// exact-match bonus makes 1080p beat 2160p when 1080p is preferred.
    /// Don't assert strict monotonicity, and don't drop the bonus to make
    /// it hold.
    #[test]
    fn at_preferred_resolution_never_scores_below_other_resolutions(
        source in known_source(),
        other in known_resolution(),
    ) {
        let preferred_source = Source::BluRay;
        let preferred_resolution = Resolution::R1080p;
        let cutoff_source = Source::Web;
        let cutoff_resolution = Resolution::R720p;

        let s_at = score_classification(
            &classification(source, preferred_resolution),
            preferred_source,
            preferred_resolution,
            cutoff_source,
            cutoff_resolution,
        );
        let s_other = score_classification(
            &classification(source, other),
            preferred_source,
            preferred_resolution,
            cutoff_source,
            cutoff_resolution,
        );
        prop_assert!(
            s_at >= s_other,
            "at-preferred {preferred_resolution:?} ({s_at}) must score >= {other:?} ({s_other}) at source {source:?}"
        );
    }

    /// A release flagged `needs_review` never scores higher than its
    /// confidently classified twin.
    #[test]
    fn needs_review_never_scores_above_confident_twin(
        source in known_source(),
        resolution in known_resolution(),
        is_remux in any::<bool>(),
        is_bdmv in any::<bool>(),
    ) {
        let mut clean = classification(source, resolution);
        clean.is_remux = is_remux;
        clean.is_bdmv = is_bdmv;
        let mut review = clean.clone();
        review.needs_review = true;

        let preferred_source = Source::BluRay;
        let preferred_resolution = Resolution::R1080p;
        let cutoff_source = Source::Web;
        let cutoff_resolution = Resolution::R720p;

        let s_clean = score_classification(
            &clean,
            preferred_source,
            preferred_resolution,
            cutoff_source,
            cutoff_resolution,
        );
        let s_review = score_classification(
            &review,
            preferred_source,
            preferred_resolution,
            cutoff_source,
            cutoff_resolution,
        );
        prop_assert!(
            s_review <= s_clean,
            "needs_review must not score above the clean twin: review={s_review} clean={s_clean}",
        );
    }
}

// ─── ClassificationResult rank ladder ────────────────────────────

proptest! {
    /// In `ClassificationResult::rank()` resolution dominates: a higher
    /// resolution ranks above a lower one whatever the source.
    #[test]
    fn rank_tuple_is_lexicographically_resolution_first(
        a_source in known_source(),
        a_res in known_resolution(),
        b_source in known_source(),
        b_res in known_resolution(),
    ) {
        let a = classification(a_source, a_res);
        let b = classification(b_source, b_res);
        let ra = a.rank();
        let rb = b.rank();

        if a_res.rank() > b_res.rank() {
            prop_assert!(ra > rb, "higher resolution must rank higher: a={ra:?} b={rb:?}");
        } else if a_res.rank() < b_res.rank() {
            prop_assert!(ra < rb);
        }
    }
}

// ─── parser-layer fuzz invariants ─────────────────────────────────
//
// `services::source_filename::classify_filename` takes arbitrary release
// titles off the wire, so the main property is that no input panics.
// `release_title`'s own fuzz invariants are further down.

proptest! {
    /// Never panics on printable ASCII.
    #[test]
    fn classify_filename_never_panics_on_realistic_input(
        title in "[ -~]{0,200}",
    ) {
        let _ = classify_filename(&title);
    }

    /// Empty or whitespace-only titles return
    /// `FilenameClassification::empty`.
    #[test]
    fn classify_filename_empty_or_whitespace_returns_empty(
        ws in "[ \\t\\r\\n]{0,20}",
    ) {
        let result = classify_filename(&ws);
        prop_assert_eq!(result.resolution, Resolution::Unknown);
        prop_assert!(!result.is_remux);
        prop_assert!(!result.is_bdmv);
        prop_assert_eq!(result.web_kind, WebKind::Unknown);
        prop_assert!(result.evidence.is_empty());
    }

    /// `aggregate` never panics on any mix of sources and confidences.
    #[test]
    fn aggregate_never_panics_on_any_evidence_combination(
        sources in proptest::collection::vec(known_source(), 0..6),
        confidences in proptest::collection::vec(0.0_f32..=1.0, 0..6),
    ) {
        // The two vecs have independent lengths: pair up to the shorter.
        let n = sources.len().min(confidences.len());
        let evidence: Vec<SourceEvidence> = (0..n)
            .map(|i| {
                SourceEvidence::new(
                    sources[i],
                    confidences[i],
                    source::Origin::Filename,
                    "fuzz",
                )
            })
            .collect();
        let _ = aggregate(&evidence);
    }

    /// `aggregate(empty)` also carries no evidence.
    #[test]
    fn aggregate_empty_produces_zero_confidence_and_empty_evidence(
        _filler in any::<bool>(),
    ) {
        let result = aggregate(&[]);
        prop_assert!(result.evidence.is_empty(), "empty input → empty evidence");
        prop_assert!(
            result.confidence == 0.0,
            "empty input → zero confidence (got {})",
            result.confidence
        );
    }
}

// ─── custom_formats evaluator + parser ────────────────────────────
//
// Custom formats are user-editable JSON whose regexes run against
// arbitrary release titles, so parser and evaluator must never panic.

proptest! {
    /// `compile_from_json` returns Err on malformed input, never panics.
    #[test]
    fn compile_from_json_never_panics_on_arbitrary_input(
        raw in ".{0,500}",
        score in any::<i32>(),
        id in any::<i64>(),
    ) {
        let _ = compile_from_json(&raw, score, id);
    }

    /// An empty CF list scores zero for any release.
    #[test]
    fn total_cf_score_for_release_with_empty_cfs_is_always_zero(
        title in "[a-zA-Z0-9 \\-\\[\\]\\(\\)\\.]{0,80}",
        group in "[A-Za-z0-9_-]{0,20}",
        size_bytes in any::<i64>(),
        info_hash in "[0-9a-f]{40}",
    ) {
        let classification = ClassificationResult {
            source: Source::Web,
            resolution: Resolution::R1080p,
            is_remux: false,
            is_bdmv: false,
            web_kind: WebKind::WebDl,
            confidence: 1.0,
            needs_review: false,
            evidence: vec![],
            decision_rule: DecisionRule::Empty,
        };
        let seadex: HashSet<String> = HashSet::new();
        let total = total_cf_score_for_release(
            &[],
            &classification,
            &title,
            &group,
            size_bytes,
            &info_hash,
            &seadex,
        );
        prop_assert_eq!(total, 0);
    }

    /// `total_cf_score_for_release` is deterministic: no hidden state in
    /// the evaluator.
    #[test]
    fn total_cf_score_for_release_is_deterministic(
        title in "[a-zA-Z0-9 \\-\\[\\]\\(\\)\\.]{0,80}",
    ) {
        let classification = ClassificationResult {
            source: Source::BluRay,
            resolution: Resolution::R1080p,
            is_remux: false,
            is_bdmv: false,
            web_kind: WebKind::Unknown,
            confidence: 1.0,
            needs_review: false,
            evidence: vec![],
            decision_rule: DecisionRule::Empty,
        };
        let seadex: HashSet<String> = HashSet::new();
        let a = total_cf_score_for_release(
            &[], &classification, &title, "Group", 0, "", &seadex,
        );
        let b = total_cf_score_for_release(
            &[], &classification, &title, "Group", 0, "", &seadex,
        );
        prop_assert_eq!(a, b);
    }
}

// ─── quality::nyaa_categories_for_format ─────────────────────────

proptest! {
    /// `nyaa_categories_for_format` returns a non-empty list for any
    /// input.
    #[test]
    fn nyaa_categories_for_format_total_and_non_empty(
        format in "[A-Z_]{0,16}",
        allow_non_english in any::<bool>(),
    ) {
        let cats = nyaa_categories_for_format(&format, allow_non_english);
        prop_assert!(!cats.is_empty(), "categories must always be non-empty");
    }

    /// MUSIC always returns the AMV and Audio pair, whatever
    /// `allow_non_english` says.
    #[test]
    fn nyaa_categories_for_format_music_returns_amv_and_audio(
        allow_non_english in any::<bool>(),
    ) {
        let cats = nyaa_categories_for_format("MUSIC", allow_non_english);
        prop_assert_eq!(cats.len(), 2);
        prop_assert!(cats.contains(&"1_1".to_string()), "MUSIC must include AMV (1_1)");
        prop_assert!(cats.contains(&"2_0".to_string()), "MUSIC must include Audio (2_0)");
    }

    /// Anything but MUSIC: Anime All (1_0) with `allow_non_english`,
    /// English-translated (1_2) without.
    #[test]
    fn nyaa_categories_for_format_non_music_branches_on_allow_non_english(
        format in "(TV|MOVIE|SPECIAL|OVA|ONA)",
    ) {
        let cats_non_eng = nyaa_categories_for_format(&format, true);
        prop_assert_eq!(cats_non_eng.as_slice(), &["1_0".to_string()]);
        let cats_eng = nyaa_categories_for_format(&format, false);
        prop_assert_eq!(cats_eng.as_slice(), &["1_2".to_string()]);
    }
}

// ─── Resolution / Source enum round-trips ────────────────────────

proptest! {
    /// `Resolution::as_str` and `Resolution::from_str` round-trip on
    /// every variant, so a new variant can't miss its `from_str` arm.
    #[test]
    fn resolution_round_trips_through_as_str(
        r in known_resolution(),
    ) {
        let s = r.as_str();
        let parsed = Resolution::from_str(s);
        prop_assert_eq!(parsed, r);
    }

    /// `Source::as_str` and `Source::from_str` round-trip.
    #[test]
    fn source_round_trips_through_as_str(
        s in known_source(),
    ) {
        let str_form = s.as_str();
        let parsed = Source::from_str(str_form);
        prop_assert_eq!(parsed, s);
    }

    /// `Resolution::from_str` never panics; unrecognized input is
    /// Unknown.
    #[test]
    fn resolution_from_str_total_function(
        s in ".{0,30}",
    ) {
        let _ = Resolution::from_str(&s);
    }

    /// Same total-function property for `Source::from_str`.
    #[test]
    fn source_from_str_total_function(
        s in ".{0,30}",
    ) {
        let _ = Source::from_str(&s);
    }
}

// ─── release_title ────────────────────────────────────────────────

/// Metadata tokens a release puts in brackets; none of them names an
/// episode or a season.
const BRACKET_METADATA: &[&str] = &[
    "1080p",
    "720p",
    "480p",
    "2160p",
    "1920x1080",
    "HEVC",
    "x265",
    "x264",
    "AAC",
    "FLAC",
    "BD",
    "WEB-DL",
    "WebRip",
    "10bit",
    "Dual Audio",
    "Multi-Subs",
    "ABCD1234",
];

proptest! {
    /// `release_title::parse` and every reading are total: no panic on
    /// arbitrary input, deep or unbalanced brackets, or odd Unicode.
    #[test]
    fn release_title_parse_never_panics(title in ".{0,300}") {
        let parsed = release_title::parse(&title);
        let _ = parsed.is_batch();
        let _ = parsed.release_episodes();
        let _ = parsed.for_series(&SeriesAnchors::new(&["Show", "Dark Gathering"]));
    }

    #[test]
    fn release_title_parse_is_deterministic(title in ".{0,200}") {
        let a = release_title::parse(&title);
        let b = release_title::parse(&title);
        prop_assert_eq!(a.release_episodes(), b.release_episodes());
        prop_assert_eq!(a.is_batch(), b.is_batch());
        prop_assert_eq!(a.seasons, b.seasons);
        prop_assert_eq!(a.group, b.group);
    }

    /// Wrapping a dash episode in a group and metadata brackets never
    /// changes the episode it names.
    #[test]
    fn release_title_bracketed_metadata_does_not_move_the_episode(
        episode in 1_i32..=999,
        payload in prop::collection::vec(prop::sample::select(BRACKET_METADATA), 0..5),
    ) {
        let bare = format!("Show - {episode:02}");
        let wrapped = format!("[Group] Show - {episode:02} [{}]", payload.join(" "));
        prop_assert_eq!(
            release_title::parse(&bare).release_episodes(),
            release_title::parse(&wrapped).release_episodes()
        );
        prop_assert_eq!(
            release_title::parse(&wrapped).release_episodes(),
            HashSet::from([episode])
        );
    }

    /// A title's own trailing number is never an episode for a series
    /// whose name carries it.
    #[test]
    fn release_title_series_number_stays_in_the_name(
        number in 2_u32..=999,
        payload in prop::collection::vec(prop::sample::select(BRACKET_METADATA), 1..4),
    ) {
        let name = format!("Some Show {number}");
        let title = format!("[Group] {name} ({})", payload.join(" "));
        let reading = release_title::parse(&title).for_series(&SeriesAnchors::new(&[name]));
        prop_assert!(reading.episodes.is_empty(), "{title} read {:?}", reading.episodes);
    }
}

// Suppress unused-import warning when proptest isn't the only consumer.
#[allow(dead_code)]
fn _import_check_source_evidence(_: SourceEvidence) {}

#[allow(dead_code)]
fn _import_check_source_module() {
    let _ = source::Resolution::R1080p;
}
