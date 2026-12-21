//! `SearchTarget` (the whole entry, or one episode) and the builders that
//! turn a series' files and monitoring into the targets to search for.

use std::collections::{HashMap, HashSet};

use crate::models::episode_tags::EpisodeQualityTag;
use crate::services::anilist::AnimeDetail;
use crate::services::media;
use crate::services::source::{self, ClassificationResult, Resolution, Source};

use super::resolve_existing_classification;

#[derive(Debug, Clone)]
pub enum SearchTarget {
    Single,
    Episode(i32),
}

impl SearchTarget {
    /// The target for one episode, in the shape the entry's releases have:
    /// `Single` for a film or a one-episode OVA / ONA / special, whose
    /// releases name no episode (searched as `Episode(1)`, no film release
    /// passes the gate). Otherwise `Episode(n)`, including a TV series of
    /// one episode (its release still carries `- 01`) and an unknown count,
    /// where the failure mode is "no results" rather than a wrong grab.
    pub fn for_episode(detail: &AnimeDetail, episode_number: i32) -> Self {
        let single = media::EntryShape::of(&detail.format, detail.episodes).is_single();
        if single && !media::is_tv_format(&detail.format) {
            SearchTarget::Single
        } else {
            SearchTarget::Episode(episode_number)
        }
    }
}

/// A movie, or an entry with exactly one episode. A multi-episode OVA /
/// ONA / special, or one with no count yet, numbers its releases like TV.
fn is_single_entry(detail: &AnimeDetail) -> bool {
    media::EntryShape::of(&detail.format, detail.episodes).is_single()
}

pub fn build_missing_targets(detail: &AnimeDetail, existing_episodes: &[i32]) -> Vec<SearchTarget> {
    // An unknown count goes by the episodes aired so far; with neither
    // there is nothing to list, and the series is searched as one.
    let total_eps = detail.effective_episode_count();

    if is_single_entry(detail) || total_eps <= 0 {
        // One release is the whole entry, and it is on disk already.
        if existing_episodes.contains(&1) {
            return Vec::new();
        }
        return vec![SearchTarget::Single];
    }

    let existing: HashSet<i32> = existing_episodes.iter().copied().collect();
    let mut targets = Vec::new();
    for ep in 1..=total_eps.max(0) {
        if !existing.contains(&ep) {
            targets.push(SearchTarget::Episode(ep));
        }
    }
    targets
}

/// `known_total` is how many episodes monitoring knows the series to
/// have (`monitoring::known_episode_count`, 0 for none). The detail has
/// neither a count nor a next episode for a long-runner on a break, and
/// an episode the Wanted page listed for it was never searched.
pub fn build_monitored_targets(
    detail: &AnimeDetail,
    existing_episodes: &[i32],
    monitored_episodes: &[i32],
    known_total: i32,
) -> Vec<SearchTarget> {
    let known = detail.effective_episode_count().max(known_total);
    // One episode known of an OVA with no count may be all of it, and
    // then its release carries no number.
    let only_one_known =
        known == 1 && detail.episodes.is_none() && !media::is_tv_format(&detail.format);
    if is_single_entry(detail) || known <= 0 || only_one_known {
        // Wanted the way an episode is: monitored and not on disk. Nothing
        // monitored is nothing to search (a film set to None has one
        // unmonitored row), never "search the whole entry".
        if monitored_episodes.contains(&1) && !existing_episodes.contains(&1) {
            return vec![SearchTarget::Single];
        }
        return Vec::new();
    }

    let existing: HashSet<i32> = existing_episodes.iter().copied().collect();
    let mut monitored: Vec<i32> = monitored_episodes.to_vec();
    monitored.sort_unstable();
    monitored.dedup();

    monitored
        .into_iter()
        .filter(|ep| !existing.contains(ep))
        .map(SearchTarget::Episode)
        .collect()
}

/// The monitored episodes a series search looks for: aired (up to
/// `aired_bound`, from `local_metadata::aired_bound`) and not already
/// downloading.
pub fn searchable_episodes(
    monitored_episodes: &[i32],
    aired_bound: i64,
    downloading: &HashSet<i32>,
) -> Vec<i32> {
    monitored_episodes
        .iter()
        .copied()
        .filter(|ep| i64::from(*ep) <= aired_bound && !downloading.contains(ep))
        .collect()
}

