//! A release numbered past the end of the entry its name finds.
//!
//! TVDB keeps the four cours of BLEACH: Thousand-Year Blood War in one
//! season, and web rips number them through under the name of the first:
//! `S01E49` is The Calamity's episode 9. The mappings say which entry holds
//! the number, when the ones before it add up to it. Otherwise a number past
//! the end is not taken for the entry's own while something follows the
//! entry: the import lands a person's pick over any file.

use sqlx::SqlitePool;

use super::season::season_parts;
use crate::models::{local_metadata, series};
use crate::services::anibridge::{self, TvdbPlacement};
use crate::services::anilist::{AnimeDetail, plausible_episode_count};
use crate::services::anime_relations;
use crate::services::numbering::{self, TagSeason};
use crate::services::release_title::{self, ParsedTitle, SeriesAnchors};

/// Which entry a [`PastTheEnd`] release is.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Holder {
    /// The entry its name finds, as far as anything says.
    Itself,
    /// The entry that holds the number.
    Part(Part),
    /// Some other entry, and nothing says which for sure.
    Nowhere,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Part {
    pub(super) id: i64,
    /// The TVDB season it is in, and that season's episodes before it.
    at: TagSeason,
    /// The release's episodes as this entry numbers them.
    pub(super) episodes: Vec<i32>,
}

/// The entry a release's name finds.
pub(super) struct Named {
    pub(super) id: i64,
    pub(super) names: Vec<String>,
    pub(super) episodes: Option<i32>,
    /// The episodes of the entries before it, 0 when not known.
    pub(super) offset: i32,
}

/// The numbers of a single release, all past the end of an entry.
pub(super) struct PastTheEnd {
    named: Named,
    count: i32,
    /// Ascending, never empty.
    numbers: Vec<i32>,
    /// The season, when they are a real tag's.
    tag: Option<i32>,
    /// The release's name has a word the entry's own lacks, or a later season
    /// or part.
    says_more: bool,
}

impl PastTheEnd {
    /// `None` for a pack (the import leaves out what runs past its series,
    /// and auto-expand hands it on), and for an entry of no known length.
    pub(super) fn of(release: &ParsedTitle, is_batch: bool, named: Named) -> Option<Self> {
        let count = plausible_episode_count(named.episodes?.into())?;
        let mut numbers: Vec<i32> = release.release_episodes().into_iter().collect();
        numbers.sort_unstable();
        (!is_batch && *numbers.first()? > count).then(|| Self {
            tag: numbering::season_tag(release),
            says_more: release.series_title.as_deref().is_some_and(|name| {
                !SeriesAnchors::new(&named.names).knows_every_word_of(name)
                    || release_title::season_marker(name).is_some_and(|season| season > 1)
            }),
            named,
            count,
            numbers,
        })
    }

    fn first(&self) -> i32 {
        self.numbers[0]
    }

    fn last(&self) -> i32 {
        self.numbers[self.numbers.len() - 1]
    }

    /// `detail` is the named entry's own, when there is one to ask.
    pub(super) async fn holder(&self, db: &SqlitePool, detail: Option<&AnimeDetail>) -> Holder {
        let parts = match anibridge::tvdb_placements(self.named.id)
            .await
            .into_iter()
            .filter(|p| p.season > 0)
            .collect::<Vec<_>>()
            .as_slice()
        {
            [only] => {
                let mut parts = season_parts(only.tvdb_id, only.season).await;
                parts.sort_by_key(|(_, p)| p.episode_offset);
                parts
            }
            _ => Vec::new(),
        };
        if let Some(part) = self.part_of(&parts)
            && self.is_read_from(db, &part).await
        {
            return Holder::Part(part);
        }
        // `Boku no Hero Academia S03E63`: counted from the show's start.
        let offset = self.named.offset;
        let is_its_own = offset < self.first() && self.last() <= offset.saturating_add(self.count);
        let is_followed = parts.last().is_some_and(|(id, _)| *id != self.named.id)
            || detail.is_some_and(|detail| self.is_followed(detail));
        // A one-episode entry's place in a run of films is a number past its
        // end as well: `outgrows` judges it by the release's files.
        if is_its_own || !is_followed || self.count == 1 {
            Holder::Itself
        } else {
            Holder::Nowhere
        }
    }

