use serde::{Deserialize, Serialize};

/// What to do for finished series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FinishedSeriesMode {
    /// Same as airing: grab the best available.
    SameAsAiring,
    /// Search for BD first, fall back to WEB if none is found.
    PreferBd,
    /// Only BD or above, never WEB.
    BdOnly,
}

impl FinishedSeriesMode {
    pub fn from_str(s: &str) -> Self {
        match s {
            "prefer_bd" => FinishedSeriesMode::PreferBd,
            "bd_only" => FinishedSeriesMode::BdOnly,
            _ => FinishedSeriesMode::SameAsAiring,
        }
    }
}

/// Score bonus or penalty for a release group. `preferred_groups` is in
/// priority order, first most preferred.
pub fn preferred_group_bonus(group: &str, preferred_groups: &[String]) -> i32 {
    if preferred_groups.is_empty() {
        return 0;
    }
    if group.trim().is_empty() {
        return -15;
    }
    for (idx, preferred) in preferred_groups.iter().enumerate() {
        if preferred.eq_ignore_ascii_case(group.trim()) {
            return 180 - (idx as i32 * 30);
        }
    }
    -40
}

/// Whether a release of `size_bytes` can't hold one episode of `minutes`:
/// less than about 64 kbit/s, which the sound alone takes. A preview, or
/// subtitles without the video. An unknown size (0) or length is no answer.
pub fn too_small_for_an_episode(size_bytes: i64, minutes: Option<i32>) -> bool {
    const BYTES_PER_MINUTE: i64 = 512 * 1024;
    size_bytes > 0
        && minutes.is_some_and(|minutes| size_bytes < i64::from(minutes) * BYTES_PER_MINUTE)
}

/// Split a comma-separated group list, trimmed, empty entries dropped.
pub fn parse_group_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

/// Nyaa search categories for an AniList format: MUSIC is AMV (1_1) plus
/// Audio (2_0). Anything else is English-translated (1_2), or Anime All (1_0)
/// with `allow_non_english`.
pub fn nyaa_categories_for_format(format: &str, allow_non_english: bool) -> Vec<String> {
    if format == "MUSIC" {
        vec!["1_1".to_string(), "2_0".to_string()]
    } else if allow_non_english {
        vec!["1_0".to_string()]
    } else {
        vec!["1_2".to_string()]
    }
}

/// Build Nyaa search queries to probe for BD releases of a series.
pub fn bd_probe_queries(aliases: &[String]) -> Vec<String> {
    let mut queries = Vec::new();
    for alias in aliases {
        queries.push(format!("{} bluray", alias));
        queries.push(format!("{} BD", alias));
        queries.push(format!("{} BDRip", alias));
        queries.push(format!("{} remux", alias));
    }
    queries
}

