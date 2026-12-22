//! Files whose own name says they are not the series' episode.
//!
//! The scan reads a number off a name and knows nothing of the series, so
//! in a flat folder `Special 01` and `Picture Drama 01` are episode 1 as
//! much as `- 01` is. This is that reading's second half, with the series'
//! names and format in hand. It only takes a file away on what the name
//! says itself: a name it cannot place is still the series'.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{LazyLock, Mutex};

use crate::models::series::Series;
use crate::services::grab_commit::{series_anchors, series_names};
use crate::services::media::{self, EpisodeFile};
use crate::services::release_title::{self, ExtraNumber, SeriesAnchors};

/// What a file's own name says about the number the scan read off it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Says {
    /// Nothing against its being the episode.
    Episode,
    /// It counts a TV series' specials or a disc's extras.
    Extra,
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
    Says::Episode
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

/// The files that are not the series' episodes by their own name taken out
/// of `files`, and those files.
pub(super) fn split(row: &Series, files: Vec<EpisodeFile>) -> (Vec<EpisodeFile>, Vec<EpisodeFile>) {
    let mut own = Vec::with_capacity(files.len());
    let mut otherwise = Vec::new();
    let read = read(row, &files);
    for (file, says) in files.into_iter().zip(read) {
        match says {
            Says::Episode => own.push(file),
            Says::Extra => otherwise.push(file),
        }
    }
    (own, otherwise)
}
