//! `SearchTarget` enum + target-set builders.
//!
//! A `SearchTarget` is the per-query granularity the search pipeline
//! works at: either "one entry" (movies, single-episode OVAs, anything
//! AniList marks as one-of) or "episode N" (regular TV). The builders
//! turn a series's on-disk state + monitoring config into the list of
//! targets to search for.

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
    /// Build a search target for a user-initiated "search this episode"
    /// action. Collapses to `Single` only when the media is genuinely
    /// single-entry; otherwise stays as `Episode(n)`.
    ///
    /// This exists because the per-episode handlers used to pass
    /// `Episode(n)` unconditionally — and for movies, `matches_target`
    /// then rejected every real release on Nyaa (movie filenames don't
    /// carry episode numbers), leaving Phase 1 empty and triggering the
    /// extended-alias fallback with its looser matching. Collapsing to
    /// `Single` for single-entry media keeps the search on the correct
    /// code path and prevents the fallback from firing in the first
    /// place.
    ///
    /// Rules:
    /// - `MOVIE` → always `Single`. Movies are always single-entry; if
    ///   AniList reports something weird like `episodes: None` or
    ///   `Some(2)`, we still trust the format.
    /// - `SPECIAL` / `OVA` / `ONA` with `episodes == Some(1)` → `Single`.
    ///   These formats are single-entry *in the common case*, but
    ///   multi-episode OVAs (Hellsing Ultimate, LOGH) and multi-episode
    ///   ONAs absolutely exist and their releases DO carry episode
    ///   numbers, so only collapse when AniList explicitly confirms a
    ///   single episode.
    /// - Everything else (TV, TV_SHORT, multi-episode OVA/ONA/SPECIAL,
    ///   or unknown episode count) → `Episode(n)`. TV releases carry
    ///   episode numbers, and for ambiguous formats with unknown episode
    ///   count the safe default is to keep `Episode(n)` — the failure
    ///   mode there is "no results" rather than "wrong series grabbed".
    ///
    /// The shape is `media::EntryShape`'s; the one exception is a TV
    /// series of one episode, whose release still carries the `- 01`.
    pub fn for_episode(detail: &AnimeDetail, episode_number: i32) -> Self {
        let single = media::EntryShape::of(&detail.format, detail.episodes).is_single();
        if single && !media::is_tv_format(&detail.format) {
            SearchTarget::Single
        } else {
            SearchTarget::Episode(episode_number)
        }
    }
}

/// Whether a series search runs as one `Single` target rather than per
/// episode: a movie, or an entry AniList gives exactly one episode.
/// The series-level twin of `SearchTarget::for_episode`'s rule. A
/// multi-episode OVA / ONA / special numbers its releases like a TV
/// series, and so does a series whose count is not known yet (issue
/// #300: Steel Ball Run 2nd - 3rd STAGE, an 11-episode ONA, was
/// searched as one release and grabbed episode 5 for the missing
/// episode 6).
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
        // The one release is wanted the way an episode is: monitored
        // and not on disk. An empty monitored list used to read as
        // "monitoring was never computed, search the whole entry", which
        // is also what a film set to None looks like (one row,
        // unmonitored), and the file on disk was never asked about: a
        // series search took a 720p WEB-DL over a pinned BluRay film.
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

/// The monitored episodes a series search looks for: those that have
/// aired (`aired_bound`, the Wanted page's and the library card's
/// `local_metadata::aired_bound`) and are not already downloading
/// (`downloading`: the episodes whose tag row is `grabbed`, as
/// [`build_upgrade_targets`] and the Wanted page read it). The targets
/// used to be "monitored and not on disk" alone, so an episode still
/// downloading got a second release and every unaired episode of an
/// airing series was searched.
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

