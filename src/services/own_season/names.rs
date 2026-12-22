//! Files whose own name says they are not the series' episode.
//!
//! The scan reads a number off a name and knows nothing of the series, so
//! in a flat folder `Special 01`, `Picture Drama 01` and another show's
//! `- 01` are episode 1 as much as the series' own is. This is that
//! reading's second half, with the series' names, format and franchise in
//! hand. It only takes a file away on what the name says itself: a name it
//! cannot place (an odd romanization, a short form) is still the series'.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, LazyLock, Mutex};

use sqlx::SqlitePool;

use crate::models::series::Series;
use crate::services::grab_commit::{series_anchors, series_names};
use crate::services::identify;
use crate::services::media::{self, EpisodeFile};
use crate::services::post_processing::franchise_of;
use crate::services::release_title::{self, ExtraNumber, SeriesAnchors};

/// What a file's own name says about the number the scan read off it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Says {
    /// Nothing against its being the episode.
    Episode,
    /// It counts a TV series' specials or a disc's extras.
    Extra,
    /// It goes by words that are none of the series' own, for the
    /// franchise to judge.
    GoesBy(Arc<str>),
}

/// Readings by the series' names and format and the file's name, which are
/// all [`says`] reads: library-wide pages ask about every file on every
/// view. Cleared whole past [`SAYS_CAP`].
static SAYS: LazyLock<Mutex<HashMap<u64, Says>>> = LazyLock::new(Default::default);
const SAYS_CAP: usize = 65_536;

/// Whether a file's name leaves room for the question: a tag is
/// `OwnSeason::owner`'s to judge, and Ryokan's own imports carry one.
pub(super) fn asks(file: &EpisodeFile) -> bool {
    media::file_name_span(&file.filename).is_some_and(|span| span.season.is_none())
}

fn says(base: &str, anchors: &SeriesAnchors, tv: bool) -> Says {
    let parsed = release_title::parse(base);
    // `[Season 0]` marks a special, and is also what the first Yu-Gi-Oh!
    // series goes by.
    let special = tv
        && !parsed.seasons.numbers.contains(&0)
        && media::file_name_span(base).is_some_and(|span| span.special);
    if special || parsed.extra_number(anchors) == ExtraNumber::Certain {
        return Says::Extra;
    }
    // Under a later season's marker the name is that season's, whatever
    // else it says, and the season may be the series' own.
    if parsed.seasons.numbers.iter().any(|season| *season != 1) {
        return Says::Episode;
    }
    let names = parsed.name_zones().names;
    match names.first() {
        Some(first) if !names.iter().any(|n| anchors.knows_every_word_of(n)) => {
            Says::GoesBy(first.as_str().into())
        }
        _ => Says::Episode,
    }
}

/// What each of `files` says, in their order.
fn read(row: &Series, files: &[EpisodeFile]) -> Vec<Says> {
    // Without a format an OVA entry's files are not known from a TV
    // series' specials.
    if row.format.trim().is_empty() {
        return vec![Says::Episode; files.len()];
    }
    let tv = media::is_tv_format(&row.format);
    let mut of_series = DefaultHasher::new();
    (series_names(row), tv).hash(&mut of_series);
    let anchors = LazyLock::new(|| series_anchors(row));
    files
        .iter()
        .map(|file| {
            if !asks(file) {
                return Says::Episode;
            }
            let base = file.filename.rsplit('/').next().unwrap_or(&file.filename);
            let mut key = of_series.clone();
            base.hash(&mut key);
            let key = key.finish();
            if let Some(hit) = SAYS.lock().unwrap().get(&key) {
                return hit.clone();
            }
            let read = says(base, &anchors, tv);
            let mut cache = SAYS.lock().unwrap();
            if cache.len() >= SAYS_CAP {
                cache.clear();
            }
            cache.insert(key, read.clone());
            read
        })
        .collect()
}

/// The names in `read` that are another series' of the franchise, with that
/// series. With no cached metadata there is no other to know of.
async fn others(
    db: &SqlitePool,
    row: &Series,
    read: &[Says],
) -> HashMap<Arc<str>, identify::OtherSeries> {
    let names: HashSet<Arc<str>> = read
        .iter()
        .filter_map(|says| match says {
            Says::GoesBy(name) => Some(name.clone()),
            _ => None,
        })
        .collect();
    if names.is_empty() {
        return HashMap::new();
    }
    let Some(franchise) = franchise_of(db, row).await else {
        return HashMap::new();
    };
    names
        .into_iter()
        .filter_map(|name| {
            let other = identify::another_series_by_name(&franchise, &name)?;
            Some((name, other))
        })
        .collect()
}

/// A scan by what the files' own names say.
#[derive(Default)]
pub(super) struct ByName {
    /// Nothing against their being the series' episodes.
    pub episodes: Vec<EpisodeFile>,
    /// Specials and extras, numbered on their own.
    pub extras: Vec<EpisodeFile>,
    /// Another series' of the franchise.
    pub others: Vec<EpisodeFile>,
}

pub(super) async fn split(db: &SqlitePool, row: &Series, files: Vec<EpisodeFile>) -> ByName {
    let read = read(row, &files);
    let others = others(db, row, &read).await;
    let mut by_name = ByName::default();
    for (file, says) in files.into_iter().zip(read) {
        match says {
            Says::Extra => by_name.extras.push(file),
            Says::GoesBy(name)
                if others
                    .get(&name)
                    .is_some_and(|other| other.has(file.episode_number)) =>
            {
                by_name.others.push(file)
            }
            Says::Episode | Says::GoesBy(_) => by_name.episodes.push(file),
        }
    }
    by_name
}
