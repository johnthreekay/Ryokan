//! Sonarr Custom Format JSON to the compiled form. Regexes compile once
//! here, never on the scoring path.
//!
//! - `fields` is accepted in both shapes: an array of `{name, value}`
//!   (Sonarr's UI and API) and an object (TRaSH-Guides JSON).
//! - .NET regex idioms fancy-regex rejects are rewritten by
//!   `sonarr_to_rust_regex`.
//! - `Ryokan.SeaDexBestSpecification` and the bare
//!   `SeaDexBestSpecification` are both accepted.

use super::{CompiledCustomFormat, CompiledSpec, Resolution, SpecKind};

/// Compile one Custom Format's JSON. Unsupported specs are dropped, but
/// the format is refused when that would change its meaning:
/// - every spec was unsupported (TRaSH's `BR-DISK`, only a
///   `QualityModifierSpecification`): no specs would match everything.
/// - a `required` spec was unsupported: its group's rule would change.
pub fn compile_from_json(raw: &str, score: i32, id: i64) -> Result<CompiledCustomFormat, String> {
    let v: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("CF JSON parse: {e}"))?;

    let name = v
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or_else(|| "CF missing name".to_string())?
        .to_string();

    let specs_json = v
        .get("specifications")
        .and_then(|s| s.as_array())
        .ok_or_else(|| "CF missing specifications".to_string())?;

    let original_spec_count = specs_json.len();
    let mut specs: Vec<CompiledSpec> = Vec::new();
    let mut dropped_required: Option<String> = None;

    for spec_v in specs_json {
        let implementation = spec_v
            .get("implementation")
            .and_then(|i| i.as_str())
            .unwrap_or("");
        let negate = spec_v
            .get("negate")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let required = spec_v
            .get("required")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        // Either `fields` shape (see `field_value`). Absent is `Null`,
        // which reads as "no such field".
        let null_fields = serde_json::Value::Null;
        let fields: &serde_json::Value = spec_v.get("fields").unwrap_or(&null_fields);

        let kind: SpecKind = match implementation {
            "ReleaseTitleSpecification" => {
                let value = field_str(fields, "value")?;
                // Sonarr matches case-insensitively.
                let rewritten = sonarr_to_rust_regex(&value);
                let re = fancy_regex::Regex::new(&format!("(?i){rewritten}"))
                    .map_err(|e| format!("ReleaseTitle regex: {e}"))?;
                SpecKind::ReleaseTitle { regex: re }
            }
            "ReleaseGroupSpecification" => {
                let value = field_str(fields, "value")?;
                let rewritten = sonarr_to_rust_regex(&value);
                let re = fancy_regex::Regex::new(&format!("(?i){rewritten}"))
                    .map_err(|e| format!("ReleaseGroup regex: {e}"))?;
                SpecKind::ReleaseGroup { regex: re }
            }
            "SizeSpecification" => {
                // `min` / `max` in GB, as in Sonarr's SizeSpecification.
                let min = field_f64(fields, "min").unwrap_or(0.0);
                let max = field_f64(fields, "max").unwrap_or(f64::INFINITY);
                const GB: f64 = 1024.0 * 1024.0 * 1024.0;
                SpecKind::Size {
                    min_bytes: (min * GB) as i64,
                    max_bytes: if max.is_finite() {
                        (max * GB) as i64
                    } else {
                        i64::MAX
                    },
                }
            }
            "ResolutionSpecification" => {
                let value = field_i64(fields, "value")? as i32;
                SpecKind::Resolution {
                    value: Resolution::from_int(value),
                }
            }
            "SourceSpecification" => {
                let value = field_i64(fields, "value")?;
                // TelevisionRaw (2) has no anime mapping. Dropped like an
                // unknown implementation, so the required rule applies.
                if value == 2 || !(0..=7).contains(&value) {
                    tracing::warn!(
                        "custom_formats: skipping SourceSpecification(value={value}) on CF `{name}`"
                    );
                    if required && dropped_required.is_none() {
                        dropped_required = Some(format!("SourceSpecification(value={value})"));
                    }
                    continue;
                }
                SpecKind::Source {
                    sonarr_value: value as u8,
                }
            }
            // The namespaced form is what export writes; the bare form
            // is from older Ryokan exports.
            "Ryokan.SeaDexBestSpecification" | "SeaDexBestSpecification" => SpecKind::SeaDexBest,
            other => {
                tracing::warn!(
                    "custom_formats: skipping unsupported spec `{other}` on CF `{name}`"
                );
                if required && dropped_required.is_none() {
                    dropped_required = Some(other.to_string());
                }
                continue;
            }
        };

        specs.push(CompiledSpec {
            kind,
            negate,
            required,
        });
    }

    // No specs left would match every release.
    if original_spec_count > 0 && specs.is_empty() {
        return Err(format!(
            "all {original_spec_count} specifications unsupported — CF `{name}` cannot be \
             represented in Ryokan and was rejected to avoid a vacuous-match CF"
        ));
    }
    if let Some(label) = dropped_required {
        return Err(format!(
            "required=true specification `{label}` was dropped — CF `{name}` semantics \
             cannot be preserved and the CF was rejected"
        ));
    }

    Ok(CompiledCustomFormat {
        id,
        name,
        score,
        specs,
    })
}

