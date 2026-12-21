//! Layer 4: temporal inference, the weakest pre-download signal.
//!
//! From the series status, its years and whether the release is a batch,
//! emits at most one weak [`SourceEvidence`]:
//!
//! | Situation                                           | Inference       |
//! |-----------------------------------------------------|-----------------|
//! | Currently airing, single-episode release            | Web (0.75)      |
//! | Finished 1+ year ago, batch release                 | BluRay (0.65)   |
//! | Finished this year, single-episode release          | Web (0.70)      |
//! | Otherwise                                           | no signal       |
//!
//! Only years are stored, so the rules compare years. Confidences stay low
//! so this layer sways the aggregator only when the others disagree or are
//! missing.
//!
//! Years since the end come from `end_year`, else `season_year` (the start
//! year). The start year makes a long-running show look ended for years,
//! so that fallback lowers the BluRay rule to 0.55.
//!
//! Pure, no I/O. Runs whenever the caller supplies a
//! [`crate::services::source::SeriesContext`].

use crate::services::source::{Origin, Source, SourceEvidence};

const ORIGIN: Origin = Origin::Temporal;

/// Scale for the BluRay rule when only `season_year` is known (0.65 to 0.55).
const FALLBACK_CONFIDENCE_SCALE: f32 = 0.55 / 0.65;

/// Compute a temporal inference evidence record, if the inputs warrant one.
///
/// - `status`: AniList-style status (`RELEASING`, `FINISHED`, ...), matched
///   case-insensitively.
/// - `season_year`: the start year, used when `end_year` is unknown.
/// - `end_year`: the year the series finished airing.
/// - `is_batch`: a season or batch pack rather than one episode.
/// - `today_year`: the current year, injected for tests.
pub fn classify_temporal(
    status: &str,
    season_year: Option<i32>,
    end_year: Option<i32>,
    is_batch: bool,
    today_year: i32,
) -> Option<SourceEvidence> {
    let status_norm = status.trim().to_ascii_uppercase();

    // Rule 1: airing + single episode is Web (simulcast). A batch of an
    // airing show is a re-encode, not a BD pack, so it gets nothing.
    if status_norm == "RELEASING" && !is_batch {
        return Some(SourceEvidence::new(
            Source::Web,
            0.75,
            ORIGIN,
            "airing + single episode",
        ));
    }

    // AniList says FINISHED / CANCELLED, Jikan "Finished Airing" normalized
    // to FINISHED_AIRING.
    let is_finished = matches!(
        status_norm.as_str(),
        "FINISHED" | "FINISHED_AIRING" | "CANCELLED"
    );
    if !is_finished {
        return None;
    }

    let (reference_year, using_fallback) = match end_year {
        Some(y) => (y, false),
        None => (season_year?, true),
    };

    let years_since_end = today_year - reference_year;

    // Rule 2: finished 1+ year ago + batch is BluRay. Home video usually
    // lands 3 to 6 months after the TV run ends.
    if years_since_end >= 1 && is_batch {
        let confidence = if using_fallback {
            0.65 * FALLBACK_CONFIDENCE_SCALE
        } else {
            0.65
        };
        let detail = if using_fallback {
            "finished 1+ year ago + batch (start-year fallback)"
        } else {
            "finished 1+ year ago + batch"
        };
        return Some(SourceEvidence::new(
            Source::BluRay,
            confidence,
            ORIGIN,
            detail,
        ));
    }

    // Rule 3: finished this year + single episode is Web, the BD not being
    // out yet. Only with a real end_year: a start year this year can't
    // tell a finished show from one still running.
    if !using_fallback && years_since_end == 0 && !is_batch {
        return Some(SourceEvidence::new(
            Source::Web,
            0.70,
            ORIGIN,
            "finished this year + single episode",
        ));
    }

    None
}

