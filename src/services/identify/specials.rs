//! Whose a show's special is.
//!
//! TVDB numbers a show's films, OVAs and specials together as season 0, so
//! `S00E08` alone doesn't say which of them it is. The title after the number
//! can ([`special_of`]), and so can the mappings, which know where most
//! entries sit in that season ([`whose_specials`]).

use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::sync::LazyLock;

use regex_lite::Regex;

use crate::services::{anibridge, media, release_title};

use super::graph::Franchise;
use super::names::{self, NameForm};
use super::{EntryCard, has_a_name_ending_in, reading};

/// A special's tag in a file name, with what parts it from the title: season
/// 0's, or the episode 0 of any season (`S06E00`).
static SPECIAL_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[\s._\[(-])s(?:0{1,2}[\s._-]?e\d{1,3}(?:v\d)?|\d{1,2}[\s._-]?e0{1,3}(?:v\d)?(?:[\s._)\]-]|$))[\s._)\]-]*",
    )
    .expect("SPECIAL_TAG compiles")
});

/// Which entry a show's special is, by what its file is called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialOf {
    Target,
    Another,
}

/// Whose film or special `file` is by the title it writes after a special's
/// tag: `Show - S00E08 - The Harbor` is "Show the Movie: The Harbor". `None`
/// when the title is no entry's, or could be two's.
pub fn special_of(franchise: &Franchise, file: &str) -> Option<SpecialOf> {
    let entries = titled_as(franchise, &file[SPECIAL_TAG.find(file)?.end()..])?;
    let is_the_target = entries.iter().any(|e| e.id == franchise.target().id);
    match (is_the_target, entries.len()) {
        (true, 1) => Some(SpecialOf::Target),
        (true, _) => None,
        (false, _) => Some(SpecialOf::Another),
    }
}

/// Whether `after`, what a numbered file's name has behind its number, is
/// another entry's title: `8 - Future Gospel` is not the OVA counted as the
/// eighth of the films. Not where that entry is of the target's own format: a
/// film's file can have a wrong film's title and the right number.
pub fn is_titled_as_another(franchise: &Franchise, after: &str) -> bool {
    let target = franchise.target();
    titled_as(franchise, after).is_some_and(|entries| {
        let is_a_like = |e: &&EntryCard| e.is_single_entry() && e.format == target.format;
        !entries.iter().any(is_a_like) && !entries.iter().any(|e| e.id == target.id)
    })
}

/// The entries whose title the text `after` a file's number is.
fn titled_as<'f>(franchise: &'f Franchise, after: &str) -> Option<Vec<&'f EntryCard>> {
    // `S00E31 [A Lonely Dragon Wants to be Loved]`: no group's name here.
    let in_brackets = after
        .strip_prefix('[')
        .and_then(|text| text.split_once(']'));
    let title = release_title::parse(in_brackets.map_or(after, |(title, _)| title)).series_title?;
    let title = NameForm::of(&title);
    let words: Vec<String> = reading::split(&franchise.apart, &title.latin);
    // `OVA 2` ends many names and picks none of them.
    let says_which =
        |word: &String| !names::says_no_entry(word) && word.chars().any(char::is_alphabetic);
    if !words.iter().any(says_which) {
        return None;
    }
    let is_titled_so = |e: &&EntryCard| has_a_name_ending_in(e, &words, title.part);
    let entries: Vec<_> = franchise.entries.iter().filter(is_titled_so).collect();
    (!entries.is_empty()).then_some(entries)
}

/// Where the mappings have a franchise's entries in TVDB's season 0.
#[derive(Debug, Clone, Default)]
pub(super) struct SeasonZero {
    /// The target's runs: how many specials come before one, and its last
    /// number when that is known.
    own: Vec<(i32, Option<i32>)>,
    /// The numbers of every other entry.
    others: Vec<RangeInclusive<i32>>,
}

