//! Custom Format matching and score summation, in two layers: one spec
//! against a candidate (`evaluate_spec_kernel`, then `evaluate_spec` for
//! negate; Sonarr's `IsSatisfiedByWithoutNegate` / `IsSatisfiedBy`), and
//! a whole format by Sonarr's group-by-type rule ([`evaluate`]). The
//! kernel stays private so nothing skips the negate wrapper.

use std::collections::BTreeMap;

use super::{CompiledCustomFormat, CompiledSpec, EvalContext, Source, SpecKind, WebKind};

/// Per-spec match before negate. `None` when a regex hit fancy-regex's
/// backtrack limit: neither a match nor a non-match.
fn evaluate_spec_kernel(spec: &CompiledSpec, ctx: &EvalContext) -> Option<bool> {
    Some(match &spec.kind {
        // A regex error is unknown, which `evaluate_spec` reads as
        // unmatched whatever the negate: one timed-out spec must not break
        // scoring, and a negated one must not turn it into a match.
        SpecKind::ReleaseTitle { regex } => regex.is_match(&ctx.result.title).ok()?,
        // An empty group (none parsed) still matches an empty regex, as
        // in Sonarr.
        SpecKind::ReleaseGroup { regex } => regex.is_match(&ctx.result.group).ok()?,
        SpecKind::Size {
            min_bytes,
            max_bytes,
        } => {
            // Sonarr's `size > Min && size <= Max`, exactly.
            let s = ctx.result.size_bytes;
            s > *min_bytes && s <= *max_bytes
        }
        SpecKind::Resolution { value } => ctx.classification.resolution == *value,
        SpecKind::Source { sonarr_value } => {
            let c = ctx.classification;
            match sonarr_value {
                0 => c.source == Source::Unknown,
                1 => matches!(c.source, Source::Hdtv | Source::Tv),
                // Deliberately looser than Sonarr: 3 (WebDl) matches any
                // WEB that isn't a WebRip, since Ryokan labels both "WEB"
                // and TRaSH's `anime-web-tier-*` formats must still match
                // releases with no `WEB-DL` token. 4 stays strict WebRip.
                3 => c.source == Source::Web && c.web_kind != WebKind::WebRip,
                4 => c.source == Source::Web && c.web_kind == WebKind::WebRip,
                5 => c.source == Source::Dvd,
                6 => c.source == Source::BluRay && !c.is_bdmv,
                7 => c.source == Source::BluRay && c.is_bdmv,
                // 2 (TelevisionRaw) and out-of-range are refused at parse.
                _ => false,
            }
        }
        SpecKind::SeaDexBest => {
            !ctx.result.info_hash.is_empty()
                && ctx
                    .seadex_hashes
                    .contains(&ctx.result.info_hash.to_ascii_lowercase())
        }
    })
}

fn evaluate_spec(spec: &CompiledSpec, ctx: &EvalContext) -> bool {
    match evaluate_spec_kernel(spec, ctx) {
        Some(raw) => raw != spec.negate,
        None => false,
    }
}

/// Whether the format matches, by Sonarr v4's rule: specs are grouped by
/// `type_tag()`; a group matches when at least one spec matched and no
/// `required` spec failed; the format matches when every group does.
pub fn evaluate(cf: &CompiledCustomFormat, ctx: &EvalContext) -> bool {
    // No specs matches, as Sonarr's LINQ `All` on an empty list does.
    // `compile_from_json` never produces one.
    if cf.specs.is_empty() {
        return true;
    }

    let mut groups: BTreeMap<u8, Vec<(&CompiledSpec, bool)>> = BTreeMap::new();
    for spec in &cf.specs {
        let matched = evaluate_spec(spec, ctx);
        groups
            .entry(spec.kind.type_tag())
            .or_default()
            .push((spec, matched));
    }

    groups.values().all(|group| {
        let any_required_failed = group.iter().any(|(s, m)| s.required && !m);
        let all_failed = group.iter().all(|(_, m)| !m);
        !(any_required_failed || all_failed)
    })
}

/// Sum of the matching formats' scores. Saturating: user scores are
/// arbitrary, and a wrapped sum would drop every candidate below the
/// minimum score.
pub(super) fn total_cf_score(cfs: &[CompiledCustomFormat], ctx: &EvalContext) -> i32 {
    cfs.iter()
        .filter(|cf| evaluate(cf, ctx))
        .map(|cf| cf.score)
        .fold(0i32, i32::saturating_add)
}

