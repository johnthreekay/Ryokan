//! #330 — The release group filter: which release groups the automatic
//! grab paths may take a release from.
//!
//! Two lists decide it. The **Blocked Group** list (`config.blocked_groups`)
//! is never grabbed automatically. The **allowed** list is the series' own
//! "Only grab from groups" (`series.only_groups`) when it is filled in,
//! else the Preferred Group list (`config.preferred_groups`) when the
//! Settings → Quality switch makes it strict (`config.strict_preferred_groups`),
//! else nothing (any group). A group the series' own list names is taken
//! even when it is globally blocked: naming it on the series is the
//! exception to the global block.
//!
//! Every automatic path asks [`GroupFilter::check`]: RSS, auto-search
//! (and through it the upgrade sweep, the Wanted searches, the shim
//! searches and the failed-download re-search), the batch auto-grab and
//! the autobrr webhook. A SeaDex pick gets no pass. Manual search keeps
//! every release: the interactive lists sink the ones the filter refuses
//! below the rest ([`sink_refused`]) and mark them.
//!
//! Matching is the RSS rule it replaced: the group as the release title
//! gives it (`release_title::release_fields`), trimmed, compared without
//! ASCII case. A release that names no group passes the Blocked list and
//! fails an allowed list.

use crate::models::config::Config;
use crate::models::series::Series;
use crate::services::nyaa::SearchResult;
use crate::services::quality::parse_group_list;

/// Where the allowed list came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AllowedFrom {
    /// No allowed list: any group that is not blocked.
    #[default]
    Anyone,
    /// The strict global Preferred Group list.
    Preferred,
    /// The series' own "Only grab from groups".
    Series,
}

/// The filter for one series, built once per search or per feed item.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupFilter {
    allowed: Vec<String>,
    allowed_from: AllowedFrom,
    blocked: Vec<String>,
}

/// Why the filter turned a release away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The group is on the Blocked Group list.
    Blocked,
    /// An allowed list is in force and the group is not on it.
    NotListed,
    /// An allowed list is in force and the release names no group.
    NoGroup,
}

impl Refusal {
    /// The reason a log line, the RSS decision list or the auto-search
    /// report shows for a release from `group`.
    pub fn reason(self, group: &str) -> String {
        match self {
            Refusal::Blocked => format!("Blocked group: {}", group.trim()),
            Refusal::NotListed => format!("Group not in the group filter: {}", group.trim()),
            Refusal::NoGroup => "Release names no group, and the group filter is on".to_string(),
        }
    }

    /// The short tag the interactive lists show on the row.
    pub fn tag(self) -> &'static str {
        match self {
            Refusal::Blocked => "blocked group",
            Refusal::NotListed | Refusal::NoGroup => "outside group filter",
        }
    }
}

impl GroupFilter {
    /// The filter `config` and a series' own list (`series_only_groups`,
    /// blank for none) give.
    pub fn new(config: &Config, series_only_groups: &str) -> Self {
        let series_list = parse_group_list(series_only_groups);
        let (allowed, allowed_from) = if !series_list.is_empty() {
            (series_list, AllowedFrom::Series)
        } else if config.strict_preferred_groups {
            let preferred = parse_group_list(&config.preferred_groups);
            if preferred.is_empty() {
                (Vec::new(), AllowedFrom::Anyone)
            } else {
                (preferred, AllowedFrom::Preferred)
            }
        } else {
            (Vec::new(), AllowedFrom::Anyone)
        };
        Self {
            allowed,
            allowed_from,
            blocked: parse_group_list(&config.blocked_groups),
        }
    }

    /// [`GroupFilter::new`] for a library row, or the global filter alone
    /// for a series that is not in the library.
    pub fn for_series(config: &Config, series: Option<&Series>) -> Self {
        Self::new(config, series.map(|s| s.only_groups.as_str()).unwrap_or(""))
    }

    /// Whether an automatic path may take a release from `group`.
    pub fn check(&self, group: &str) -> Result<(), Refusal> {
        let group = group.trim();
        let named = |list: &[String]| {
            !group.is_empty() && list.iter().any(|g| g.eq_ignore_ascii_case(group))
        };
        if self.allowed_from == AllowedFrom::Series && named(&self.allowed) {
            return Ok(());
        }
        if named(&self.blocked) {
            return Err(Refusal::Blocked);
        }
        if !self.allowed.is_empty() {
            if group.is_empty() {
                return Err(Refusal::NoGroup);
            }
            if !named(&self.allowed) {
                return Err(Refusal::NotListed);
            }
        }
        Ok(())
    }