    /// The entry of one TVDB season that holds the numbers, counted from the
    /// season's start. `parts` are the season's entries in order. Each has to
    /// begin where the one before it ends, or the count is not the release's.
    fn part_of(&self, parts: &[(i64, TvdbPlacement)]) -> Option<Part> {
        let mut end = 0;
        for (id, placed) in parts {
            let prior = placed.episode_offset?.max(0);
            if prior != end {
                return None;
            }
            end = placed.last.unwrap_or(i32::MAX);
            if *id == self.named.id {
                // Where AniList's count and TVDB's differ, whose the release
                // goes by is open.
                let own_end = prior.saturating_add(self.count);
                if placed.last.is_some_and(|last| last != own_end) {
                    return None;
                }
                end = own_end;
            }
            if self.first() <= end {
                return (self.first() > prior && self.last() <= end).then(|| Part {
                    id: *id,
                    at: TagSeason {
                        season: placed.season,
                        prior,
                    },
                    episodes: self.numbers.iter().map(|n| n - prior).collect(),
                });
            }
        }
        None
    }

    /// Whether the import reads the numbers as those episodes of `part`. A
    /// tag counts from the start of the season for it, under TVDB's number or
    /// an earlier one (`cour_tags`), and a bare number from the start of the
    /// show.
    async fn is_read_from(&self, db: &SqlitePool, part: &Part) -> bool {
        let Part { id, at, .. } = *part;
        let row = series::get_by_anilist_id(db, id).await.ok().flatten();
        let counts_on = match (self.tag, &row) {
            (Some(tag), _) if tag > at.season => false,
            (Some(_), Some(row)) => row.numbering().tag_season == Some(at),
            (Some(_), None) => anibridge::tag_season(id, at.prior).await == Some(Some(at)),
            (None, Some(row)) => row.numbering().absolute_offset() == at.prior,
            (None, None) => {
                anime_relations::offset_for(id, None).is_some_and(|o| o.episodes == at.prior)
            }
        };
        counts_on && row.is_none_or(|row| self.fits(part, row.episodes))
    }

    /// Whether the numbers are those episodes of `part`, `count` episodes
    /// long, and no others of its own: `Show Part 2 - 13` can count within a
    /// second part of 13 as well as on from a first of 12.
    pub(super) fn fits(&self, part: &Part, count: Option<i32>) -> bool {
        let has = |last: i32| count.is_none_or(|count| last <= count);
        let counts_within = self.says_more && self.tag != Some(part.at.season) && has(self.last());
        has(self.last() - part.at.prior) && !counts_within
    }

    /// Whether a later season the numbers can run on into follows the entry.
    /// Of a sequel with no known offset a bare number may be its own.
    fn is_followed(&self, detail: &AnimeDetail) -> bool {
        let has = |relation: &str| {
            detail.relations.iter().any(|edge| {
                local_metadata::normalize_relation_type(edge.relation_type.trim()) == relation
                    && matches!(edge.format.trim(), "TV" | "TV_SHORT" | "ONA" | "")
            })
        };
        has("SEQUEL") && (self.tag.is_some() || self.named.offset > 0 || !has("PREQUEL"))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::{LibraryLinkOutcome, ReleaseFiles, resolve_or_add_series_for_grab};
    use crate::services::anibridge;
    use crate::services::cour_tags::fixtures::{
        CALAMITY, CONFLICT, SEPARATION, TYBW, make_series, seed_franchise,
    };
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

    /// The cours' places on TVDB, as the mappings hold them.
    const PLACES: &str = r#"{
        "anilist:116674": {"tvdb_show:74796:s17": {"1-13": "1-13"}},
        "anilist:159322": {"tvdb_show:74796:s17": {"1-13": "14-26"}},
        "anilist:169755": {"tvdb_show:74796:s17": {"1-14": "27-40"}},
        "anilist:185874": {"tvdb_show:74796:s17": {"1-": "41-"}}
    }"#;