/// Rewrite a .NET regex into one fancy-regex accepts, with the same
/// meaning: a bare `[` inside a character class is a literal in .NET
/// (TRaSH's `[([]dual[])]`) but a nested class to regex-syntax, so it is
/// escaped. A `]` leading a class is already a literal to both. Escapes
/// are copied through untouched.
fn sonarr_to_rust_regex(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 4);
    let mut chars = pattern.chars().peekable();
    let mut in_class = false;
    // True right after `[` (or `[^`), where a `]` is a literal.
    let mut just_opened = false;

    while let Some(c) = chars.next() {
        if c == '\\' {
            out.push(c);
            if let Some(n) = chars.next() {
                out.push(n);
            }
            just_opened = false;
            continue;
        }

        if !in_class {
            out.push(c);
            if c == '[' {
                in_class = true;
                just_opened = true;
            }
        } else if c == '^' && just_opened {
            out.push(c);
        } else if c == ']' && !just_opened {
            out.push(c);
            in_class = false;
        } else if c == '[' {
            out.push('\\');
            out.push('[');
            just_opened = false;
        } else {
            out.push(c);
            just_opened = false;
        }
    }

    out
}

/// A named field from either `fields` shape: Sonarr's API array
/// (`[{"name": "value", "value": X}]`) or TRaSH-Guides' object
/// (`{"value": X, "min": Y}`).
fn field_value<'a>(fields: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    if let Some(arr) = fields.as_array() {
        for f in arr {
            if f.get("name").and_then(|n| n.as_str()) == Some(name) {
                return f.get("value");
            }
        }
        None
    } else if let Some(obj) = fields.as_object() {
        obj.get(name)
    } else {
        None
    }
}

fn field_str(fields: &serde_json::Value, name: &str) -> Result<String, String> {
    field_value(fields, name)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("field `{name}` missing"))
}

fn field_i64(fields: &serde_json::Value, name: &str) -> Result<i64, String> {
    field_value(fields, name)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| format!("field `{name}` missing"))
}