/// Candidate episodes on disk below the quality cutoff. Each file's quality
/// comes from `resolve_existing_classification` (the tag row's structured
/// columns, else its release title, else the file name).
pub fn build_upgrade_targets(
    disk_files: &[media::EpisodeFile],
    candidate_episodes: &[i32],
    cutoff_source: Source,
    cutoff_resolution: Resolution,
    cutoff_is_remux: bool,
    cutoff_is_bdmv: bool,
    quality_tags: &HashMap<i32, EpisodeQualityTag>,
) -> Vec<(SearchTarget, ClassificationResult)> {
    let candidates: HashSet<i32> = candidate_episodes.iter().copied().collect();
    let cutoff = source::cutoff_classification(
        cutoff_source,
        cutoff_resolution,
        cutoff_is_remux,
        cutoff_is_bdmv,
    );
    let cutoff_rank = cutoff.rank();

    let mut targets = Vec::new();
    for file in disk_files {
        if !candidates.contains(&file.episode_number) {
            continue;
        }
        // Never a multi-episode file: a single-episode release would retire
        // the whole `S01E05-E06` (Sonarr's "same episodes" rule), and
        // nothing searches for a release covering the exact span yet.
        if file.is_multi_episode() {
            continue;
        }
        // A pin must stop here: the later SQL guards only drop the tag
        // write, after post-processing has already replaced the file.
        if quality_tags
            .get(&file.episode_number)
            .is_some_and(|t| t.manual_override)
        {
            continue;
        }
        // An upgrade already downloading is not searched for again.
        if quality_tags
            .get(&file.episode_number)
            .is_some_and(|t| t.state == "grabbed")
        {
            continue;
        }
        let existing =
            resolve_existing_classification(file, quality_tags.get(&file.episode_number));
        // Unclassified: no way to tell whether a release is an upgrade.
        if existing.source == Source::Unknown && existing.resolution == Resolution::Unknown {
            continue;
        }
        if existing.rank() < cutoff_rank {
            targets.push((SearchTarget::Episode(file.episode_number), existing));
        }
    }
    targets.sort_by_key(|(t, _)| match t {
        SearchTarget::Episode(n) => *n,
        SearchTarget::Single => 0,
    });
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail_with(format: &str, episodes: Option<i32>) -> AnimeDetail {
        AnimeDetail {
            is_adult: false,
            id: 1,
            id_mal: None,
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: format.to_string(),
            status: String::new(),
            status_display: String::new(),
            episodes,
            duration: None,
            season: String::new(),
            season_year: None,
            end_year: None,
            description: String::new(),
            genres: Vec::new(),
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: Vec::new(),
            streaming_episodes: Vec::new(),
            relations: Vec::new(),
        }
    }

    #[test]
    fn for_episode_collapses_movie_to_single() {
        let d = detail_with("MOVIE", Some(1));
        assert!(matches!(
            SearchTarget::for_episode(&d, 1),
            SearchTarget::Single
        ));
    }

    #[test]
    fn for_episode_collapses_special_to_single() {
        let d = detail_with("SPECIAL", Some(1));
        assert!(matches!(
            SearchTarget::for_episode(&d, 1),
            SearchTarget::Single
        ));
    }

    #[test]
    fn for_episode_collapses_ova_to_single() {
        let d = detail_with("OVA", Some(1));
        assert!(matches!(
            SearchTarget::for_episode(&d, 1),
            SearchTarget::Single
        ));
    }

    #[test]
    fn for_episode_keeps_episode_for_single_episode_tv() {
        // A one-episode TV release still carries `- 01`.
        let d = detail_with("TV", Some(1));
        assert!(matches!(
            SearchTarget::for_episode(&d, 1),
            SearchTarget::Episode(1)
        ));
    }

    #[test]
    fn for_episode_keeps_episode_for_multi_episode_tv() {
        let d = detail_with("TV", Some(12));
        assert!(matches!(
            SearchTarget::for_episode(&d, 7),
            SearchTarget::Episode(7)
        ));
    }

    #[test]
    fn for_episode_keeps_episode_when_episode_count_unknown() {
        let d = detail_with("TV", None);
        assert!(matches!(
            SearchTarget::for_episode(&d, 3),
            SearchTarget::Episode(3)
        ));
    }

    #[test]
    fn for_episode_collapses_movie_even_when_episode_count_is_none() {
        let d = detail_with("MOVIE", None);
        assert!(matches!(
            SearchTarget::for_episode(&d, 1),
            SearchTarget::Single
        ));
    }

    #[test]
    fn for_episode_keeps_episode_for_multi_episode_ova() {
        let d = detail_with("OVA", Some(10));
        assert!(matches!(
            SearchTarget::for_episode(&d, 5),
            SearchTarget::Episode(5)
        ));
    }

    #[test]
    fn for_episode_keeps_episode_for_multi_episode_ona() {
        let d = detail_with("ONA", Some(24));
        assert!(matches!(
            SearchTarget::for_episode(&d, 12),
            SearchTarget::Episode(12)
        ));
    }

    #[test]
    fn for_episode_keeps_episode_for_multi_episode_special() {
        let d = detail_with("SPECIAL", Some(4));
        assert!(matches!(
            SearchTarget::for_episode(&d, 2),
            SearchTarget::Episode(2)
        ));
    }

    fn episodes(targets: &[SearchTarget]) -> Vec<i32> {
        targets
            .iter()
            .map(|t| match t {
                SearchTarget::Episode(n) => *n,
                SearchTarget::Single => 0,
            })
            .collect()
    }

    #[test]
    fn a_multi_episode_ona_is_searched_per_episode() {
        // Searched as one release, the search for episode 6 grabbed `- 05`.
        let d = detail_with("ONA", Some(11));
        let monitored: Vec<i32> = (1..=11).collect();
        assert_eq!(
            episodes(&build_monitored_targets(
                &d,
                &[1, 2, 3, 4, 5],
                &monitored,
                0
            )),
            [6, 7, 8, 9, 10, 11]
        );
        let ova = detail_with("OVA", Some(6));
        assert_eq!(
            episodes(&build_missing_targets(&ova, &[1, 2])),
            [3, 4, 5, 6]
        );
    }

    #[test]
    fn a_one_episode_entry_and_a_movie_are_searched_as_one() {
        for d in [
            detail_with("OVA", Some(1)),
            detail_with("ONA", Some(1)),
            detail_with("TV", Some(1)),
            detail_with("MOVIE", None),
            detail_with("MOVIE", Some(2)),
        ] {
            assert!(
                matches!(
                    build_monitored_targets(&d, &[], &[1], 0).as_slice(),
                    [SearchTarget::Single]
                ),
                "{} {:?}",
                d.format,
                d.episodes
            );
            assert!(matches!(
                build_missing_targets(&d, &[]).as_slice(),
                [SearchTarget::Single]
            ));
        }
    }

    #[test]
    fn a_one_episode_entry_on_disk_is_not_missing() {
        for d in [detail_with("MOVIE", Some(1)), detail_with("OVA", Some(1))] {
            assert!(build_monitored_targets(&d, &[1], &[1], 0).is_empty());
            assert!(build_missing_targets(&d, &[1]).is_empty());
        }
    }

    #[test]
    fn nothing_monitored_is_nothing_to_search() {
        // A film set to None: one unmonitored row.
        for d in [
            detail_with("MOVIE", Some(1)),
            detail_with("OVA", Some(1)),
            // Announced, no count, nothing aired: nothing to search.
            detail_with("TV", None),
        ] {
            assert!(
                build_monitored_targets(&d, &[], &[], 0).is_empty(),
                "{} {:?}",
                d.format,
                d.episodes
            );
        }
    }

    #[test]
    fn an_airing_series_with_no_final_count_goes_by_the_aired_episodes() {
        // No announced count; seven episodes are out.
        let mut d = detail_with("TV", None);
        d.next_airing_episode = Some(8);
        let monitored: Vec<i32> = (1..=7).collect();
        assert_eq!(
            episodes(&build_monitored_targets(
                &d,
                &[1, 2, 3, 4, 5],
                &monitored,
                0
            )),
            [6, 7]
        );
        assert_eq!(
            episodes(&build_missing_targets(&d, &[1, 2, 3, 4, 5])),
            [6, 7]
        );
    }

    #[test]
    fn a_series_with_no_count_goes_by_the_episodes_monitoring_knows() {
        // A long-runner on a break: AniList gives neither a count nor a
        // next episode, and monitoring knows 20.
        let d = detail_with("TV", None);
        let here: Vec<i32> = (1..=19).collect();
        assert_eq!(
            episodes(&build_monitored_targets(&d, &here, &[20], 20)),
            [20]
        );
        // Episode 1 missing doesn't turn the show into one release.
        assert_eq!(
            episodes(&build_monitored_targets(&d, &here[1..], &[1, 20], 20)),
            [1, 20]
        );
        // One episode known of an OVA is still one release.
        assert!(matches!(
            build_monitored_targets(&detail_with("OVA", None), &[], &[1], 1).as_slice(),
            [SearchTarget::Single]
        ));
    }

    #[test]
    fn searchable_episodes_have_aired_and_are_not_downloading() {
        let monitored: Vec<i32> = (1..=12).collect();
        // Ten aired; 9 is downloading.
        assert_eq!(
            searchable_episodes(&monitored, 10, &HashSet::from([9])),
            [1, 2, 3, 4, 5, 6, 7, 8, 10]
        );
        assert!(searchable_episodes(&monitored, 0, &HashSet::new()).is_empty());
    }

    #[test]
    fn a_series_with_no_episode_information_is_searched_as_one() {
        // No count and nothing aired: no episode to list.
        let d = detail_with("ONA", None);
        assert!(matches!(
            build_monitored_targets(&d, &[], &[1], 0).as_slice(),
            [SearchTarget::Single]
        ));
        assert!(matches!(
            build_missing_targets(&d, &[]).as_slice(),
            [SearchTarget::Single]
        ));
    }

    #[test]
    fn for_episode_keeps_episode_for_ova_with_unknown_count() {
        // Could be one episode or twelve: "no results" beats a wrong grab.
        let d = detail_with("OVA", None);
        assert!(matches!(
            SearchTarget::for_episode(&d, 1),
            SearchTarget::Episode(1)
        ));
    }
}