    /// The same with nothing said of the third cour.
    const PLACES_WITH_A_GAP: &str = r#"{
        "anilist:116674": {"tvdb_show:74796:s17": {"1-13": "1-13"}},
        "anilist:159322": {"tvdb_show:74796:s17": {"1-13": "14-26"}},
        "anilist:185874": {"tvdb_show:74796:s17": {"1-": "41-"}}
    }"#;

    /// What a release is linked to with all four cours in the library:
    /// the entry and the episodes, or nothing.
    async fn linked(title: &str, places: &str) -> Option<(i64, Vec<i32>)> {
        // Nothing here is AniList's to answer.
        unsafe {
            std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9");
            std::env::set_var("JIKAN_API_BASE", "http://127.0.0.1:9");
            std::env::set_var("RYOKAN_KITSU_API_BASE", "http://127.0.0.1:9");
        }
        let db = in_memory_pool().await;
        seed_franchise(&db).await;
        anibridge::seed_mappings_for_tests(places).await;
        for (id, name) in [
            (TYBW, "BLEACH: Thousand-Year Blood War"),
            (
                SEPARATION,
                "BLEACH: Thousand-Year Blood War - The Separation",
            ),
            (CONFLICT, "BLEACH: Thousand-Year Blood War - The Conflict"),
            (CALAMITY, "BLEACH: Thousand-Year Blood War - The Calamity"),
        ] {
            let row = seed_series(&db, id, name).await;
            make_series(&db, row, id).await;
        }
        let state = build_test_app_state(db, None);
        let files = ReleaseFiles::Listed(Vec::new());
        match resolve_or_add_series_for_grab(&state, title, false, files).await {
            LibraryLinkOutcome::LinkedExisting {
                series,
                episode_numbers,
            } => Some((series.anilist_id, episode_numbers)),
            LibraryLinkOutcome::AmbiguousMatch { .. } => None,
            other => panic!("{title}: {other:?}"),
        }
    }

    #[rstest]
    #[case::the_fourth_cour(
        "[ToonsHub] Bleach Thousand-Year Blood War S01E49 1080p BILI WEB-DL",
        Some((CALAMITY, vec![9]))
    )]
    #[case::the_first_after_the_end(
        "[ToonsHub] Bleach Thousand-Year Blood War S01E14 1080p BILI WEB-DL",
        Some((SEPARATION, vec![1]))
    )]
    #[case::the_last_of_a_cour(
        "[ToonsHub] Bleach Thousand-Year Blood War S01E40 1080p BILI WEB-DL",
        Some((CONFLICT, vec![14]))
    )]
    #[case::its_own_last(
        "[ToonsHub] Bleach Thousand-Year Blood War S01E13 1080p BILI WEB-DL",
        Some((TYBW, vec![13]))
    )]
    #[case::past_them_all(
        "[ToonsHub] Bleach Thousand-Year Blood War S01E51 1080p BILI WEB-DL",
        None
    )]
    #[tokio::test]
    async fn a_number_past_the_end_is_the_cours_that_holds_it(
        #[case] title: &str,
        #[case] expected: Option<(i64, Vec<i32>)>,
    ) {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        assert_eq!(linked(title, PLACES).await, expected, "{title}");
        anibridge::clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_count_that_does_not_add_up_links_nothing() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let title = "[ToonsHub] Bleach Thousand-Year Blood War S01E49 1080p BILI WEB-DL";
        for places in [
            PLACES_WITH_A_GAP,
            "{\"anilist:1\": {\"tvdb_show:1:s1\": {}}}",
        ] {
            assert_eq!(linked(title, places).await, None, "{places}");
        }
        anibridge::clear_cache_for_tests().await;
    }
}