impl SeasonZero {
    /// `None` for a TV series, whose specials are no episodes of it, and
    /// while the mappings are not in.
    pub(super) async fn of(franchise: &Franchise) -> Option<Self> {
        let target = franchise.target();
        if media::is_tv_format(&target.format) {
            return None;
        }
        // A row from the MAL fallback has the MAL id, negated.
        let id = match target.id {
            id if id < 0 => anibridge::lookup_anilist_by_mal(-id).await.unwrap_or(id),
            id => id,
        };
        let placed = anibridge::tvdb_placements_if_loaded(id).await?;
        let mut shows: BTreeSet<i64> = placed.iter().map(|p| p.tvdb_id).collect();
        for entry in franchise.entries.iter().filter(|e| e.id != target.id) {
            let placements = anibridge::tvdb_placements(entry.id).await;
            shows.extend(placements.iter().map(|p| p.tvdb_id));
        }
        let mut others = Vec::new();
        for show in shows {
            let spans = anibridge::tvdb_episode_spans(show, 0).await;
            others.extend(
                spans
                    .iter()
                    .filter(|span| span.anilist_id != id)
                    .map(|span| span.tmdb_start..=span.tmdb_end),
            );
        }
        let own = placed
            .iter()
            .filter(|p| p.season == 0)
            .filter_map(|p| Some((p.episode_offset?, p.last)))
            .collect();
        Some(Self { own, others })
    }

    fn whose(&self, numbers: RangeInclusive<i32>) -> Specials {
        let (first, last) = (*numbers.start(), *numbers.end());
        let is_own = |&(before, end): &(i32, Option<i32>)| {
            before == first - 1 && end.is_none_or(|end| last <= end)
        };
        // The mappings give some numbers to two entries.
        if self.own.iter().any(is_own) {
            return Specials::Targets;
        }
        let is_anothers =
            |other: &RangeInclusive<i32>| *other.start() <= last && first <= *other.end();
        if !self.own.is_empty() || self.others.iter().any(is_anothers) {
            Specials::Anothers
        } else {
            Specials::Unclaimed
        }
    }
}

/// Whose some of the show's specials are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Specials {
    Targets,
    /// Another entry's, or at least not the target's: it has other numbers.
    Anothers,
    /// No title says, and the mappings have no entry at the numbers.
    Unclaimed,
    /// No title says, and there are no mappings to ask.
    Unknown,
}