    pub fn admits(&self, group: &str) -> bool {
        self.check(group).is_ok()
    }

    /// The allowed groups; empty when any group that is not blocked is
    /// allowed.
    pub fn allowed(&self) -> &[String] {
        &self.allowed
    }

    pub fn allowed_from(&self) -> AllowedFrom {
        self.allowed_from
    }

    /// The groups the group-prefixed search queries name: the allowed
    /// list when one is in force (a series' own list may name groups the
    /// Preferred list does not), else the Preferred list.
    pub fn query_groups<'a>(&'a self, preferred: &'a [String]) -> &'a [String] {
        if self.allowed.is_empty() {
            preferred
        } else {
            &self.allowed
        }
    }

    /// The interactive lists' group queries: the allowed list and the
    /// Preferred list both, allowed groups first. Manual search lists
    /// every group, so a series' own list must not take the preferred
    /// groups' queries away from it; the automatic paths use
    /// [`GroupFilter::query_groups`], since they would refuse the rest.
    pub fn interactive_query_groups(&self, preferred: &[String]) -> Vec<String> {
        let mut out: Vec<String> = self.allowed.clone();
        for g in preferred {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(g)) {
                out.push(g.clone());
            }
        }
        out
    }
}

/// Stable-sort `results` so every release the filter refuses comes after
/// every release it takes, each side keeping its order. The interactive
/// lists show them all; this is the "pushed to the bottom" half.
pub fn sink_refused(results: &mut [SearchResult], filter: &GroupFilter) {
    results.sort_by_key(|r| !filter.admits(&r.group));
}