fn field_f64(fields: &serde_json::Value, name: &str) -> Option<f64> {
    // `"min": 5` or `"min": 5.0`.
    field_value(fields, name).and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|n| n as f64)))
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::compile;
    use super::super::{Resolution, SpecKind};
    use super::{compile_from_json, sonarr_to_rust_regex};

    #[test]
    fn parse_release_title_spec() {
        let json = r#"{
            "name": "x265 preference",
            "specifications": [
                {
                    "name": "x265",
                    "implementation": "ReleaseTitleSpecification",
                    "implementationName": "Release Title",
                    "negate": false,
                    "required": false,
                    "fields": [{"name": "value", "value": "x265"}]
                }
            ]
        }"#;
        let cf = compile(json);
        assert_eq!(cf.name, "x265 preference");
        assert_eq!(cf.specs.len(), 1);
        assert!(matches!(cf.specs[0].kind, SpecKind::ReleaseTitle { .. }));
    }

    #[test]
    fn parse_size_spec_converts_gb_to_bytes() {
        let json = r#"{
            "name": "5-20 GB",
            "specifications": [
                {
                    "implementation": "SizeSpecification",
                    "fields": [
                        {"name": "min", "value": 5},
                        {"name": "max", "value": 20}
                    ]
                }
            ]
        }"#;
        let cf = compile(json);
        if let SpecKind::Size {
            min_bytes,
            max_bytes,
        } = cf.specs[0].kind
        {
            const GB: i64 = 1024 * 1024 * 1024;
            assert_eq!(min_bytes, 5 * GB);
            assert_eq!(max_bytes, 20 * GB);
        } else {
            panic!("expected Size spec");
        }
    }

    #[test]
    fn parse_resolution_spec_uses_from_int() {
        let json = r#"{
            "name": "1080p",
            "specifications": [
                {
                    "implementation": "ResolutionSpecification",
                    "fields": [{"name": "value", "value": 1080}]
                }
            ]
        }"#;
        let cf = compile(json);
        assert!(matches!(
            cf.specs[0].kind,
            SpecKind::Resolution {
                value: Resolution::R1080p
            }
        ));
    }

    #[test]
    fn parse_source_spec_webdl() {
        let json = r#"{
            "name": "WEB-DL",
            "specifications": [
                {
                    "implementation": "SourceSpecification",
                    "fields": [{"name": "value", "value": 3}]
                }
            ]
        }"#;
        let cf = compile(json);
        assert!(matches!(
            cf.specs[0].kind,
            SpecKind::Source { sonarr_value: 3 }
        ));
    }

    #[test]
    fn parse_source_spec_rejects_television_raw() {
        // TelevisionRaw (2) is dropped, leaving no specs.
        let json = r#"{
            "name": "tv raw only",
            "specifications": [
                {
                    "implementation": "SourceSpecification",
                    "fields": [{"name": "value", "value": 2}]
                }
            ]
        }"#;
        let err = compile_from_json(json, 0, 1).unwrap_err();
        assert!(err.contains("all 1 specifications unsupported"));
    }

    #[test]
    fn parse_source_spec_rejects_out_of_range() {
        let json = r#"{
            "name": "bogus",
            "specifications": [
                {
                    "implementation": "SourceSpecification",
                    "fields": [{"name": "value", "value": 42}]
                }
            ]
        }"#;
        let err = compile_from_json(json, 0, 1).unwrap_err();
        assert!(err.contains("all 1 specifications unsupported"));
    }

    #[test]
    fn parse_seadex_best_namespaced_and_bare() {
        let namespaced = r#"{
            "name": "seadex new",
            "specifications": [
                {
                    "implementation": "Ryokan.SeaDexBestSpecification",
                    "fields": []
                }
            ]
        }"#;
        let bare = r#"{
            "name": "seadex old",
            "specifications": [
                {
                    "implementation": "SeaDexBestSpecification",
                    "fields": []
                }
            ]
        }"#;
        assert!(matches!(
            compile(namespaced).specs[0].kind,
            SpecKind::SeaDexBest
        ));
        assert!(matches!(compile(bare).specs[0].kind, SpecKind::SeaDexBest));
    }

    #[test]
    fn parse_rejects_all_unsupported() {
        // TRaSH's `BR-DISK` shape: only an unsupported spec type.
        let json = r#"{
            "name": "BR-DISK",
            "specifications": [
                {
                    "implementation": "QualityModifierSpecification",
                    "fields": [{"name": "value", "value": 6}]
                }
            ]
        }"#;
        let err = compile_from_json(json, -10000, 1).unwrap_err();
        assert!(
            err.contains("all 1 specifications unsupported"),
            "error should mention vacuous-match guard: {err}"
        );
    }

    #[test]
    fn parse_rejects_dropped_required_spec() {
        let json = r#"{
            "name": "english x265",
            "specifications": [
                {
                    "implementation": "ReleaseTitleSpecification",
                    "fields": [{"name": "value", "value": "x265"}]
                },
                {
                    "implementation": "LanguageSpecification",
                    "required": true,
                    "fields": [{"name": "value", "value": 1}]
                }
            ]
        }"#;
        let err = compile_from_json(json, 0, 1).unwrap_err();
        assert!(err.contains("LanguageSpecification"), "got: {err}");
        assert!(err.contains("required=true"), "got: {err}");
    }

    #[test]
    fn parse_rejects_invalid_regex() {
        let json = r#"{
            "name": "bad regex",
            "specifications": [
                {
                    "implementation": "ReleaseTitleSpecification",
                    "fields": [{"name": "value", "value": "[unclosed"}]
                }
            ]
        }"#;
        assert!(compile_from_json(json, 0, 1).is_err());
    }

    #[test]
    fn parse_rejects_missing_name() {
        let json = r#"{"specifications": []}"#;
        assert!(compile_from_json(json, 0, 1).is_err());
    }

    #[test]
    fn parse_rejects_missing_specifications_key() {
        let json = r#"{"name": "lonely"}"#;
        assert!(compile_from_json(json, 0, 1).is_err());
    }

    #[test]
    fn default_custom_formats_json_compiles_every_cf() {
        // A typo in `static/default_custom_formats.json` would silently
        // break the Install Defaults button.
        const DEFAULTS: &str = include_str!("../../../static/default_custom_formats.json");
        let value: serde_json::Value =
            serde_json::from_str(DEFAULTS).expect("defaults file is valid JSON");
        let entries = value
            .as_array()
            .expect("defaults file top-level must be an array");
        assert_eq!(
            entries.len(),
            8,
            "bundled default CFs after the SubsPlease/Judas split into two CFs"
        );
        for (i, entry) in entries.iter().enumerate() {
            let name = entry
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("(missing)");
            let score = entry.get("score").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let raw = entry.to_string();
            compile_from_json(&raw, score, (i + 1) as i64)
                .unwrap_or_else(|e| panic!("default CF `{name}` failed to compile: {e}"));
        }
    }

    #[test]
    fn compile_rejects_cf_with_only_unsupported_spec() {
        // TRaSH's real `BR-DISK`: only a `QualityModifierSpecification`.
        let json = r#"{
            "name": "BR-DISK",
            "specifications": [
                {
                    "name": "BR-DISK modifier",
                    "implementation": "QualityModifierSpecification",
                    "negate": false,
                    "required": false,
                    "fields": [{"name":"value","value":1}]
                }
            ]
        }"#;
        let err = compile_from_json(json, 100, 1).unwrap_err();
        assert!(
            err.contains("all 1 specifications unsupported"),
            "error must mention the all-unsupported rejection, got: {err}"
        );
    }

    #[test]
    fn compile_rejects_cf_with_dropped_required_spec() {
        let json = r#"{
            "name": "Multi-Audio",
            "specifications": [
                {
                    "name": "Title",
                    "implementation": "ReleaseTitleSpecification",
                    "negate": false,
                    "required": false,
                    "fields": [{"name":"value","value":"x265"}]
                },
                {
                    "name": "Language",
                    "implementation": "LanguageSpecification",
                    "negate": false,
                    "required": true,
                    "fields": [{"name":"value","value":10}]
                }
            ]
        }"#;
        let err = compile_from_json(json, 100, 1).unwrap_err();
        assert!(
            err.contains("required=true") && err.contains("dropped"),
            "error must mention the dropped-required rejection, got: {err}"
        );
    }

    #[test]
    fn round_trip_preserves_trash_metadata() {
        // TRaSH's extension fields (`trash_id`, `trash_scores`,
        // `trash_description`, `includeCustomFormatWhenRenaming`) survive
        // storing and exporting the raw JSON.
        let json = r#"{
            "trash_id": "ed38b0b3-1e57-47bc-b0e1-abcdef012345",
            "trash_scores": {"default": 500},
            "trash_description": "Prefer x265 encodes over x264",
            "name": "x265 preference",
            "includeCustomFormatWhenRenaming": false,
            "specifications": [
                {
                    "name": "x265",
                    "implementation": "ReleaseTitleSpecification",
                    "implementationName": "Release Title",
                    "negate": false,
                    "required": false,
                    "fields": [{"name": "value", "value": "x265"}]
                }
            ]
        }"#;

        let cf = compile_from_json(json, 500, 42).expect("fixture CF must compile");
        assert_eq!(cf.name, "x265 preference");

        // What export does to each stored row. `Value` equality ignores
        // object key order and whitespace, not array order.
        let parsed_in: serde_json::Value = serde_json::from_str(json).unwrap();
        let reserialized = serde_json::to_string(&parsed_in).unwrap();
        let parsed_out: serde_json::Value = serde_json::from_str(&reserialized).unwrap();
        assert_eq!(
            parsed_in, parsed_out,
            "raw JSON must round-trip as equal Value trees"
        );

        assert_eq!(
            parsed_out.get("trash_id").and_then(|v| v.as_str()),
            Some("ed38b0b3-1e57-47bc-b0e1-abcdef012345")
        );
        assert_eq!(
            parsed_out
                .get("trash_scores")
                .and_then(|v| v.get("default"))
                .and_then(|v| v.as_i64()),
            Some(500)
        );
        assert_eq!(
            parsed_out.get("trash_description").and_then(|v| v.as_str()),
            Some("Prefer x265 encodes over x264")
        );
        assert_eq!(
            parsed_out
                .get("includeCustomFormatWhenRenaming")
                .and_then(|v| v.as_bool()),
            Some(false)
        );
    }

    #[test]
    fn sonarr_rewrite_escapes_literal_lbracket_in_class() {
        // From TRaSH's `anime-dual-audio`.
        let rewritten = sonarr_to_rust_regex(r"[([]dual[])]");
        assert_eq!(rewritten, r"[(\[]dual[])]");
        assert!(fancy_regex::Regex::new(&rewritten).is_ok());
    }

    #[test]
    fn sonarr_rewrite_passes_through_class_leading_rbracket() {
        // A `]` right after `[` is a literal to regex-syntax too.
        let rewritten = sonarr_to_rust_regex(r"[])]");
        assert_eq!(rewritten, r"[])]");
        assert!(fancy_regex::Regex::new(&rewritten).is_ok());
    }

    #[test]
    fn sonarr_rewrite_preserves_escapes_and_negation() {
        let src = r"[^\.ab]";
        assert_eq!(sonarr_to_rust_regex(src), src);
        assert!(fancy_regex::Regex::new(src).is_ok());
    }

    #[test]
    fn sonarr_rewrite_leaves_non_class_lbracket_alone() {
        // Escaped brackets outside a class pass through.
        let src = r"\[text\]";
        assert_eq!(sonarr_to_rust_regex(src), src);
    }

    #[test]
    fn sonarr_rewrite_handles_multiple_classes_in_same_pattern() {
        // Two separate classes in one pattern, both with literal `[`.
        let rewritten = sonarr_to_rust_regex(r"[[a][[b]");
        assert_eq!(rewritten, r"[\[a][\[b]");
        assert!(fancy_regex::Regex::new(&rewritten).is_ok());
    }

    // TRaSH-Guides anime Custom Formats, vendored in
    // `tests/fixtures/trash-guides-anime/` (synced with TRaSH-Guides
    // `e7c97a67`, 2026-09-28, from `docs/json/sonarr/cf/`), in the shapes
    // TRaSH ships: object-form `fields`, `trash_*` fields,
    // `LanguageSpecification` as a soft hint. To add one, add the file and
    // an `include_str!` line. A `required` LanguageSpecification fails the
    // parse on purpose: Ryokan refuses to drop a gating spec.
    const TRASH_ANIME_FIXTURES: &[(&str, &str)] = &[
        (
            "10bit",
            include_str!("../../../tests/fixtures/trash-guides-anime/10bit.json"),
        ),
        (
            "anime-bd-tier-01",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-bd-tier-01.json"),
        ),
        (
            "anime-bd-tier-02",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-bd-tier-02.json"),
        ),
        (
            "anime-bd-tier-03",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-bd-tier-03.json"),
        ),
        (
            "anime-bd-tier-04",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-bd-tier-04.json"),
        ),
        (
            "anime-bd-tier-05",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-bd-tier-05.json"),
        ),
        (
            "anime-bd-tier-06",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-bd-tier-06.json"),
        ),
        (
            "anime-bd-tier-07",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-bd-tier-07.json"),
        ),
        (
            "anime-bd-tier-08",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-bd-tier-08.json"),
        ),
        (
            "anime-dual-audio",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-dual-audio.json"),
        ),
        (
            "anime-lq-groups",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-lq-groups.json"),
        ),
        (
            "anime-raws",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-raws.json"),
        ),
        (
            "anime-web-tier-01",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-web-tier-01.json"),
        ),
        (
            "anime-web-tier-02",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-web-tier-02.json"),
        ),
        (
            "anime-web-tier-03",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-web-tier-03.json"),
        ),
        (
            "anime-web-tier-04",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-web-tier-04.json"),
        ),
        (
            "anime-web-tier-05",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-web-tier-05.json"),
        ),
        (
            "anime-web-tier-06",
            include_str!("../../../tests/fixtures/trash-guides-anime/anime-web-tier-06.json"),
        ),
        (
            "bad-dual-groups",
            include_str!("../../../tests/fixtures/trash-guides-anime/bad-dual-groups.json"),
        ),
        (
            "dubs-only",
            include_str!("../../../tests/fixtures/trash-guides-anime/dubs-only.json"),
        ),
        (
            "fansub",
            include_str!("../../../tests/fixtures/trash-guides-anime/fansub.json"),
        ),
        (
            "fastsub",
            include_str!("../../../tests/fixtures/trash-guides-anime/fastsub.json"),
        ),
        (
            "uncensored",
            include_str!("../../../tests/fixtures/trash-guides-anime/uncensored.json"),
        ),
        (
            "v0",
            include_str!("../../../tests/fixtures/trash-guides-anime/v0.json"),
        ),
        (
            "v1",
            include_str!("../../../tests/fixtures/trash-guides-anime/v1.json"),
        ),
        (
            "v2",
            include_str!("../../../tests/fixtures/trash-guides-anime/v2.json"),
        ),
        (
            "v3",
            include_str!("../../../tests/fixtures/trash-guides-anime/v3.json"),
        ),
        (
            "v4",
            include_str!("../../../tests/fixtures/trash-guides-anime/v4.json"),
        ),
    ];

    /// A failure means the object-form `fields` reader regressed (every
    /// fixture fails), a new unsupported spec arrived as `required`, or a
    /// .NET regex fancy-regex can't take.
    #[test]
    fn trash_anime_fixtures_all_parse() {
        assert_eq!(
            TRASH_ANIME_FIXTURES.len(),
            28,
            "fixture count drift: update the set and this assertion together"
        );

        let mut failures: Vec<(String, String)> = Vec::new();
        for (label, raw) in TRASH_ANIME_FIXTURES {
            match compile_from_json(raw, 0, 1) {
                Ok(cf) => {
                    assert!(
                        !cf.specs.is_empty(),
                        "fixture `{label}` compiled to zero specs — vacuous CF"
                    );
                }
                Err(e) => failures.push(((*label).to_string(), e)),
            }
        }

        assert!(
            failures.is_empty(),
            "trash-guides anime fixtures failed to parse:\n{}",
            failures
                .iter()
                .map(|(name, err)| format!("  - {name}: {err}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    /// Names the file and implementation when TRaSH-Guides ships a spec
    /// type Ryokan doesn't know, so someone decides whether to support it.
    #[test]
    fn trash_anime_fixtures_use_only_known_implementations() {
        // Kept in step with `compile_from_json`'s match. The unsupported
        // `LanguageSpecification` is listed because a non-required one is
        // dropped on purpose.
        const KNOWN: &[&str] = &[
            "ReleaseTitleSpecification",
            "ReleaseGroupSpecification",
            "SourceSpecification",
            "ResolutionSpecification",
            "SizeSpecification",
            "LanguageSpecification",
            "SeaDexBestSpecification",
            "Ryokan.SeaDexBestSpecification",
        ];

        let mut unknowns: Vec<(String, String)> = Vec::new();
        for (label, raw) in TRASH_ANIME_FIXTURES {
            let v: serde_json::Value = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("fixture `{label}` is not valid JSON: {e}"));
            let specs = v
                .get("specifications")
                .and_then(|s| s.as_array())
                .unwrap_or_else(|| panic!("fixture `{label}` has no specifications array"));
            for s in specs {
                let impl_name = s
                    .get("implementation")
                    .and_then(|i| i.as_str())
                    .unwrap_or("<missing>");
                if !KNOWN.contains(&impl_name) {
                    unknowns.push(((*label).to_string(), impl_name.to_string()));
                }
            }
        }

        assert!(
            unknowns.is_empty(),
            "trash-guides anime fixtures reference unknown implementations — \
             either add parser support or update the KNOWN list with a rationale:\n{}",
            unknowns
                .iter()
                .map(|(name, imp)| format!("  - {name}: {imp}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    /// Re-exporting a TRaSH-Guides format and parsing it again gives the
    /// same compiled format.
    #[test]
    fn trash_anime_fixtures_roundtrip_json() {
        for (label, raw) in TRASH_ANIME_FIXTURES {
            let first = compile_from_json(raw, 0, 1)
                .unwrap_or_else(|e| panic!("fixture `{label}` failed first parse: {e}"));

            // The raw JSON, as export hands back the stored `json`
            // column; the compiled form is lossy.
            let value: serde_json::Value = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("fixture `{label}` not valid JSON on re-read: {e}"));
            let reserialized = serde_json::to_string(&value)
                .unwrap_or_else(|e| panic!("fixture `{label}` failed to re-serialize: {e}"));

            let second = compile_from_json(&reserialized, 0, 1)
                .unwrap_or_else(|e| panic!("fixture `{label}` failed round-trip parse: {e}"));

            assert_eq!(
                first.specs.len(),
                second.specs.len(),
                "fixture `{label}`: spec count drifted across round-trip \
                 ({} → {})",
                first.specs.len(),
                second.specs.len()
            );
            assert_eq!(
                first.name, second.name,
                "fixture `{label}`: name drifted across round-trip"
            );
        }
    }

    /// Catches the parser silently dropping more specs across the set.
    #[test]
    fn trash_anime_fixtures_surviving_spec_counts_are_stable() {
        let mut total_surviving = 0usize;
        for (label, raw) in TRASH_ANIME_FIXTURES {
            let cf = compile_from_json(raw, 0, 1)
                .unwrap_or_else(|e| panic!("fixture `{label}` failed to parse: {e}"));
            assert!(
                !cf.specs.is_empty(),
                "fixture `{label}` compiled to zero surviving specs"
            );
            total_surviving += cf.specs.len();
        }
        // A floor well under the 504 seen at vendoring, so upstream churn
        // doesn't fail it but a mass drop does.
        assert!(
            total_surviving >= 200,
            "surviving-spec count dropped to {total_surviving} — expected \
             at least 200 across the 28-file fixture set (saw 504 at vendor \
             time). Investigate before updating this floor."
        );
    }
}
