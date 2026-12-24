//! Search scoring: the base rescore ([`rescore_for_auto_search`]) and
//! the Custom Format and SeaDex overlay on top ([`apply_cf_seadex_overlay`]).

use std::collections::HashSet;

use crate::models::config::Config;
use crate::services::custom_formats::{self, CompiledCustomFormat, EvalContext};
use crate::services::numbering::Numbering;
use crate::services::nyaa::SearchResult;
use crate::services::quality;
use crate::services::scoring::ScoreComponent;
use crate::services::seadex;
use crate::services::source::{self, ClassificationResult, Resolution, Source};

use super::aliases::holds_name;
use super::{
    IdentityVerdict, MatchKind, SearchTarget, distinctive_overlap_ratio, normalize_title, token_set,
};
use crate::services::release_title::{self, SeriesAnchors};

/// A fuzzy title match loses to an otherwise-equal verbatim one, and so
/// does anything a fallback pass (extended aliases, franchise roots)
/// found. Sized to beat the popularity tiebreakers (seeder tiers spread
/// 20, trusted 10) and lose to every quality signal (source step 40,
/// resolution step 60, preferred group 30 per rank, episode match 40), so
/// a fuzzy 1080p still outranks a verbatim 720p and a fuzzy-only pool
/// still grabs. The CF floor reads only the CF subtotal, so these never
/// drop a candidate.
pub(super) const FUZZY_MATCH_PENALTY: i32 = -25;
pub(super) const FALLBACK_PHASE_PENALTY: i32 = -10;

/// `services::identify` found another entry of the franchise that fits
/// the release better (a rival, kept only on the interactive lists) or
/// as well (a tie, kept everywhere). A rival costs more than a fuzzy
/// match on a fallback pass, so it sorts below the target's own releases
/// of the same quality; a tie's cost is a tiebreaker.
pub(super) const IDENTITY_RIVAL_PENALTY: i32 = -40;
pub(super) const IDENTITY_TIE_PENALTY: i32 = -10;

/// Apply the Custom Format and SeaDex overlay to a base score: `None`
/// when the CF subtotal is under the minimum score. The caller turns the
/// SeaDex boost off when a CF uses `SeaDexBestSpecification`
/// (`seadex_gates`), so the two never count twice.
///
/// Logs one `tracing::debug!` line per candidate
/// (`RUST_LOG=ryokan::auto_search::scoring=debug`). Not the DB log: at
/// 50-200 candidates a search that flooded the `logs` table.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_cf_seadex_overlay(
    base: i32,
    result: &SearchResult,
    classification: &ClassificationResult,
    cfs: &[CompiledCustomFormat],
    seadex_hashes: &HashSet<String>,
    seadex_boost_enabled: bool,
    minimum_score: i32,
) -> Option<i32> {
    apply_cf_seadex_overlay_with_breakdown(
        base,
        result,
        classification,
        cfs,
        seadex_hashes,
        seadex_boost_enabled,
        minimum_score,
    )
    .map(|(score, _)| score)
}

/// [`apply_cf_seadex_overlay`] plus the per-CF and SeaDex breakdown
/// entries, for `SearchResult::score_breakdown`.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_cf_seadex_overlay_with_breakdown(
    base: i32,
    result: &SearchResult,
    classification: &ClassificationResult,
    cfs: &[CompiledCustomFormat],
    seadex_hashes: &HashSet<String>,
    seadex_boost_enabled: bool,
    minimum_score: i32,
) -> Option<(i32, Vec<ScoreComponent>)> {
    let ctx = EvalContext {
        result,
        classification,
        seadex_hashes,
    };
    // The breakdown variant, so the log line can name the CFs.
    let (cf, breakdown) = custom_formats::total_cf_score_with_breakdown(cfs, &ctx);
    let seadex_bonus = if seadex_boost_enabled
        && !result.info_hash.is_empty()
        && seadex_hashes.contains(&result.info_hash.to_ascii_lowercase())
    {
        seadex::SEADEX_SCORE_BOOST
    } else {
        0
    };

    let below_floor = cf < minimum_score;
    // Saturating: each term can be large, and a wrapped sum would sink
    // the candidate.
    let final_score = base.saturating_add(cf).saturating_add(seadex_bonus);

    let detail =
        format_scoring_detail(base, cf, &breakdown, seadex_bonus, final_score, below_floor);
    tracing::debug!(
        target: "ryokan::auto_search::scoring",
        title = %result.title,
        "{}",
        detail
    );

    if below_floor {
        return None;
    }

    let mut components: Vec<ScoreComponent> = breakdown
        .into_iter()
        .map(|(name, delta)| ScoreComponent {
            label: format!("CF: {name}"),
            delta,
            detail: None,
        })
        .collect();
    if seadex_bonus != 0 {
        components.push(ScoreComponent {
            label: "SeaDex Best".to_string(),
            delta: seadex_bonus,
            detail: Some("release flagged isBest by releases.moe".to_string()),
        });
    }

    Some((final_score, components))
}