/// The stored form of a group list field: [`parse_group_list`]'s entries
/// without repeats (ASCII case ignored), joined with `", "`.
pub fn normalize_group_list(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for g in parse_group_list(raw) {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(&g)) {
            out.push(g);
        }
    }
    out.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(preferred: &str, strict: bool, blocked: &str) -> Config {
        Config {
            preferred_groups: preferred.to_string(),
            strict_preferred_groups: strict,
            blocked_groups: blocked.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn no_lists_admit_every_group_and_no_group() {
        let f = GroupFilter::new(&cfg("", false, ""), "");
        assert_eq!(f.allowed_from(), AllowedFrom::Anyone);
        assert!(f.admits("SubsPlease"));
        assert!(f.admits(""));
    }

    #[test]
    fn preferred_list_without_the_switch_filters_nothing() {
        let f = GroupFilter::new(&cfg("SubsPlease, Erai-raws", false, ""), "");
        assert_eq!(f.allowed_from(), AllowedFrom::Anyone);
        assert!(f.admits("Judas"));
        assert!(f.admits(""));
    }

    #[test]
    fn strict_preferred_list_admits_only_its_groups() {
        let f = GroupFilter::new(&cfg("SubsPlease, Erai-raws", true, ""), "");
        assert_eq!(f.allowed_from(), AllowedFrom::Preferred);
        assert_eq!(f.check("subsplease"), Ok(()));
        assert_eq!(f.check("  Erai-raws "), Ok(()));
        assert_eq!(f.check("Judas"), Err(Refusal::NotListed));
        assert_eq!(f.check(""), Err(Refusal::NoGroup));
        assert_eq!(f.check("   "), Err(Refusal::NoGroup));
    }

    #[test]
    fn strict_switch_with_an_empty_list_filters_nothing() {
        // `,,` parses to no group; the switch alone is no list.
        let f = GroupFilter::new(&cfg(" , ,", true, ""), "");
        assert_eq!(f.allowed_from(), AllowedFrom::Anyone);
        assert!(f.admits("Judas"));
        assert!(f.admits(""));
    }

    #[test]
    fn blocked_list_applies_without_any_allowed_list() {
        let f = GroupFilter::new(&cfg("", false, "EMBER, ASW"), "");
        assert_eq!(f.check("ember"), Err(Refusal::Blocked));
        assert_eq!(f.check("SubsPlease"), Ok(()));
        // No group is never "blocked".
        assert_eq!(f.check(""), Ok(()));
    }

    #[test]
    fn blocked_beats_the_strict_global_list() {
        let f = GroupFilter::new(&cfg("SubsPlease, EMBER", true, "EMBER"), "");
        assert_eq!(f.check("EMBER"), Err(Refusal::Blocked));
        assert_eq!(f.check("SubsPlease"), Ok(()));
    }

    #[test]
    fn series_list_replaces_the_global_list() {
        let f = GroupFilter::new(&cfg("SubsPlease", true, ""), "Judas, MTBB");
        assert_eq!(f.allowed_from(), AllowedFrom::Series);
        assert_eq!(f.allowed(), ["Judas", "MTBB"]);
        assert_eq!(f.check("judas"), Ok(()));
        assert_eq!(f.check("SubsPlease"), Err(Refusal::NotListed));
        assert_eq!(f.check(""), Err(Refusal::NoGroup));
    }

    #[test]
    fn series_list_applies_with_the_switch_off() {
        let f = GroupFilter::new(&cfg("SubsPlease", false, ""), "Judas");
        assert_eq!(f.check("Judas"), Ok(()));
        assert_eq!(f.check("SubsPlease"), Err(Refusal::NotListed));
    }

    #[test]
    fn series_list_wins_over_the_global_block_for_the_groups_it_names() {
        let f = GroupFilter::new(&cfg("", false, "EMBER, ASW"), "EMBER");
        assert_eq!(f.check("ember"), Ok(()));
        // A blocked group the series list does not name stays blocked.
        assert_eq!(f.check("ASW"), Err(Refusal::Blocked));
        assert_eq!(f.check("Judas"), Err(Refusal::NotListed));
    }

    #[test]
    fn for_series_without_a_row_is_the_global_filter() {
        let c = cfg("SubsPlease", true, "");
        assert_eq!(GroupFilter::for_series(&c, None), GroupFilter::new(&c, ""));
    }

    #[test]
    fn query_groups_prefer_the_allowed_list() {
        let preferred = vec!["SubsPlease".to_string()];
        let off = GroupFilter::new(&cfg("SubsPlease", false, ""), "");
        assert_eq!(off.query_groups(&preferred), ["SubsPlease"]);
        let series = GroupFilter::new(&cfg("SubsPlease", false, ""), "Judas");
        assert_eq!(series.query_groups(&preferred), ["Judas"]);
    }

    #[test]
    fn interactive_query_groups_keep_the_preferred_list() {
        let preferred = vec!["SubsPlease".to_string(), "judas".to_string()];
        let series = GroupFilter::new(&cfg("SubsPlease, judas", false, ""), "Judas, MTBB");
        assert_eq!(
            series.interactive_query_groups(&preferred),
            ["Judas", "MTBB", "SubsPlease"],
            "allowed first, then the preferred groups not already named"
        );
        let off = GroupFilter::new(&cfg("SubsPlease", false, ""), "");
        assert_eq!(
            off.interactive_query_groups(&["SubsPlease".to_string()]),
            ["SubsPlease"]
        );
    }

    #[test]
    fn refusal_reasons_and_tags() {
        assert_eq!(Refusal::Blocked.reason(" EMBER "), "Blocked group: EMBER");
        assert_eq!(
            Refusal::NotListed.reason("Judas"),
            "Group not in the group filter: Judas"
        );
        assert_eq!(
            Refusal::NoGroup.reason(""),
            "Release names no group, and the group filter is on"
        );
        assert_eq!(Refusal::Blocked.tag(), "blocked group");
        assert_eq!(Refusal::NotListed.tag(), "outside group filter");
        assert_eq!(Refusal::NoGroup.tag(), "outside group filter");
    }

    fn mk(title: &str, group: &str) -> SearchResult {
        SearchResult {
            match_provenance: None,
            title: title.to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 0,
            leechers: 0,
            downloads: 0,
            group: group.to_string(),
            resolution: String::new(),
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

    #[test]
    fn sink_refused_keeps_each_side_in_order() {
        let f = GroupFilter::new(&cfg("", false, "EMBER"), "Judas");
        let mut results = vec![
            mk("a", "SubsPlease"),
            mk("b", "Judas"),
            mk("c", "EMBER"),
            mk("d", "judas"),
            mk("e", ""),
        ];
        sink_refused(&mut results, &f);
        let order: Vec<&str> = results.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(order, ["b", "d", "a", "c", "e"]);
    }

    #[test]
    fn normalize_group_list_trims_and_drops_repeats() {
        assert_eq!(
            normalize_group_list(" Judas,,MTBB , judas, "),
            "Judas, MTBB"
        );
        assert_eq!(normalize_group_list("  ,  "), "");
    }
}