/// [`total_cf_score`] for a caller without a `SearchResult` (RSS). The
/// kernel reads only `title`, `group`, `size_bytes` and `info_hash`; the
/// rest of the stand-in result is defaults.
pub fn total_cf_score_for_release(
    cfs: &[CompiledCustomFormat],
    classification: &super::ClassificationResult,
    title: &str,
    group: &str,
    size_bytes: i64,
    info_hash: &str,
    seadex_hashes: &std::collections::HashSet<String>,
) -> i32 {
    let result = super::SearchResult {
        usenet: None,
        match_provenance: None,
        title: title.to_string(),
        group: group.to_string(),
        size_bytes,
        info_hash: info_hash.to_string(),
        link: String::new(),
        magnet: String::new(),
        torrent: String::new(),
        size: String::new(),
        seeders: 0,
        leechers: 0,
        downloads: 0,
        resolution: String::new(),
        quality_label: String::new(),
        source: String::new(),
        web_kind: String::new(),
        is_remux: false,
        is_bdmv: false,
        is_batch: false,
        is_trusted: false,
        score: 0,
        score_breakdown: Vec::new(),
        upload_date: String::new(),
        indexer_id: None,
        indexer_name: String::new(),
    };
    let ctx = EvalContext {
        result: &result,
        classification,
        seadex_hashes,
    };
    total_cf_score(cfs, &ctx)
}