/// The overlay's debug log line:
///
/// `base=85, cf=+420 [10bit x265 +200, FLAC audio +120, Preferred Groups: MTBB +100], seadex=0, final=505`
///
/// No brackets when no CF matched, and ` DROPPED(below minimum_score
/// floor)` at the end for a candidate under the floor.
fn format_scoring_detail(
    base: i32,
    cf: i32,
    breakdown: &[(String, i32)],
    seadex_bonus: i32,
    final_score: i32,
    below_floor: bool,
) -> String {
    let cf_section = if breakdown.is_empty() {
        format!("cf={cf:+}")
    } else {
        let parts: Vec<String> = breakdown
            .iter()
            .map(|(name, score)| format!("{name} {score:+}"))
            .collect();
        format!("cf={:+} [{}]", cf, parts.join(", "))
    };
    let mut out = format!("base={base}, {cf_section}, seadex={seadex_bonus}, final={final_score}");
    if below_floor {
        out.push_str(" DROPPED(below minimum_score floor)");
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rescore_for_auto_search(
    result: &SearchResult,
    classification: &ClassificationResult,
    config: &Config,
    aliases: &[String],
    anchors: &SeriesAnchors,
    target: &SearchTarget,
    expected_season: i32,
    is_finished: bool,
    finished_mode: quality::FinishedSeriesMode,
    preferred_source: Source,
    preferred_resolution: Resolution,
    cutoff_source: Source,
    cutoff_resolution: Resolution,
    numbering: impl Into<Numbering>,
) -> i32 {
    rescore_for_auto_search_with_breakdown(
        result,
        classification,
        config,
        aliases,
        anchors,
        target,
        expected_season,
        is_finished,
        finished_mode,
        preferred_source,
        preferred_resolution,
        cutoff_source,
        cutoff_resolution,
        numbering,
        false, // batch_search_mode
    )
    .0
}

/// [`rescore_for_auto_search`] plus the components added to the
/// scraper's base score.
///
/// `batch_search_mode`: every candidate is a batch
/// (`collect_scored_batches_for_target`), so the batch penalties and the
/// Movie / OVA bonus, which would move every row alike, are left out.
#[allow(clippy::too_many_arguments, clippy::cognitive_complexity)]
pub(super) fn rescore_for_auto_search_with_breakdown(
    result: &SearchResult,
    classification: &ClassificationResult,
    config: &Config,
    aliases: &[String],
    anchors: &SeriesAnchors,
    target: &SearchTarget,
    expected_season: i32,
    is_finished: bool,
    finished_mode: quality::FinishedSeriesMode,
    preferred_source: Source,
    preferred_resolution: Resolution,
    cutoff_source: Source,
    cutoff_resolution: Resolution,
    numbering: impl Into<Numbering>,
    batch_search_mode: bool,
) -> (i32, Vec<ScoreComponent>) {
    let numbering = numbering.into();
    let absolute_offset = numbering.absolute_offset();
    let mut score = result.score;
    let mut parts: Vec<ScoreComponent> = Vec::new();
    let mut add =
        |parts: &mut Vec<ScoreComponent>, label: &str, delta: i32, detail: Option<String>| {
            if delta == 0 {
                return;
            }
            score += delta;
            parts.push(ScoreComponent {
                label: label.to_string(),
                delta,
                detail,
            });
        };
    let lower = result.title.to_lowercase();
    let normalized_title = normalize_title(&result.title);
    let title_tokens = token_set(&normalized_title);

    let best_overlap = aliases
        .iter()
        .map(|alias| {
            let normalized_alias = normalize_title(alias);
            if normalized_alias.is_empty() {
                0.0
            } else if holds_name(&normalized_title, &normalized_alias) {
                1.0
            } else {
                // The title gate's ratio, so the two agree.
                distinctive_overlap_ratio(&title_tokens, &token_set(&normalized_alias))
            }
        })
        .fold(0.0f32, f32::max);
    let overlap_delta = (best_overlap * 40.0) as i32;
    add(
        &mut parts,
        "Title alias match",
        overlap_delta,
        Some(format!(
            "{:.0}% of best alias tokens matched",
            best_overlap * 100.0
        )),
    );

    // Always listed, even at zero, so every breakdown says how the title
    // matched and which pass found it.
    if let Some(p) = &result.match_provenance {
        let delta = match p.kind {
            MatchKind::Fuzzy => FUZZY_MATCH_PENALTY,
            MatchKind::Verbatim | MatchKind::SeadexCurated => 0,
        } + if p.phase.is_fallback() {
            FALLBACK_PHASE_PENALTY
        } else {
            0
        };
        let detail = Some(p.summary());
        if delta == 0 {
            parts.push(ScoreComponent {
                label: "Title match confidence".to_string(),
                delta: 0,
                detail,
            });
        } else {
            add(&mut parts, "Title match confidence", delta, detail);
        }
        if let Some(identity) = &p.identity
            && let Some(entry) = identity.looks_like()
        {
            let (delta, detail) = match identity.verdict {
                IdentityVerdict::Rival => (IDENTITY_RIVAL_PENALTY, format!("looks like {entry}")),
                _ => (IDENTITY_TIE_PENALTY, format!("fits {entry} as well")),
            };
            add(&mut parts, "Franchise identity", delta, Some(detail));
        }
    }

    // Season mismatch, by the gate's own `season_allowed` rule.
    let release = release_title::parse(&result.title);
    if !numbering.season_allowed(&release, expected_season, anchors) {
        add(
            &mut parts,
            "Season mismatch",
            -100,
            Some(format!("release season ≠ expected S{expected_season:02}")),
        );
    }

    match target {
        SearchTarget::Single => {
            if !batch_search_mode
                && (lower.contains("movie") || lower.contains("special") || lower.contains("ova"))
            {
                add(&mut parts, "Movie / special / OVA", 8, None);
            }
            if result.is_batch && !batch_search_mode {
                add(&mut parts, "Batch penalty (single target)", -5, None);
            }
        }
        SearchTarget::Episode(ep) => {
            if result.is_batch {
                if !batch_search_mode {
                    add(
                        &mut parts,
                        "Batch penalty (episode target)",
                        -20,
                        Some("single-episode grab preferred".to_string()),
                    );
                }
            } else {
                add(&mut parts, "Single-episode target", 10, None);
            }
            let parsed = release.for_series(anchors).episodes;
            // The number the series' numbering reads as the target: a
            // split part's `- 06` is its episode 5. The detail names the
            // number it was released as.
            // A pack's run may reach back into an earlier part, as the
            // gate reads it (`pack_episode_match`).
            let matched = numbering.for_release(&release, &parsed).filter(|reading| {
                if result.is_batch && parsed.len() > 2 {
                    reading.pack_accepts(&parsed, *ep)
                } else {
                    reading.accepts(&parsed, *ep)
                }
            });
            if let Some(reading) = matched {
                let detail = match reading.reading {
                    crate::services::numbering::Reading::Absolute => {
                        format!(
                            "release covers episode {ep} (numbered {})",
                            ep.saturating_add(reading.offset)
                        )
                    }
                    _ => format!("release covers episode {ep}"),
                };
                add(&mut parts, "Episode number match", 40, Some(detail));
            } else if absolute_offset > 0 && !parsed.is_empty() {
                // Under an offset, a number that is neither reading of
                // the target is another episode (the franchise pass).
                add(
                    &mut parts,
                    "Wrong episode number",
                    -1000,
                    Some("franchise-pass release doesn't match target ep".to_string()),
                );
            } else if absolute_offset > 0 && parsed.is_empty() {
                add(
                    &mut parts,
                    "Unparseable episode number",
                    -500,
                    Some("franchise-pass release with no parseable ep".to_string()),
                );
            }
        }
    }

    let group_bonus = quality::preferred_group_bonus(
        &result.group,
        &quality::parse_group_list(&config.preferred_groups),
    );
    add(&mut parts, "Preferred group (auto)", group_bonus, None);

    // Classification-aware quality scoring.
    let classification_delta = source::score_classification(
        classification,
        preferred_source,
        preferred_resolution,
        cutoff_source,
        cutoff_resolution,
    );
    add(
        &mut parts,
        "Source / resolution fit",
        classification_delta,
        Some(format!(
            "{} {}",
            classification.source.as_str(),
            classification.resolution.as_str()
        )),
    );

    // A finished series that prefers BD.
    if is_finished
        && finished_mode == quality::FinishedSeriesMode::PreferBd
        && classification.source == Source::BluRay
    {
        add(
            &mut parts,
            "Finished series BD bonus",
            35,
            Some("finished series + prefer_bd + BluRay source".to_string()),
        );
    }

    (score, parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_scoring_detail_matches_plan_docs_example() {
        // The exact line, so log greps stay stable. The CF names are
        // opaque labels.
        let breakdown = vec![
            ("10bit x265".to_string(), 200),
            ("FLAC audio".to_string(), 120),
            ("Preferred Groups: MTBB".to_string(), 100),
        ];
        let s = format_scoring_detail(85, 420, &breakdown, 0, 505, false);
        assert_eq!(
            s,
            "base=85, cf=+420 [10bit x265 +200, FLAC audio +120, Preferred Groups: MTBB +100], seadex=0, final=505"
        );
    }
    #[test]
    fn format_scoring_detail_empty_breakdown_drops_bracket_section() {
        // No CF matched: no brackets.
        let s = format_scoring_detail(50, 0, &[], 0, 50, false);
        assert_eq!(s, "base=50, cf=+0, seadex=0, final=50");
    }
    #[test]
    fn format_scoring_detail_negative_cf_has_sign_and_marks_drop() {
        let breakdown = vec![("Casual group penalty".to_string(), -1000)];
        let s = format_scoring_detail(20, -1000, &breakdown, 0, -980, true);
        assert_eq!(
            s,
            "base=20, cf=-1000 [Casual group penalty -1000], seadex=0, final=-980 DROPPED(below minimum_score floor)"
        );
    }
    #[test]
    fn format_scoring_detail_surfaces_seadex_bonus() {
        // The SeaDex bonus shows apart from the CF total.
        let breakdown = vec![("x265".to_string(), 300)];
        let s = format_scoring_detail(60, 300, &breakdown, 10000, 10360, false);
        assert_eq!(s, "base=60, cf=+300 [x265 +300], seadex=10000, final=10360");
    }

    // ----- apply_cf_seadex_overlay_with_breakdown -----

    fn candidate(title: &str, info_hash: &str) -> SearchResult {
        crate::services::custom_formats::test_helpers::candidate(title, "GroupX", 0, info_hash)
    }

    fn cls(source: Source, resolution: Resolution) -> ClassificationResult {
        crate::services::custom_formats::test_helpers::classification(source, resolution)
    }

    #[test]
    fn overlay_passes_through_base_when_no_cfs_or_seadex() {
        let r = candidate("[GroupX] Show 01 [1080p].mkv", "abc");
        let c = cls(Source::Web, Resolution::R1080p);
        let seadex = HashSet::new();

        let (final_score, parts) =
            apply_cf_seadex_overlay_with_breakdown(100, &r, &c, &[], &seadex, true, 0).unwrap();
        assert_eq!(final_score, 100);
        assert!(parts.is_empty());
    }

    #[test]
    fn overlay_drops_candidate_below_minimum_score_floor() {
        // Empty CF list ⇒ cf=0. With minimum_score=1, 0 < 1 ⇒ drop.
        let r = candidate("garbage", "abc");
        let c = cls(Source::Unknown, Resolution::Unknown);
        let seadex = HashSet::new();
        let result = apply_cf_seadex_overlay_with_breakdown(50, &r, &c, &[], &seadex, true, 1);
        assert!(result.is_none());
    }

    #[test]
    fn overlay_adds_seadex_bonus_on_hash_match_when_enabled() {
        let hash = "DEADBEEF";
        let r = candidate("title", hash);
        let c = cls(Source::Web, Resolution::R1080p);
        let mut seadex = HashSet::new();
        seadex.insert(hash.to_ascii_lowercase());

        let (final_score, parts) =
            apply_cf_seadex_overlay_with_breakdown(20, &r, &c, &[], &seadex, true, 0).unwrap();
        assert_eq!(
            final_score,
            20 + crate::services::seadex::SEADEX_SCORE_BOOST
        );
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].label, "SeaDex Best");
        assert_eq!(parts[0].delta, crate::services::seadex::SEADEX_SCORE_BOOST);
    }

    #[test]
    fn overlay_skips_seadex_bonus_when_disabled() {
        let hash = "DEADBEEF";
        let r = candidate("title", hash);
        let c = cls(Source::Web, Resolution::R1080p);
        let mut seadex = HashSet::new();
        seadex.insert(hash.to_ascii_lowercase());

        let (final_score, parts) = apply_cf_seadex_overlay_with_breakdown(
            20,
            &r,
            &c,
            &[],
            &seadex,
            /*enabled*/ false,
            0,
        )
        .unwrap();
        assert_eq!(final_score, 20);
        assert!(parts.is_empty());
    }

    #[test]
    fn overlay_skips_seadex_when_info_hash_empty_even_if_set_membership_would_match() {
        // An empty hash never earns the boost, even with an empty string
        // in the set.
        let r = candidate("title", ""); // empty hash
        let c = cls(Source::Web, Resolution::R1080p);
        let mut seadex = HashSet::new();
        seadex.insert(String::new()); // pathological membership
        let (final_score, parts) =
            apply_cf_seadex_overlay_with_breakdown(20, &r, &c, &[], &seadex, true, 0).unwrap();
        assert_eq!(final_score, 20);
        assert!(parts.is_empty());
    }

    // ----- rescore_for_auto_search_with_breakdown -----

    fn default_config() -> Config {
        Config::default()
    }

    fn rescore(
        result: &SearchResult,
        classification: &ClassificationResult,
        target: &SearchTarget,
        is_finished: bool,
        finished_mode: quality::FinishedSeriesMode,
        absolute_offset: impl Into<Numbering>,
        batch_search_mode: bool,
    ) -> (i32, Vec<ScoreComponent>) {
        rescore_for_auto_search_with_breakdown(
            result,
            classification,
            &default_config(),
            &["Show".to_string()],
            &SeriesAnchors::new(&["Show"]),
            target,
            1,
            is_finished,
            finished_mode,
            Source::Web,
            Resolution::R1080p,
            Source::Hdtv,
            Resolution::R720p,
            absolute_offset,
            batch_search_mode,
        )
    }

    /// A split part's `- 06` is its episode 5: no match for episode 6,
    /// and `- 07` earns it with the number it was released as.
    #[test]
    fn rescore_matches_a_split_part_on_its_absolute_number_only() {
        use crate::services::numbering::{NumberingSetting, OffsetSource};
        let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic);
        let c = cls(Source::Web, Resolution::R1080p);
        let parts = |title: &str| {
            let mut r = candidate(title, "h1");
            r.is_batch = false;
            rescore(
                &r,
                &c,
                &SearchTarget::Episode(6),
                false,
                quality::FinishedSeriesMode::SameAsAiring,
                sbr,
                false,
            )
            .1
        };
        let seven = parts("[GroupX] Show - 07 [1080p].mkv");
        let matched = seven
            .iter()
            .find(|p| p.label == "Episode number match")
            .expect("- 07 is episode 6");
        assert_eq!(
            matched.detail.as_deref(),
            Some("release covers episode 6 (numbered 7)")
        );
        let six = parts("[GroupX] Show - 06 [1080p].mkv");
        assert!(
            six.iter().all(|p| p.label != "Episode number match"),
            "{six:?}"
        );
        assert!(
            six.iter().any(|p| p.label == "Wrong episode number"),
            "{six:?}"
        );
    }

    /// The gate admits `S06E07` for Steel Ball Run 2nd - 3rd STAGE (TVDB
    /// season 6, its split confirmed there), so scoring must not dock it
    /// as a Season Mismatch. A tag of any other season still is.
    #[test]
    fn rescore_does_not_dock_the_split_seasons_tag() {
        use crate::services::numbering::{NumberingSetting, OffsetSource, TagSeason};
        let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic)
            .with_tag_season(Some(TagSeason {
                season: 6,
                prior: 1,
            }));
        let c = cls(Source::Web, Resolution::R1080p);
        let labels = |title: &str, numbering: Numbering| -> Vec<String> {
            let mut r = candidate(title, "h1");
            r.is_batch = false;
            rescore(
                &r,
                &c,
                &SearchTarget::Episode(6),
                false,
                quality::FinishedSeriesMode::SameAsAiring,
                numbering,
                false,
            )
            .1
            .into_iter()
            .map(|p| p.label)
            .collect()
        };
        let tagged = labels("[Grp] Show - S06E07 [1080p].mkv", sbr);
        assert!(
            !tagged.contains(&"Season mismatch".to_string()),
            "{tagged:?}"
        );
        assert!(
            tagged.contains(&"Episode number match".to_string()),
            "{tagged:?}"
        );
        let other = labels("[Grp] Show - S05E07 [1080p].mkv", sbr);
        assert!(other.contains(&"Season mismatch".to_string()), "{other:?}");
        let unconfirmed = labels("[Grp] Show - S06E07 [1080p].mkv", sbr.with_tag_season(None));
        assert!(
            unconfirmed.contains(&"Season mismatch".to_string()),
            "{unconfirmed:?}"
        );
    }

    #[test]
    fn rescore_episode_target_rewards_episode_match_and_single_episode_bonus() {
        let mut r = candidate("[GroupX] Show - 05 [1080p].mkv", "h1");
        r.score = 100;
        r.is_batch = false;
        let c = cls(Source::Web, Resolution::R1080p);
        let (score, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(5),
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            0,
            false,
        );

        let labels: Vec<_> = parts.iter().map(|p| p.label.as_str()).collect();
        assert!(labels.contains(&"Single-episode target"), "{labels:?}");
        assert!(labels.contains(&"Episode number match"), "{labels:?}");
        assert!(labels.contains(&"Title alias match"), "{labels:?}");
        // At least the single-episode and episode-match bonuses.
        assert!(score >= 100 + 10 + 40, "got {score}");
    }

    #[test]
    fn rescore_reads_a_bare_episode_after_the_series_name() {
        // EternalAnimes' dashless `_05_` earns the episode match; a number
        // inside the title (`Show 2 (BD)`) does not.
        let c = cls(Source::Web, Resolution::R1080p);
        let labels = |title: &str| -> Vec<String> {
            let mut r = candidate(title, "h1");
            r.score = 0;
            r.is_batch = false;
            let (_, parts) = rescore(
                &r,
                &c,
                &SearchTarget::Episode(5),
                false,
                quality::FinishedSeriesMode::SameAsAiring,
                0,
                false,
            );
            parts.into_iter().map(|p| p.label).collect()
        };
        assert!(
            labels("[EA]Show_05_[1920x1080][HEVC].mkv")
                .contains(&"Episode number match".to_string())
        );
        assert!(!labels("[Group] Show 5 (BD 1080p)").contains(&"Episode number match".to_string()));
    }

    #[test]
    fn rescore_episode_target_penalizes_batch_when_not_batch_search_mode() {
        let mut r = candidate("[GroupX] Show 01-12 Batch [1080p].mkv", "h1");
        r.score = 0;
        r.is_batch = true;
        let c = cls(Source::Web, Resolution::R1080p);
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(5),
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            0,
            /* batch_search_mode */ false,
        );
        let batch_pen = parts
            .iter()
            .find(|p| p.label.starts_with("Batch penalty"))
            .expect("expected batch penalty in non-batch-search mode");
        assert_eq!(batch_pen.delta, -20);
    }

    #[test]
    fn rescore_suppresses_batch_penalty_in_batch_search_mode() {
        let mut r = candidate("[GroupX] Show 01-12 Batch [1080p].mkv", "h1");
        r.score = 0;
        r.is_batch = true;
        let c = cls(Source::Web, Resolution::R1080p);
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(5),
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            0,
            /* batch_search_mode */ true,
        );
        assert!(
            !parts.iter().any(|p| p.label.starts_with("Batch penalty")),
            "batch_search_mode must suppress batch penalty: {parts:?}"
        );
    }

    #[test]
    fn rescore_buries_franchise_pass_release_with_wrong_episode_number() {
        // With an offset, a number matching neither reading is buried.
        let mut r = candidate("[GroupX] Other Show - 99 [1080p].mkv", "h1");
        r.score = 0;
        r.is_batch = false;
        let c = cls(Source::Web, Resolution::R1080p);
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(5),
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            10,
            false,
        );
        let pen = parts
            .iter()
            .find(|p| p.label == "Wrong episode number")
            .expect("expected -1000 burial");
        assert_eq!(pen.delta, -1000);
    }

    #[test]
    fn rescore_buries_unparseable_episode_in_franchise_pass() {
        // With an offset and no number: -500, softer than a wrong number,
        // since a film release names none.
        let mut r = candidate("[GroupX] Show Movie [1080p].mkv", "h1");
        r.score = 0;
        r.is_batch = false;
        let c = cls(Source::Web, Resolution::R1080p);
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(5),
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            10,
            false,
        );
        let pen = parts
            .iter()
            .find(|p| p.label == "Unparseable episode number")
            .expect("expected -500 burial");
        assert_eq!(pen.delta, -500);
    }

    #[test]
    fn rescore_single_target_movie_bonus_outside_batch_mode() {
        let mut r = candidate("[GroupX] Show The Movie [1080p].mkv", "h1");
        r.score = 0;
        r.is_batch = false;
        let c = cls(Source::Web, Resolution::R1080p);
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Single,
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            0,
            false,
        );
        let bonus = parts
            .iter()
            .find(|p| p.label == "Movie / special / OVA")
            .expect("movie bonus");
        assert_eq!(bonus.delta, 8);
    }

    #[test]
    fn rescore_finished_series_bd_bonus_only_with_prefer_bd_mode_and_bluray_source() {
        let mut r = candidate("[GroupX] Show 01 BD [1080p].mkv", "h1");
        r.score = 0;
        let c = cls(Source::BluRay, Resolution::R1080p);

        // Wrong mode: no BD bonus.
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(1),
            true,
            quality::FinishedSeriesMode::SameAsAiring,
            0,
            false,
        );
        assert!(!parts.iter().any(|p| p.label == "Finished series BD bonus"));

        // PreferBd, BluRay, finished: bonus.
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(1),
            true,
            quality::FinishedSeriesMode::PreferBd,
            0,
            false,
        );
        let bd_bonus = parts
            .iter()
            .find(|p| p.label == "Finished series BD bonus")
            .expect("BD bonus");
        assert_eq!(bd_bonus.delta, 35);

        // PreferBd and BluRay but airing: no bonus.
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(1),
            false,
            quality::FinishedSeriesMode::PreferBd,
            0,
            false,
        );
        assert!(!parts.iter().any(|p| p.label == "Finished series BD bonus"));
    }

    #[test]
    fn rescore_season_mismatch_applies_minus_100() {
        // Expected season 1, the title says S03.
        let mut r = candidate("[GroupX] Show S03E05 [1080p].mkv", "h1");
        r.score = 0;
        let c = cls(Source::Web, Resolution::R1080p);
        let (_, parts) = rescore_for_auto_search_with_breakdown(
            &r,
            &c,
            &default_config(),
            &["Show".to_string()],
            &SeriesAnchors::new(&["Show"]),
            &SearchTarget::Episode(5),
            1,
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            Source::Web,
            Resolution::R1080p,
            Source::Hdtv,
            Resolution::R720p,
            0,
            false,
        );
        let pen = parts
            .iter()
            .find(|p| p.label == "Season mismatch")
            .expect("season-mismatch penalty");
        assert_eq!(pen.delta, -100);
    }

    // ----- Title Match Confidence -----

    fn stamped(
        title: &str,
        kind: MatchKind,
        phase: crate::services::auto_search::MatchPhase,
    ) -> SearchResult {
        let mut r = candidate(title, "h1");
        r.score = 100;
        r.is_batch = false;
        r.match_provenance = Some(crate::services::auto_search::MatchProvenance {
            phase,
            kind,
            alias: "Show".to_string(),
            ratio: 1.0,
            identity: None,
        });
        r
    }

    fn confidence_delta(parts: &[ScoreComponent]) -> i32 {
        parts
            .iter()
            .find(|p| p.label == "Title match confidence")
            .expect("confidence line is always present for a stamped candidate")
            .delta
    }

    #[test]
    fn verbatim_candidate_outranks_equal_fuzzy_candidate() {
        use crate::services::auto_search::MatchPhase;
        let c = cls(Source::Web, Resolution::R1080p);
        let title = "[GroupX] Show - 05 [1080p].mkv";
        let verbatim = stamped(title, MatchKind::Verbatim, MatchPhase::Primary);
        let fuzzy = stamped(title, MatchKind::Fuzzy, MatchPhase::Primary);
        let run = |r: &SearchResult| {
            rescore(
                r,
                &c,
                &SearchTarget::Episode(5),
                false,
                quality::FinishedSeriesMode::SameAsAiring,
                0,
                false,
            )
        };
        let (score_v, parts_v) = run(&verbatim);
        let (score_f, parts_f) = run(&fuzzy);
        assert_eq!(
            score_v - score_f,
            -FUZZY_MATCH_PENALTY,
            "gap must be the fuzzy penalty"
        );
        assert_eq!(confidence_delta(&parts_v), 0);
        assert_eq!(confidence_delta(&parts_f), FUZZY_MATCH_PENALTY);
        let detail = parts_f
            .iter()
            .find(|p| p.label == "Title match confidence")
            .and_then(|p| p.detail.clone())
            .unwrap_or_default();
        assert!(detail.starts_with("Fuzzy alias match"), "{detail}");
    }

    #[test]
    fn fallback_phase_penalty_stacks_with_fuzzy() {
        use crate::services::auto_search::MatchPhase;
        let c = cls(Source::Web, Resolution::R1080p);
        let title = "[GroupX] Show - 05 [1080p].mkv";
        let run = |r: &SearchResult| {
            rescore(
                r,
                &c,
                &SearchTarget::Episode(5),
                false,
                quality::FinishedSeriesMode::SameAsAiring,
                0,
                false,
            )
            .1
        };
        assert_eq!(
            confidence_delta(&run(&stamped(
                title,
                MatchKind::Fuzzy,
                MatchPhase::Extended
            ))),
            FUZZY_MATCH_PENALTY + FALLBACK_PHASE_PENALTY
        );
        assert_eq!(
            confidence_delta(&run(&stamped(
                title,
                MatchKind::Verbatim,
                MatchPhase::Franchise
            ))),
            FALLBACK_PHASE_PENALTY
        );
        assert_eq!(
            confidence_delta(&run(&stamped(
                title,
                MatchKind::Verbatim,
                MatchPhase::BdProbe
            ))),
            0
        );
    }

    #[test]
    fn seadex_curated_gets_no_confidence_penalty() {
        use crate::services::auto_search::MatchPhase;
        let c = cls(Source::Web, Resolution::R1080p);
        let r = stamped(
            "[GroupX] Show - 05 [1080p].mkv",
            MatchKind::SeadexCurated,
            MatchPhase::SeadexSeed,
        );
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(5),
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            0,
            false,
        );
        assert_eq!(confidence_delta(&parts), 0);
    }

    #[test]
    fn unstamped_candidate_has_no_confidence_line() {
        let mut r = candidate("[GroupX] Show - 05 [1080p].mkv", "h1");
        r.score = 100;
        let c = cls(Source::Web, Resolution::R1080p);
        let (_, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(5),
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            0,
            false,
        );
        assert!(parts.iter().all(|p| p.label != "Title match confidence"));
    }

    #[test]
    fn breakdown_deltas_sum_to_the_score_change() {
        use crate::services::auto_search::MatchPhase;
        let c = cls(Source::Web, Resolution::R1080p);
        let r = stamped(
            "[GroupX] Show - 05 [1080p].mkv",
            MatchKind::Fuzzy,
            MatchPhase::Extended,
        );
        let (score, parts) = rescore(
            &r,
            &c,
            &SearchTarget::Episode(5),
            false,
            quality::FinishedSeriesMode::SameAsAiring,
            0,
            false,
        );
        let sum: i32 = parts.iter().map(|p| p.delta).sum();
        assert_eq!(score - r.score, sum, "{parts:?}");
    }

    #[test]
    fn alias_overlap_uses_distinctive_tokens() {
        // "the animation" overlaps the alias but names nothing: no credit
        // (and zero deltas are not listed).
        let c = cls(Source::Web, Resolution::R1080p);
        let aliases = ["Risa THE ANIMATION".to_string()];
        let score_for = |title: &str| {
            let mut r = candidate(title, "h1");
            r.score = 0;
            rescore_for_auto_search_with_breakdown(
                &r,
                &c,
                &default_config(),
                &aliases,
                &SeriesAnchors::new(&aliases),
                &SearchTarget::Single,
                1,
                false,
                quality::FinishedSeriesMode::SameAsAiring,
                Source::Web,
                Resolution::R1080p,
                Source::Hdtv,
                Resolution::R720p,
                0,
                false,
            )
            .1
        };
        let generic = score_for("[GroupX] Other Show The Animation - 01 [1080p].mkv");
        assert!(
            generic.iter().all(|p| p.label != "Title alias match"),
            "{generic:?}"
        );
        let distinctive = score_for("[GroupX] Risa Something - 01 [1080p].mkv");
        let alias_part = distinctive
            .iter()
            .find(|p| p.label == "Title alias match")
            .expect("the distinctive token alone is a full match");
        assert_eq!(alias_part.delta, 40);
    }

    #[test]
    fn an_alias_that_normalizes_to_nothing_earns_no_alias_match() {
        // An empty normalized alias is a substring of every title.
        let c = cls(Source::Web, Resolution::R1080p);
        let parts_for = |aliases: &[String], title: &str| {
            let mut r = candidate(title, "h1");
            r.score = 0;
            rescore_for_auto_search_with_breakdown(
                &r,
                &c,
                &default_config(),
                aliases,
                &SeriesAnchors::new(aliases),
                &SearchTarget::Single,
                1,
                false,
                quality::FinishedSeriesMode::SameAsAiring,
                Source::Web,
                Resolution::R1080p,
                Source::Hdtv,
                Resolution::R720p,
                0,
                false,
            )
            .1
        };
        let kaiju = "[GroupX] Kaiju No. 8 - 01 (1080p) [ABCD1234].mkv";
        let punctuation = parts_for(&["!!!".to_string()], kaiju);
        assert!(
            punctuation.iter().all(|p| p.label != "Title alias match"),
            "{punctuation:?}"
        );
        // AniList's English `[Oshi No Ko]` keeps its text: no credit on
        // another show, full credit on its own.
        let oshi = ["[Oshi No Ko]".to_string()];
        let other = parts_for(&oshi, kaiju);
        assert!(
            other.iter().all(|p| p.label != "Title alias match"),
            "{other:?}"
        );
        let own = parts_for(&oshi, "[GroupX] Oshi no Ko - 05 (1080p) [ABCD1234].mkv");
        let alias_part = own
            .iter()
            .find(|p| p.label == "Title alias match")
            .expect("its own release matches");
        assert_eq!(alias_part.delta, 40);
    }

    #[test]
    fn a_rival_or_a_tie_costs_a_franchise_identity_line() {
        use crate::services::auto_search::{IdentityNote, IdentityVerdict, MatchPhase};
        let c = cls(Source::Web, Resolution::R1080p);
        let parts_for = |verdict: Option<IdentityVerdict>| {
            let mut r = stamped(
                "[G] Show - 05 [1080p].mkv",
                MatchKind::Verbatim,
                MatchPhase::Primary,
            );
            if let Some(verdict) = verdict {
                r.match_provenance.as_mut().unwrap().identity = Some(IdentityNote {
                    verdict,
                    entry: Some(2),
                    entry_title: "Show 2nd Season".to_string(),
                    tier: None,
                });
            }
            rescore(
                &r,
                &c,
                &SearchTarget::Episode(5),
                false,
                quality::FinishedSeriesMode::SameAsAiring,
                0,
                false,
            )
            .1
        };
        let line = |parts: &[ScoreComponent]| {
            parts
                .iter()
                .find(|p| p.label == "Franchise identity")
                .map(|p| (p.delta, p.detail.clone().unwrap_or_default()))
        };
        assert_eq!(
            line(&parts_for(Some(IdentityVerdict::Rival))),
            Some((
                IDENTITY_RIVAL_PENALTY,
                "looks like Show 2nd Season".to_string()
            ))
        );
        assert_eq!(
            line(&parts_for(Some(IdentityVerdict::Ambiguous))),
            Some((
                IDENTITY_TIE_PENALTY,
                "fits Show 2nd Season as well".to_string()
            ))
        );
        assert_eq!(line(&parts_for(Some(IdentityVerdict::Target))), None);
        assert_eq!(line(&parts_for(None)), None);
    }
}