/// Build Nyaa search queries that target batch releases. For a popular
/// airing show, page 1 of a plain title query is all single episodes, so
/// batches are only reached with these keywords.
pub fn batch_probe_queries(aliases: &[String]) -> Vec<String> {
    let mut queries = Vec::new();
    for alias in aliases {
        queries.push(format!("{} batch", alias));
        queries.push(format!("{} complete", alias));
        // Catches "01-12" and "01~24" batch naming.
        queries.push(format!("{} 01-", alias));
    }
    queries
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── FinishedSeriesMode::from_str ──────────────────────────────────

    #[test]
    fn finished_mode_from_str_canonical_values() {
        assert_eq!(
            FinishedSeriesMode::from_str("prefer_bd"),
            FinishedSeriesMode::PreferBd
        );
        assert_eq!(
            FinishedSeriesMode::from_str("bd_only"),
            FinishedSeriesMode::BdOnly
        );
        assert_eq!(
            FinishedSeriesMode::from_str("same_as_airing"),
            FinishedSeriesMode::SameAsAiring
        );
    }

    #[test]
    fn finished_mode_from_str_unknown_falls_back_to_same_as_airing() {
        // An unknown value must not tighten to BD-only and stop WEB grabs.
        assert_eq!(
            FinishedSeriesMode::from_str(""),
            FinishedSeriesMode::SameAsAiring
        );
        assert_eq!(
            FinishedSeriesMode::from_str("garbage"),
            FinishedSeriesMode::SameAsAiring
        );
    }

    // ── preferred_group_bonus ─────────────────────────────────────────

    #[test]
    fn preferred_group_bonus_no_preference_returns_zero() {
        assert_eq!(preferred_group_bonus("SubsPlease", &[]), 0);
        assert_eq!(preferred_group_bonus("", &[]), 0);
    }

    #[test]
    fn preferred_group_bonus_orders_top_to_bottom() {
        // `180 - idx*30`, every step pinned.
        let groups: Vec<String> = (0..7).map(|i| format!("Group{i}")).collect();
        assert_eq!(preferred_group_bonus("Group0", &groups), 180);
        assert_eq!(preferred_group_bonus("Group1", &groups), 150);
        assert_eq!(preferred_group_bonus("Group2", &groups), 120);
        assert_eq!(preferred_group_bonus("Group3", &groups), 90);
        assert_eq!(preferred_group_bonus("Group4", &groups), 60);
        assert_eq!(preferred_group_bonus("Group5", &groups), 30);
        // The 7th scores zero. Past that the bonus goes negative.
        assert_eq!(preferred_group_bonus("Group6", &groups), 0);
    }

    #[test]
    fn preferred_group_bonus_unknown_group_in_non_empty_list_is_penalty() {
        let groups = vec!["MTBB".to_string(), "Erai-raws".to_string()];
        assert_eq!(preferred_group_bonus("RandomGroup", &groups), -40);
    }

    #[test]
    fn preferred_group_bonus_empty_group_with_non_empty_preferences_is_small_penalty() {
        // Softer than an unknown group: a missing group is more often a
        // parse miss than an unknown encoder.
        let groups = vec!["MTBB".to_string()];
        assert_eq!(preferred_group_bonus("", &groups), -15);
        assert_eq!(preferred_group_bonus("   ", &groups), -15);
    }

    #[test]
    fn preferred_group_bonus_match_is_case_insensitive() {
        // Releases vary the case of a group's name (`[Subsplease]`).
        let groups = vec!["MTBB".to_string()];
        assert_eq!(preferred_group_bonus("mtbb", &groups), 180);
        assert_eq!(preferred_group_bonus("MtBb", &groups), 180);
        assert_eq!(preferred_group_bonus("MTBB", &groups), 180);
    }

    #[test]
    fn preferred_group_bonus_trims_whitespace_on_group_input() {
        let groups = vec!["MTBB".to_string()];
        assert_eq!(preferred_group_bonus("  MTBB  ", &groups), 180);
    }

    // ── parse_group_list ──────────────────────────────────────────────

    #[test]
    fn parse_group_list_splits_and_trims() {
        assert_eq!(
            parse_group_list("MTBB,Erai-raws,SubsPlease"),
            vec!["MTBB", "Erai-raws", "SubsPlease"]
        );
        assert_eq!(
            parse_group_list("MTBB, Erai-raws , SubsPlease"),
            vec!["MTBB", "Erai-raws", "SubsPlease"]
        );
    }

    #[test]
    fn parse_group_list_drops_empty_segments() {
        assert_eq!(
            parse_group_list("MTBB,,Erai-raws,"),
            vec!["MTBB", "Erai-raws"]
        );
        assert_eq!(parse_group_list(",MTBB"), vec!["MTBB"]);
        assert!(parse_group_list("").is_empty());
        assert!(parse_group_list(",,,").is_empty());
        assert!(parse_group_list("   ,  , ").is_empty());
    }

    // ── nyaa_categories_for_format ────────────────────────────────────

    #[test]
    fn nyaa_categories_music_returns_amv_plus_audio() {
        // `allow_non_english` doesn't apply to MUSIC.
        for allow in [false, true] {
            assert_eq!(
                nyaa_categories_for_format("MUSIC", allow),
                vec!["1_1".to_string(), "2_0".to_string()]
            );
        }
    }

    #[test]
    fn nyaa_categories_default_branches_on_allow_non_english() {
        assert_eq!(
            nyaa_categories_for_format("TV", false),
            vec!["1_2".to_string()]
        );
        assert_eq!(
            nyaa_categories_for_format("TV", true),
            vec!["1_0".to_string()]
        );
        assert_eq!(
            nyaa_categories_for_format("MOVIE", false),
            vec!["1_2".to_string()]
        );
        assert_eq!(
            nyaa_categories_for_format("OVA", true),
            vec!["1_0".to_string()]
        );
    }

    #[test]
    fn nyaa_categories_unknown_format_treated_as_default() {
        // Never an empty category list, which would search nothing.
        assert_eq!(
            nyaa_categories_for_format("", false),
            vec!["1_2".to_string()]
        );
    }

    // ── bd_probe_queries / batch_probe_queries ────────────────────────

    #[test]
    fn bd_probe_queries_emits_four_per_alias() {
        assert!(bd_probe_queries(&[]).is_empty());
        let q = bd_probe_queries(&["Frieren".to_string()]);
        assert_eq!(
            q,
            vec![
                "Frieren bluray",
                "Frieren BD",
                "Frieren BDRip",
                "Frieren remux",
            ]
        );
    }

    #[test]
    fn batch_probe_queries_emits_three_per_alias() {
        assert!(batch_probe_queries(&[]).is_empty());
        let q = batch_probe_queries(&["Frieren".to_string()]);
        assert_eq!(q, vec!["Frieren batch", "Frieren complete", "Frieren 01-"]);
    }

    #[test]
    fn probe_queries_cross_product_with_multiple_aliases() {
        let aliases = vec!["A".to_string(), "B".to_string()];
        assert_eq!(batch_probe_queries(&aliases).len(), 6);
        assert_eq!(bd_probe_queries(&aliases).len(), 8);
    }

    #[test]
    fn a_release_smaller_than_an_episodes_sound_is_too_small() {
        const MIB: i64 = 1024 * 1024;
        assert!(too_small_for_an_episode(5 * MIB, Some(24)));
        assert!(!too_small_for_an_episode(12 * MIB, Some(24)));
        // A short's whole episode is as small.
        assert!(!too_small_for_an_episode(5 * MIB, Some(1)));
        // Nothing to go by.
        assert!(!too_small_for_an_episode(0, Some(24)));
        assert!(!too_small_for_an_episode(5 * MIB, None));
    }
}