/// Build upgrade targets: candidate episodes that exist on disk but are below
/// the quality cutoff. These are candidates for automatic quality upgrades.
///
/// Hydration order for each on-disk episode:
/// 1. Structured classification columns on `episode_quality_tags` (written
///    since Phase 1b).
/// 2. Legacy `release_title` column parsed via filename-only classification
///    (for rows grabbed before Phase 1b landed, where the structured cols
///    are empty).
/// 3. On-disk filename + `quality` string, also via filename-only
///    classification (for episodes that have no grab record at all — e.g.
///    pre-existing library files that Ryokan didn't grab itself).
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
        // A multi-episode file (issue #246) is never an upgrade target:
        // a single-episode release replacing `S01E05-E06` would take
        // the other episode with it (the import retires every file
        // whose span overlaps), and the search targets are single
        // episodes. Sonarr's "same episodes" rule; a release covering
        // the exact span would be the way in, and nothing searches for
        // one yet.
        if file.is_multi_episode() {
            continue;
        }
        // manual_override pins must short-circuit before find_best_for_target
        // runs. The downstream SQL guards on record_grab /
        // update_classification drop the tag write, but post-processing has
        // already replaced the on-disk file by the time those guards fire.
        if quality_tags
            .get(&file.episode_number)
            .is_some_and(|t| t.manual_override)
        {
            continue;
        }
        // An upgrade already downloading (the tag row is `grabbed`) is
        // not searched for again: the Wanted cutoff tab hides such a
        // slot, and its "Search all" and the daily sweep used to target
        // it anyway and grab a second release for the same episode.
        if quality_tags
            .get(&file.episode_number)
            .is_some_and(|t| t.state == "grabbed")
        {
            continue;
        }
        let existing =
            resolve_existing_classification(file, quality_tags.get(&file.episode_number));
        // Skip completely unclassified episodes — we have no way to know
        // whether an incoming release would actually be an upgrade.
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

    // SearchTarget::for_episode collapses to Single for single-entry media
    // so per-episode handlers don't pass Episode(n) for shows that don't
    // have episode numbers in their release filenames.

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
        // TV format stays as Episode(n) regardless of episode count — the
        // collapse rule is format-only. A TV release titled "Show - 01" still
        // carries an episode number that Episode(1) can match against.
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
        // AniList reports episodes=None for currently-airing shows — the
        // fallback should still be Episode(n) because that's the correct
        // target for an airing weekly release.
        let d = detail_with("TV", None);
        assert!(matches!(
            SearchTarget::for_episode(&d, 3),
            SearchTarget::Episode(3)
        ));
    }

    #[test]
    fn for_episode_collapses_movie_even_when_episode_count_is_none() {
        // MOVIE always collapses regardless of AniList's episode count — a
        // film is single-entry even if AniList has weird/missing data.
        let d = detail_with("MOVIE", None);
        assert!(matches!(
            SearchTarget::for_episode(&d, 1),
            SearchTarget::Single
        ));
    }

    #[test]
    fn for_episode_keeps_episode_for_multi_episode_ova() {
        // Multi-episode OVA series (e.g., long-running OVA franchises with
        // 10+ entries) carry episode numbers in their release filenames,
        // so per-episode search must NOT collapse them to Single — that
        // would return a release for any episode or a full batch when the
        // user specifically asked for episode N.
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
        // Issue #300: Steel Ball Run 2nd - 3rd STAGE (an 11-episode ONA)
        // with episodes 1-5 on disk was searched as one release, and the
        // search for the missing episode 6 grabbed "- 05".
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
        // The Wind Rises on disk was searched (and replaced) by every
        // series search: this branch never looked at what was on disk.
        for d in [detail_with("MOVIE", Some(1)), detail_with("OVA", Some(1))] {
            assert!(build_monitored_targets(&d, &[1], &[1], 0).is_empty());
            assert!(build_missing_targets(&d, &[1]).is_empty());
        }
    }

    #[test]
    fn nothing_monitored_is_nothing_to_search() {
        // A film set to None has one row, unmonitored, and the caller
        // passes no monitored episode. An empty list used to read as
        // "monitoring was never computed, search the whole entry".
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
        // AniList reports `episodes: null` while a show airs with no
        // announced count; seven episodes are out.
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
        // Review bug 7: a long-runner on a break. AniList gives neither
        // a count nor a next episode, and the schedule and the cached
        // list know 20. Wanted listed episode 20, and the search built
        // no target for it.
        let d = detail_with("TV", None);
        let here: Vec<i32> = (1..=19).collect();
        assert_eq!(
            episodes(&build_monitored_targets(&d, &here, &[20], 20)),
            [20]
        );
        // With episode 1 missing the whole show was searched as one
        // release.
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
        // No count and nothing aired: there is no episode to list. Only
        // a search with no monitoring to go by (a series not in the
        // library) takes the entry as one release.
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
        // Ambiguous: we don't know whether it's a 1-episode OVA or a
        // 12-episode OVA. Safe default is Episode(n) — the failure mode
        // is "no results" rather than "grabbed the wrong release".
        let d = detail_with("OVA", None);
        assert!(matches!(
            SearchTarget::for_episode(&d, 1),
            SearchTarget::Episode(1)
        ));
    }
}