// ───────────────────────────────────────────────────────────────────────────
// Tests
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airing_single_episode_is_web() {
        let ev = classify_temporal("RELEASING", Some(2026), None, false, 2026).unwrap();
        assert_eq!(ev.source, Source::Web);
        assert!((ev.confidence - 0.75).abs() < 1e-4);
        assert_eq!(ev.origin, Origin::Temporal);
    }

    #[test]
    fn airing_status_is_case_insensitive() {
        assert!(classify_temporal("releasing", Some(2026), None, false, 2026).is_some());
        assert!(classify_temporal("Releasing", Some(2026), None, false, 2026).is_some());
        assert!(classify_temporal("  RELEASING  ", Some(2026), None, false, 2026).is_some());
    }

    #[test]
    fn airing_batch_release_emits_nothing() {
        assert!(classify_temporal("RELEASING", Some(2026), None, true, 2026).is_none());
    }

    #[test]
    fn finished_1_year_ago_batch_is_bluray() {
        let ev = classify_temporal("FINISHED", Some(2024), Some(2024), true, 2026).unwrap();
        assert_eq!(ev.source, Source::BluRay);
        assert!((ev.confidence - 0.65).abs() < 1e-4);
    }

    #[test]
    fn finished_many_years_ago_batch_is_bluray() {
        let ev = classify_temporal("FINISHED", Some(2015), Some(2015), true, 2026).unwrap();
        assert_eq!(ev.source, Source::BluRay);
    }

    #[test]
    fn cancelled_counts_as_finished() {
        let ev = classify_temporal("CANCELLED", Some(2024), Some(2024), true, 2026).unwrap();
        assert_eq!(ev.source, Source::BluRay);
    }

    #[test]
    fn jikan_finished_airing_counts_as_finished() {
        let ev = classify_temporal("FINISHED_AIRING", Some(2024), Some(2024), true, 2026).unwrap();
        assert_eq!(ev.source, Source::BluRay);
    }

    #[test]
    fn finished_1_year_ago_single_episode_emits_nothing() {
        // A year on, a single episode could be either source.
        assert!(classify_temporal("FINISHED", Some(2024), Some(2024), false, 2026).is_none());
    }

    #[test]
    fn finished_this_year_single_episode_is_web() {
        let ev = classify_temporal("FINISHED", Some(2026), Some(2026), false, 2026).unwrap();
        assert_eq!(ev.source, Source::Web);
        assert!((ev.confidence - 0.70).abs() < 1e-4);
    }

    #[test]
    fn finished_this_year_batch_emits_nothing() {
        // Could be an early BD or a collected web rip.
        assert!(classify_temporal("FINISHED", Some(2026), Some(2026), true, 2026).is_none());
    }

    #[test]
    fn unknown_status_emits_nothing() {
        assert!(classify_temporal("NOT_YET_RELEASED", Some(2026), None, false, 2026).is_none());
        assert!(classify_temporal("HIATUS", Some(2026), None, false, 2026).is_none());
        assert!(classify_temporal("", Some(2026), None, false, 2026).is_none());
        assert!(classify_temporal("gibberish", Some(2026), None, false, 2026).is_none());
    }

    #[test]
    fn finished_without_year_emits_nothing() {
        assert!(classify_temporal("FINISHED", None, None, true, 2026).is_none());
        assert!(classify_temporal("FINISHED", None, None, false, 2026).is_none());
    }

    #[test]
    fn airing_without_year_still_fires() {
        assert!(classify_temporal("RELEASING", None, None, false, 2026).is_some());
    }

    #[test]
    fn future_series_year_clamps_gracefully() {
        let ev = classify_temporal("FINISHED", Some(2027), Some(2027), true, 2026);
        assert!(ev.is_none());
    }

    #[test]
    fn evidence_records_include_readable_detail() {
        let ev = classify_temporal("RELEASING", Some(2026), None, false, 2026).unwrap();
        assert!(!ev.detail.is_empty());
        assert!(ev.detail.contains("airing"));
    }

    #[test]
    fn end_year_preferred_over_season_year() {
        // Started 2015, ended 2025: full confidence, not the fallback's.
        let ev = classify_temporal("FINISHED", Some(2015), Some(2025), true, 2026).unwrap();
        assert_eq!(ev.source, Source::BluRay);
        assert!(
            (ev.confidence - 0.65).abs() < 1e-4,
            "end_year path should emit full confidence, got {}",
            ev.confidence
        );
    }

    #[test]
    fn season_year_fallback_uses_reduced_confidence() {
        let ev = classify_temporal("FINISHED", Some(2024), None, true, 2026).unwrap();
        assert_eq!(ev.source, Source::BluRay);
        assert!(
            (ev.confidence - 0.55).abs() < 1e-3,
            "fallback confidence should be ~0.55, got {}",
            ev.confidence
        );
        assert!(ev.detail.contains("fallback"));
    }

    #[test]
    fn fallback_does_not_fire_finished_this_year_web_rule() {
        assert!(classify_temporal("FINISHED", Some(2026), None, false, 2026).is_none());
    }
}