/// [`total_cf_score`] plus each matching format with a non-zero score,
/// in cache (id) order.
pub fn total_cf_score_with_breakdown(
    cfs: &[CompiledCustomFormat],
    ctx: &EvalContext,
) -> (i32, Vec<(String, i32)>) {
    let mut total: i32 = 0;
    let mut breakdown: Vec<(String, i32)> = Vec::new();
    for cf in cfs {
        if !evaluate(cf, ctx) {
            continue;
        }
        total = total.saturating_add(cf.score);
        if cf.score != 0 {
            breakdown.push((cf.name.clone(), cf.score));
        }
    }
    (total, breakdown)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::super::test_helpers::{candidate, classification, compile, ctx};
    use super::super::{
        ClassificationResult, CompiledCustomFormat, Resolution, SearchResult, Source, WebKind,
        compile_from_json, has_seadex_cf,
    };
    use super::{evaluate, total_cf_score, total_cf_score_with_breakdown};

    #[test]
    fn a_regex_that_errors_is_unmatched_even_when_negated() {
        let regex = fancy_regex::RegexBuilder::new(r"(?=a)(a|aa)*c")
            .backtrack_limit(10)
            .build()
            .unwrap();
        let hit = candidate("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "G", 0, "");
        assert!(
            regex.is_match(&hit.title).is_err(),
            "the fixture must error"
        );
        let cf = CompiledCustomFormat {
            id: 1,
            name: "not c".into(),
            score: 100,
            specs: vec![super::super::CompiledSpec {
                kind: super::super::SpecKind::ReleaseTitle { regex },
                negate: true,
                required: false,
            }],
        };
        let hashes = HashSet::new();
        let cls = classification(Source::Web, Resolution::R1080p);
        assert!(!evaluate(&cf, &ctx(&hit, &cls, &hashes)));
    }

    #[test]
    fn release_title_kernel_matches_case_insensitive() {
        let cf = compile(
            r#"{
                "name": "x265",
                "specifications": [{
                    "implementation": "ReleaseTitleSpecification",
                    "fields": [{"name": "value", "value": "x265"}]
                }]
            }"#,
        );
        let hashes = HashSet::new();

        let hit = candidate("[GroupA] Show - 01 [BD 1080p X265]", "GroupA", 0, "");
        let cls = classification(Source::BluRay, Resolution::R1080p);
        assert!(evaluate(&cf, &ctx(&hit, &cls, &hashes)));

        let miss = candidate("[GroupB] Show - 01 [1080p]", "GroupB", 0, "");
        assert!(!evaluate(&cf, &ctx(&miss, &cls, &hashes)));
    }

    #[test]
    fn release_group_spec_matches_parsed_group_not_title() {
        // Anchored against the parsed group, not the whole title.
        let cf = compile(
            r#"{
                "name": "MTBB only",
                "specifications": [{
                    "implementation": "ReleaseGroupSpecification",
                    "fields": [{"name": "value", "value": "^MTBB$"}]
                }]
            }"#,
        );
        let hashes = HashSet::new();
        let cls = classification(Source::BluRay, Resolution::R1080p);

        let hit = candidate(
            "[MTBB] Mob Psycho 100 - 01 (BD 1080p) [56325022].mkv",
            "MTBB",
            0,
            "",
        );
        assert!(evaluate(&cf, &ctx(&hit, &cls, &hashes)));

        let miss = candidate("[Group] Mob Psycho 100 - 01 (BD 1080p)", "Group", 0, "");
        assert!(!evaluate(&cf, &ctx(&miss, &cls, &hashes)));
    }

    #[test]
    fn size_spec_strict_lower_inclusive_upper() {
        let cf = compile(
            r#"{
                "name": "5 to 20 GB",
                "specifications": [{
                    "implementation": "SizeSpecification",
                    "fields": [
                        {"name": "min", "value": 5},
                        {"name": "max", "value": 20}
                    ]
                }]
            }"#,
        );
        let hashes = HashSet::new();
        let cls = classification(Source::BluRay, Resolution::R1080p);
        const GB: i64 = 1024 * 1024 * 1024;

        let at_min = candidate("x", "", 5 * GB, "");
        assert!(!evaluate(&cf, &ctx(&at_min, &cls, &hashes)));

        let just_above = candidate("x", "", 5 * GB + 1, "");
        assert!(evaluate(&cf, &ctx(&just_above, &cls, &hashes)));

        let at_max = candidate("x", "", 20 * GB, "");
        assert!(evaluate(&cf, &ctx(&at_max, &cls, &hashes)));

        let above = candidate("x", "", 20 * GB + 1, "");
        assert!(!evaluate(&cf, &ctx(&above, &cls, &hashes)));
    }

    #[test]
    fn resolution_spec_uses_classification_not_filename() {
        let cf = compile(
            r#"{
                "name": "1080p only",
                "specifications": [{
                    "implementation": "ResolutionSpecification",
                    "fields": [{"name": "value", "value": 1080}]
                }]
            }"#,
        );
        let hashes = HashSet::new();

        let cand = candidate("cosmetic 720p in filename", "", 0, "");
        // The title says 720p; the classifier's 1080p wins.
        let cls = classification(Source::Web, Resolution::R1080p);
        assert!(evaluate(&cf, &ctx(&cand, &cls, &hashes)));

        let cls_720 = classification(Source::Web, Resolution::R720p);
        assert!(!evaluate(&cf, &ctx(&cand, &cls_720, &hashes)));
    }

    #[test]
    fn source_spec_webdl_vs_webrip_vs_bare_web() {
        let webdl_cf = compile(
            r#"{
                "name": "WEB-DL",
                "specifications": [{
                    "implementation": "SourceSpecification",
                    "fields": [{"name": "value", "value": 3}]
                }]
            }"#,
        );
        let webrip_cf = compile(
            r#"{
                "name": "WEBRip",
                "specifications": [{
                    "implementation": "SourceSpecification",
                    "fields": [{"name": "value", "value": 4}]
                }]
            }"#,
        );
        let hashes = HashSet::new();
        let cand = candidate("x", "", 0, "");

        let mut webdl = classification(Source::Web, Resolution::R1080p);
        webdl.web_kind = WebKind::WebDl;
        let mut webrip = classification(Source::Web, Resolution::R1080p);
        webrip.web_kind = WebKind::WebRip;
        let bare = classification(Source::Web, Resolution::R1080p); // Unknown

        assert!(evaluate(&webdl_cf, &ctx(&cand, &webdl, &hashes)));
        assert!(!evaluate(&webdl_cf, &ctx(&cand, &webrip, &hashes)));
        // Bare WEB counts as WebDl (see the kernel).
        assert!(evaluate(&webdl_cf, &ctx(&cand, &bare, &hashes)));

        assert!(evaluate(&webrip_cf, &ctx(&cand, &webrip, &hashes)));
        assert!(!evaluate(&webrip_cf, &ctx(&cand, &webdl, &hashes)));
        assert!(!evaluate(&webrip_cf, &ctx(&cand, &bare, &hashes)));
    }

    #[test]
    fn source_spec_bluray_vs_bluray_raw() {
        let bluray_cf = compile(
            r#"{
                "name": "BluRay",
                "specifications": [{
                    "implementation": "SourceSpecification",
                    "fields": [{"name": "value", "value": 6}]
                }]
            }"#,
        );
        let bluray_raw_cf = compile(
            r#"{
                "name": "BluRay RAW",
                "specifications": [{
                    "implementation": "SourceSpecification",
                    "fields": [{"name": "value", "value": 7}]
                }]
            }"#,
        );
        let hashes = HashSet::new();
        let cand = candidate("x", "", 0, "");

        let encode = classification(Source::BluRay, Resolution::R1080p);
        let mut bdmv = classification(Source::BluRay, Resolution::R1080p);
        bdmv.is_bdmv = true;

        assert!(evaluate(&bluray_cf, &ctx(&cand, &encode, &hashes)));
        assert!(!evaluate(&bluray_cf, &ctx(&cand, &bdmv, &hashes))); // BDMV excluded by !is_bdmv

        assert!(evaluate(&bluray_raw_cf, &ctx(&cand, &bdmv, &hashes)));
        assert!(!evaluate(&bluray_raw_cf, &ctx(&cand, &encode, &hashes)));
    }

    #[test]
    fn seadex_best_matches_lowercased_hash_set() {
        let cf = compile(
            r#"{
                "name": "SeaDex",
                "specifications": [{
                    "implementation": "Ryokan.SeaDexBestSpecification",
                    "fields": []
                }]
            }"#,
        );
        let mut hashes = HashSet::new();
        hashes.insert("abc123".to_string());
        let cls = classification(Source::BluRay, Resolution::R1080p);

        let in_set = candidate("x", "", 0, "abc123");
        assert!(evaluate(&cf, &ctx(&in_set, &cls, &hashes)));

        let in_set_upper = candidate("x", "", 0, "ABC123");
        assert!(evaluate(&cf, &ctx(&in_set_upper, &cls, &hashes)));

        let not_in_set = candidate("x", "", 0, "def456");
        assert!(!evaluate(&cf, &ctx(&not_in_set, &cls, &hashes)));

        // Empty hash never matches.
        let no_hash = candidate("x", "", 0, "");
        assert!(!evaluate(&cf, &ctx(&no_hash, &cls, &hashes)));

        // Empty set never matches.
        let empty = HashSet::new();
        assert!(!evaluate(&cf, &ctx(&in_set, &cls, &empty)));
    }

    // Group-by-type rule.

    #[test]
    fn example_a_single_spec_match() {
        let cf = compile(
            r#"{
                "name": "A",
                "specifications": [{
                    "implementation": "ReleaseTitleSpecification",
                    "fields": [{"name": "value", "value": "x265"}]
                }]
            }"#,
        );
        let hashes = HashSet::new();
        let cls = classification(Source::BluRay, Resolution::R1080p);
        let hit = candidate("[Group] Show - 01 [BD 1080p x265]", "Group", 0, "");
        assert!(evaluate(&cf, &ctx(&hit, &cls, &hashes)));
    }

    #[test]
    fn example_b_or_within_same_type() {
        // Two specs of one type: OR within the group.
        let cf = compile(
            r#"{
                "name": "B",
                "specifications": [
                    {
                        "implementation": "ReleaseTitleSpecification",
                        "fields": [{"name": "value", "value": "x265"}]
                    },
                    {
                        "implementation": "ReleaseTitleSpecification",
                        "fields": [{"name": "value", "value": "HEVC"}]
                    }
                ]
            }"#,
        );
        let hashes = HashSet::new();
        let cls = classification(Source::Web, Resolution::R1080p);
        let hit = candidate("[Group] Show - 01 [HEVC]", "Group", 0, "");
        assert!(evaluate(&cf, &ctx(&hit, &cls, &hashes)));
    }

    #[test]
    fn example_c_and_across_groups() {
        // Title and size: different groups, AND across them.
        let cf = compile(
            r#"{
                "name": "C",
                "specifications": [
                    {
                        "implementation": "ReleaseTitleSpecification",
                        "fields": [{"name": "value", "value": "x265"}]
                    },
                    {
                        "implementation": "SizeSpecification",
                        "fields": [
                            {"name": "min", "value": 5},
                            {"name": "max", "value": 20}
                        ]
                    }
                ]
            }"#,
        );
        let hashes = HashSet::new();
        let cls = classification(Source::BluRay, Resolution::R1080p);
        const GB: i64 = 1024 * 1024 * 1024;

        let hit = candidate("[GroupA] Show - 01 [BD 1080p x265]", "GroupA", 12 * GB, "");
        assert!(evaluate(&cf, &ctx(&hit, &cls, &hashes)));

        // Title group fails, size in range: no match.
        let title_miss = candidate("[GroupB] Show - 01 (1080p)", "GroupB", 6 * GB, "");
        assert!(!evaluate(&cf, &ctx(&title_miss, &cls, &hashes)));

        // Size group fails, title matches: no match.
        let size_miss = candidate(
            "[GroupA] Show - 01 [BD 1080p x265]",
            "GroupA",
            1_200_000_000,
            "",
        );
        assert!(!evaluate(&cf, &ctx(&size_miss, &cls, &hashes)));
    }

    #[test]
    fn example_d_required_hard_gate_within_group() {
        // A failed required spec fails its group even when its OR partner
        // matched.
        let cf = compile(
            r#"{
                "name": "D",
                "specifications": [
                    {
                        "implementation": "ReleaseTitleSpecification",
                        "required": true,
                        "fields": [{"name": "value", "value": "x265"}]
                    },
                    {
                        "implementation": "ReleaseTitleSpecification",
                        "fields": [{"name": "value", "value": "HEVC"}]
                    }
                ]
            }"#,
        );
        let hashes = HashSet::new();
        let cls = classification(Source::Web, Resolution::R1080p);
        let hit = candidate("[Group] Show - 01 [HEVC]", "Group", 0, "");
        // Without required=true this matches (Example B); with it, no.
        assert!(!evaluate(&cf, &ctx(&hit, &cls, &hashes)));
    }

    #[test]
    fn example_e_negate_inverts_kernel() {
        let cf = compile(
            r#"{
                "name": "E",
                "specifications": [{
                    "implementation": "ReleaseTitleSpecification",
                    "negate": true,
                    "fields": [{"name": "value", "value": "GroupB"}]
                }]
            }"#,
        );
        let hashes = HashSet::new();
        let cls = classification(Source::Web, Resolution::R1080p);

        let noob = candidate("[GroupB] Show - 01 [8bit].mp4", "GroupB", 0, "");
        assert!(!evaluate(&cf, &ctx(&noob, &cls, &hashes)));

        let clean = candidate("[GroupA] Show - 01", "GroupA", 0, "");
        assert!(evaluate(&cf, &ctx(&clean, &cls, &hashes)));
    }

    #[test]
    fn example_f_negate_plus_required_blacklist_pattern() {
        // The standard TRaSH blacklist shape.
        let cf = compile(
            r#"{
                "name": "F",
                "specifications": [{
                    "implementation": "ReleaseTitleSpecification",
                    "negate": true,
                    "required": true,
                    "fields": [{"name": "value", "value": "GroupB"}]
                }]
            }"#,
        );
        let hashes = HashSet::new();
        let cls = classification(Source::Web, Resolution::R1080p);

        let clean = candidate("[GroupA] Show - 01", "GroupA", 0, "");
        assert!(evaluate(&cf, &ctx(&clean, &cls, &hashes)));

        let noob = candidate("[GroupB] Show - 01", "GroupB", 0, "");
        assert!(!evaluate(&cf, &ctx(&noob, &cls, &hashes)));
    }

    #[test]
    fn total_cf_score_sums_only_matching_cfs() {
        let cf_x265 = compile(
            r#"{
                "name": "x265",
                "specifications": [{
                    "implementation": "ReleaseTitleSpecification",
                    "fields": [{"name": "value", "value": "x265"}]
                }]
            }"#,
        );
        let mut cf_x265 = cf_x265;
        cf_x265.score = 500;

        let cf_anti_noob = compile(
            r#"{
                "name": "anti noob",
                "specifications": [{
                    "implementation": "ReleaseTitleSpecification",
                    "negate": true,
                    "required": true,
                    "fields": [{"name": "value", "value": "GroupB"}]
                }]
            }"#,
        );
        let mut cf_anti_noob = cf_anti_noob;
        cf_anti_noob.score = -1000;

        let hashes = HashSet::new();
        let cls = classification(Source::Web, Resolution::R1080p);

        // Matches x265 and the negated GroupB spec.
        let group_a = candidate("[GroupA] Show - 01 [x265]", "GroupA", 0, "");
        let score = total_cf_score(
            &[cf_x265.clone(), cf_anti_noob.clone()],
            &ctx(&group_a, &cls, &hashes),
        );
        assert_eq!(score, 500 + (-1000));

        // Matches neither.
        let noob = candidate("[GroupB] Show - 01", "GroupB", 0, "");
        let score = total_cf_score(&[cf_x265, cf_anti_noob], &ctx(&noob, &cls, &hashes));
        assert_eq!(score, 0);
    }

    #[test]
    fn total_cf_score_empty_list_is_zero() {
        let hashes = HashSet::new();
        let cand = candidate("x", "", 0, "");
        let cls = classification(Source::Unknown, Resolution::Unknown);
        assert_eq!(total_cf_score(&[], &ctx(&cand, &cls, &hashes)), 0);
    }

    #[test]
    fn empty_specs_cf_matches_every_release_strict_sonarr_parity() {
        // `compile_from_json` never builds one, so construct it by hand.
        let cf = CompiledCustomFormat {
            id: 1,
            name: "empty".to_string(),
            score: 42,
            specs: vec![],
        };
        let hashes = HashSet::new();
        let cand = candidate("anything", "anyone", 0, "");
        let cls = classification(Source::Unknown, Resolution::Unknown);
        assert!(evaluate(&cf, &ctx(&cand, &cls, &hashes)));
    }

    #[test]
    fn total_cf_score_with_breakdown_returns_matching_contributions() {
        let cfs = vec![
            compile_from_json(
                r#"{"name":"x265","specifications":[{"implementation":"ReleaseTitleSpecification","fields":[{"name":"value","value":"x265"}]}]}"#,
                300,
                1,
            )
            .unwrap(),
            compile_from_json(
                r#"{"name":"flac","specifications":[{"implementation":"ReleaseTitleSpecification","fields":[{"name":"value","value":"flac"}]}]}"#,
                150,
                2,
            )
            .unwrap(),
            compile_from_json(
                r#"{"name":"noob","specifications":[{"implementation":"ReleaseGroupSpecification","fields":[{"name":"value","value":"^NoobSubs$"}]}]}"#,
                -1000,
                3,
            )
            .unwrap(),
        ];
        let cand = candidate("[Group] Show - 01 (BD x265 FLAC)", "Group", 0, "");
        let cls = classification(Source::Unknown, Resolution::Unknown);
        let hashes = HashSet::new();
        let (total, breakdown) = total_cf_score_with_breakdown(&cfs, &ctx(&cand, &cls, &hashes));
        assert_eq!(total, 300 + 150);
        assert_eq!(breakdown.len(), 2);
        assert_eq!(breakdown[0].0, "x265");
        assert_eq!(breakdown[0].1, 300);
        assert_eq!(breakdown[1].0, "flac");
        assert_eq!(breakdown[1].1, 150);
    }

    #[test]
    fn total_cf_score_with_breakdown_skips_zero_score_matches() {
        // A zero-score match is left out of the breakdown.
        let cf = compile_from_json(
            r#"{"name":"zero","specifications":[{"implementation":"ReleaseTitleSpecification","fields":[{"name":"value","value":"x265"}]}]}"#,
            0,
            1,
        )
        .unwrap();
        let cand = candidate("Show x265", "", 0, "");
        let cls = classification(Source::Unknown, Resolution::Unknown);
        let hashes = HashSet::new();
        let (total, breakdown) = total_cf_score_with_breakdown(&[cf], &ctx(&cand, &cls, &hashes));
        assert_eq!(total, 0);
        assert!(breakdown.is_empty());
    }

    #[test]
    fn default_seadex_cf_fires_on_seadex_hash_match() {
        // The first default format is the SeaDex boost, at +10000 above
        // every other default.
        const DEFAULTS: &str = include_str!("../../../static/default_custom_formats.json");
        let value: serde_json::Value = serde_json::from_str(DEFAULTS).unwrap();
        let first = &value.as_array().unwrap()[0];
        let score = first.get("score").unwrap().as_i64().unwrap() as i32;
        assert_eq!(score, 10000, "SeaDex CF score must be +10000");
        let cf = compile_from_json(&first.to_string(), score, 1).unwrap();

        let mut hashes = HashSet::new();
        hashes.insert("deadbeef".to_string());
        let cand = candidate("[Group] Show - 01 (BD x265 FLAC)", "Group", 0, "deadbeef");
        let cls = classification(Source::Unknown, Resolution::Unknown);
        assert!(evaluate(&cf, &ctx(&cand, &cls, &hashes)));
        assert!(has_seadex_cf(&[cf]));
    }

    #[test]
    fn default_penalize_8bit_mp4_spares_subsplease_mkv() {
        // The two required specs AND together: an 8-bit `.mkv` is spared
        // by the `.mp4` check.
        const DEFAULTS: &str = include_str!("../../../static/default_custom_formats.json");
        let value: serde_json::Value = serde_json::from_str(DEFAULTS).unwrap();
        // By name, not index, so a reordering can't silently pass.
        let entry = value
            .as_array()
            .unwrap()
            .iter()
            .find(|e| {
                e.get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.contains("8-bit mp4"))
                    .unwrap_or(false)
            })
            .expect("default set must include the 8-bit mp4 penalty CF");
        let cf = compile_from_json(
            &entry.to_string(),
            entry.get("score").unwrap().as_i64().unwrap() as i32,
            1,
        )
        .unwrap();

        let hashes = HashSet::new();
        let cls = classification(Source::Unknown, Resolution::Unknown);

        let sp = candidate(
            "[SubsPlease] Sora wa Akai Kawa no Hotori - 17 (1080p) [0113A1E2].mkv",
            "SubsPlease",
            0,
            "",
        );
        assert!(
            !evaluate(&cf, &ctx(&sp, &cls, &hashes)),
            "SubsPlease mkv must be spared by the 8-bit mp4 penalty"
        );

        let noob = candidate("[Group] ShowX - 01 (1080p 8bit).mp4", "Group", 0, "");
        assert!(
            evaluate(&cf, &ctx(&noob, &cls, &hashes)),
            "an 8-bit mp4 must be caught by the penalty"
        );

        // A 10-bit mp4 fails the required negated 10-bit spec.
        let tenbit_mp4 = candidate(
            "[SomeGroup] ShowX - 01 (1080p 10bit).mp4",
            "SomeGroup",
            0,
            "",
        );
        assert!(
            !evaluate(&cf, &ctx(&tenbit_mp4, &cls, &hashes)),
            "10-bit mp4 must survive the penalty"
        );
    }

    /// The compiled `static/default_custom_formats.json`.
    fn load_default_cfs() -> Vec<CompiledCustomFormat> {
        const DEFAULTS: &str = include_str!("../../../static/default_custom_formats.json");
        let value: serde_json::Value = serde_json::from_str(DEFAULTS).unwrap();
        value
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let score = entry.get("score").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                compile_from_json(&entry.to_string(), score, (i + 1) as i64).unwrap()
            })
            .collect()
    }

    fn make_fixture(
        title: &str,
        group: &str,
        source: Source,
        resolution: Resolution,
        info_hash: &str,
    ) -> (SearchResult, ClassificationResult) {
        let cand = candidate(title, group, 8 * 1024 * 1024 * 1024, info_hash);
        let cls = classification(source, resolution);
        (cand, cls)
    }

    /// The default set's total for a candidate, with no SeaDex hashes.
    fn score_against_defaults(
        cfs: &[CompiledCustomFormat],
        cand: &SearchResult,
        cls: &ClassificationResult,
    ) -> i32 {
        let hashes = HashSet::new();
        total_cf_score(cfs, &ctx(cand, cls, &hashes))
    }

    /// With the default set, a 10-bit BD release beats an 8-bit mp4 by a
    /// wide margin and the whole fixture sorts in the expected order.
    /// Titles are synthetic token blobs: groups come from the `group`
    /// argument, which `ReleaseGroup` specs read.
    #[test]
    fn kizumonogatari_regression_cf_ordering() {
        let cfs = load_default_cfs();
        assert_eq!(cfs.len(), 8, "default CF set must be 8 CFs");

        // Expected totals are computed from the bundled CF scores:
        //   Tier-S BD   = 1200 (S-Tier) + 600 (BD source)
        //               + 300 (10-bit/x265) + 150 (FLAC) = 2250
        //   WEB HEVC    = 100 (Judas) + 300 (hevc/10-bit) = 400
        //   WEB plain   = 500 (SubsPlease)
        //   WEB neutral = 0 (matches no CF)
        //
        // SubsPlease's h264 weekly must outrank a Judas x265 release even
        // with the HEVC bonus.
        let tier_s_bd = make_fixture(
            "fixture-bd-1080p-10bit-x265-flac.mkv",
            "MTBB",
            Source::BluRay,
            Resolution::R1080p,
            "aaaa",
        );
        let web_hevc = make_fixture(
            "fixture-web-1080p-hevc-10bit.mkv",
            "Judas",
            Source::Web,
            Resolution::R1080p,
            "bbbb",
        );
        let web_plain = make_fixture(
            "fixture-web-1080p.mkv",
            "SubsPlease",
            Source::Web,
            Resolution::R1080p,
            "cccc",
        );
        let web_neutral = make_fixture(
            "fixture-web-1080p.mkv",
            "Erai-raws",
            Source::Web,
            Resolution::R1080p,
            "dddd",
        );
        let fixture: Vec<(&str, &SearchResult, &ClassificationResult, i32)> = vec![
            ("Tier-S BD", &tier_s_bd.0, &tier_s_bd.1, 2250),
            ("WEB plain", &web_plain.0, &web_plain.1, 500),
            ("WEB HEVC", &web_hevc.0, &web_hevc.1, 400),
            ("WEB neutral", &web_neutral.0, &web_neutral.1, 0),
        ];

        for (label, cand, cls, expected) in &fixture {
            let got = score_against_defaults(&cfs, cand, cls);
            assert_eq!(
                got, *expected,
                "candidate `{label}` scored {got}, expected {expected}"
            );
        }

        // The fixture is listed in expected descending order.
        let mut sorted: Vec<(&&str, i32)> = fixture
            .iter()
            .map(|(label, cand, cls, _)| (label, score_against_defaults(&cfs, cand, cls)))
            .collect();
        sorted.sort_by_key(|s| std::cmp::Reverse(s.1));
        let labels_in_score_order: Vec<&str> = sorted.iter().map(|(label, _)| **label).collect();
        assert_eq!(
            labels_in_score_order,
            vec!["Tier-S BD", "WEB plain", "WEB HEVC", "WEB neutral",],
            "default CF set must produce the expected regression ordering"
        );
    }

    /// The defaults neither penalize nor reward casual WEB groups; a user
    /// who wants that installs TRaSH's `anime-web-tier-05`.
    #[test]
    fn casual_groups_unpenalised_by_bundled_defaults() {
        let cfs = load_default_cfs();
        let horrible = make_fixture(
            "fixture-web-1080p.mkv",
            "HorribleSubs",
            Source::Web,
            Resolution::R1080p,
            "eeee",
        );
        let noob_8bit = make_fixture(
            "fixture-web-1080p-8bit.mp4",
            "NoobSubs",
            Source::Web,
            Resolution::R1080p,
            "ffff",
        );
        assert_eq!(
            score_against_defaults(&cfs, &horrible.0, &horrible.1),
            0,
            "HorribleSubs WEB must not be penalised by bundled defaults after #12"
        );
        assert_eq!(
            score_against_defaults(&cfs, &noob_8bit.0, &noob_8bit.1),
            -500,
            "NoobSubs 8-bit mp4 must only incur the 8-bit mp4 penalty, not the removed casual-group penalty"
        );
    }

    #[test]
    fn benchmark_100_candidates_8_cfs_under_15ms() {
        // 100 candidates against the default set in under 15 ms (target
        // < 5 ms). Over that means a per-candidate allocation, regex
        // recompile or the like. Asserted only in release builds.
        let cfs = load_default_cfs();

        // Five synthetic candidates round-robin, covering every default
        // format's branches.
        let base_candidates: Vec<(SearchResult, ClassificationResult)> = vec![
            make_fixture(
                "fixture-bd-1080p-10bit-x265-flac.mkv",
                "MTBB",
                Source::BluRay,
                Resolution::R1080p,
                "hash0",
            ),
            make_fixture(
                "fixture-web-1080p-hevc-10bit.mkv",
                "Judas",
                Source::Web,
                Resolution::R1080p,
                "hash1",
            ),
            make_fixture(
                "fixture-web-1080p.mkv",
                "SubsPlease",
                Source::Web,
                Resolution::R1080p,
                "hash2",
            ),
            make_fixture(
                "fixture-web-1080p.mkv",
                "Erai-raws",
                Source::Web,
                Resolution::R1080p,
                "hash3",
            ),
            make_fixture(
                "fixture-web-1080p-8bit.mp4",
                "NoobSubs",
                Source::Unknown,
                Resolution::R1080p,
                "hash4",
            ),
        ];

        let hashes = HashSet::new();
        let iterations = 100usize;
        let start = std::time::Instant::now();
        let mut checksum: i32 = 0;
        for i in 0..iterations {
            let (cand, cls) = &base_candidates[i % base_candidates.len()];
            checksum = checksum.wrapping_add(total_cf_score(&cfs, &ctx(cand, cls, &hashes)));
        }
        let elapsed = start.elapsed();
        // Force the optimizer to keep the loop body.
        std::hint::black_box(checksum);

        let ms = elapsed.as_secs_f64() * 1000.0;
        eprintln!("cf-benchmark: {iterations} candidates × 8 CFs in {ms:.3} ms");

        // Hard threshold only in release. Debug timing is informational.
        if !cfg!(debug_assertions) {
            assert!(
                elapsed < std::time::Duration::from_millis(15),
                "CF evaluation over {iterations} candidates took {ms:.3} ms, \
                 exceeding the 15 ms regression threshold from plan §9"
            );
        }
    }
}