/// Whose the specials `numbers` are, one run of season 0 under the titles
/// `names`. A title outranks the number: groups don't all count as TVDB does.
pub fn whose_specials(
    franchise: &Franchise,
    names: &[String],
    numbers: RangeInclusive<i32>,
) -> Specials {
    let by_title: Vec<Option<SpecialOf>> = names
        .iter()
        .map(|name| special_of(franchise, name))
        .collect();
    if by_title.contains(&Some(SpecialOf::Another)) {
        return Specials::Anothers;
    }
    if !by_title.is_empty() && by_title.iter().all(|t| *t == Some(SpecialOf::Target)) {
        return Specials::Targets;
    }
    match &franchise.season_zero {
        Some(season_zero) => season_zero.whose(numbers),
        None => Specials::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::anilist::{AnimeDetail, RelatedEntry};
    use crate::services::identify::load_franchise;

    /// The show's TV series, which every film here belongs to.
    fn show(id: i64, name: &str) -> RelatedEntry {
        serde_json::from_value(serde_json::json!({
            "id": id, "id_mal": null, "title_romaji": name, "title_english": name,
            "title_native": "", "cover_url": "", "format": "TV", "status": "FINISHED",
            "status_display": "", "episodes": 26, "relation_type": "PARENT",
            "season_year": null, "media_type": "ANIME"
        }))
        .unwrap()
    }

    fn entry(id: i64, name: &str, format: &str, episodes: i32, of: RelatedEntry) -> AnimeDetail {
        let mut detail = crate::test_support::finished_detail(id, name, name, episodes);
        detail.format = format.to_string();
        detail.relations = vec![of];
        detail
    }

    /// The places are the mappings' own.
    #[tokio::test]
    async fn the_mappings_say_whose_a_special_is_when_its_title_does_not() {
        use Specials::{Anothers, Targets, Unclaimed};
        let _held = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::clear_cache_for_tests().await;
        anibridge::add_tvdb_episode_spans_for_tests(&[
            // One Piece's first three films.
            (81797, 1, 1, 8, 21, 1),
            (81797, 0, 2, 2, 459, 1),
            (81797, 0, 4, 4, 460, 1),
            (81797, 0, 6, 6, 461, 1),
            // Demon Slayer, whose third Infinity Castle film has no place.
            (348545, 1, 1, 26, 101922, 1),
            (348545, 0, 2, 2, 112151, 1),
            (348545, 0, 3, 6, 129627, 1),
            // Attack on Titan: Lost Girls, with a gap.
            (267440, 1, 1, 25, 16498, 1),
            (267440, 0, 20, 20, 99634, 1),
            (267440, 0, 22, 23, 99634, 2),
            (464419, 0, 18, 20, 199448, 1),
            // Two entries at one number.
            (1, 0, 4, 4, 2, 1),
            (1, 0, 4, 4, 3, 1),
        ])
        .await;
        let db = crate::test_support::in_memory_pool().await;
        let one_piece = entry(
            459,
            "ONE PIECE: The Movie",
            "MOVIE",
            1,
            show(21, "ONE PIECE"),
        );
        let castle = "Kimetsu no Yaiba: Mugenjou-hen Movie 3";
        let castle = entry(195201, castle, "MOVIE", 1, show(101922, "Kimetsu no Yaiba"));
        let girls = "Shingeki no Kyojin: Lost Girls";
        let girls = entry(99634, girls, "OVA", 3, show(16498, "Shingeki no Kyojin"));
        let mysteries = "Lord of Mysteries Specials";
        let mysteries = entry(
            199448,
            mysteries,
            "ONA",
            3,
            show(137667, "Lord of Mysteries"),
        );
        let shared = entry(2, "Show Title Movie", "MOVIE", 1, show(4, "Show Title"));
        for (detail, numbers, expected) in [
            (&one_piece, 2..=2, Targets),
            (&one_piece, 4..=4, Anothers),
            // Nobody's, and the film has a number of its own.
            (&one_piece, 3..=3, Anothers),
            (&castle, 2..=2, Anothers),
            (&castle, 6..=6, Anothers),
            (&castle, 17..=17, Unclaimed),
            (&girls, 20..=22, Anothers),
            (&mysteries, 18..=20, Targets),
            (&mysteries, 19..=21, Anothers),
            (&shared, 4..=4, Targets),
        ] {
            let franchise = load_franchise(&db, detail, 0, &[]).await;
            let names = ["Show - S00E02 - Movie 02.mkv".to_string()];
            let whose = whose_specials(&franchise, &names, numbers.clone());
            assert_eq!(whose, expected, "{} {numbers:?}", detail.title_romaji);
        }

        // A title that says which it is outranks the number.
        let franchise = load_franchise(&db, &castle, 0, &[]).await;
        let named = ["Show - S00E02 - Mugenjou-hen Movie 3.mkv".to_string()];
        assert_eq!(whose_specials(&franchise, &named, 2..=2), Targets);
        let unread = Franchise::from_detail(&castle, &[]);
        let bare = ["Show - S00E17.mkv".to_string()];
        assert_eq!(whose_specials(&unread, &bare, 17..=17), Specials::Unknown);
    }

    /// Mushoku Tensei II's episode 0 is TVDB's second special, an entry on
    /// MAL and no number of the season it opens.
    #[tokio::test]
    async fn an_episode_zero_mal_lists_is_no_part_of_its_season() {
        let _held = anibridge::TEST_CACHE_LOCK.lock().await;
        let mappings = include_str!("../../../tests/fixtures/anibridge_episode_zero.json");
        anibridge::seed_mappings_for_tests(mappings).await;
        let db = crate::test_support::in_memory_pool().await;
        let season = show(146065, "Show Title II");
        let special = entry(-55818, "Show Title II Episode 0", "SPECIAL", 1, season);
        let franchise = load_franchise(&db, &special, 0, &[]).await;
        let names = ["Show Title.mkv".to_string()];
        assert_eq!(
            whose_specials(&franchise, &names, 2..=2),
            Specials::Unclaimed
        );
        assert_eq!(
            whose_specials(&franchise, &names, 1..=1),
            Specials::Anothers
        );
        anibridge::clear_cache_for_tests().await;
    }
}
