//! What a pack named by a season alone holds, for a series that is a later
//! part of that season.
//!
//! AniList lists as two entries what TVDB and the release groups keep in
//! one season. `Umamusume.Cinderella.Gray.S01` is the first cour's 13
//! episodes and `Orient S01` both cours' 24, so the title doesn't say
//! whether the second cour is in the pack. Its file list does.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::{RssItem, RssSource, item_protocol};
use crate::models::series::Series;
use crate::services::download_client::protocol_for_indexer_kind;
use crate::services::numbering::Reading;
use crate::services::{auto_search, grab_commit, media, torrent_file};

/// File lists kept, all dropped when there are more.
const MAX_LISTS: usize = 64;
/// A list longer than this is no season pack, and counts as unreadable.
const MAX_VIDEOS: usize = 500;
/// How long a link that could not be read is left alone.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// The videos of each pack asked about, by info hash, or by link where
/// the item has none; `None` for a link that could not be read. A refused
/// pack is judged again at every sync while its feed lists it, and its
/// files don't change.
static LISTS: LazyLock<Mutex<HashMap<String, Listed>>> = LazyLock::new(Mutex::default);

type Listed = (Instant, Option<Arc<Vec<String>>>);

/// Whether `item`, a pack whose name fits an earlier part of the season
/// as well as `row`, holds every episode of `row`. `named` is the range its
/// title gives (`S01 (14-23)`), empty for most. `Err` is why it isn't taken.
pub(super) async fn check(
    row: &Series,
    item: &RssItem,
    named: &HashSet<i32>,
) -> Result<(), String> {
    if names_the_part(row, named) {
        return Ok(());
    }
    let Some(videos) = videos_of(item).await else {
        return Err(
            "Its name fits an earlier part of the season as well, and its file list can't be read"
                .to_string(),
        );
    };
    if holds_the_part(row, &videos) {
        Ok(())
    } else {
        Err(
            "Its name fits an earlier part of the season as well, and its files don't hold this series' episodes"
                .to_string(),
        )
    }
}

/// Whether the title's range is `row`'s episodes, counted on, and nothing
/// before them.
fn names_the_part(row: &Series, named: &HashSet<i32>) -> bool {
    let numbering = row.numbering();
    let season_prior = numbering.tag_season.map_or(0, |tag| tag.prior);
    [season_prior, numbering.absolute_offset()]
        .into_iter()
        .filter(|prior| *prior > 0 && named.iter().all(|n| n > prior))
        .any(|prior| {
            row.episodes.is_some_and(|count| {
                count > 0 && (1..=count).all(|episode| named.contains(&(episode + prior)))
            })
        })
}

/// Whether the pack's videos hold every episode of `row`, numbered so that
/// the import places them.
///
/// A season's tag counts from its start, and the import leaves the earlier
/// part's files. A bare number at or below what came before says nothing:
/// the import reads the first cour's `- 01` to `- 13` as this series' own,
/// so a pack with one is refused whole.
pub(super) fn holds_the_part(row: &Series, videos: &[String]) -> bool {
    let numbering = row.numbering();
    let Some(count) = row.episodes.filter(|count| *count > 0) else {
        return false;
    };
    let season_prior = numbering.tag_season.map_or(0, |tag| tag.prior);
    let before = season_prior.max(numbering.absolute_offset());
    if before == 0 {
        return false;
    }
    let anchors = grab_commit::series_anchors(row);
    let mut held: HashSet<i32> = HashSet::new();
    for name in videos {
        let Some(span) = media::parse_file_path_for(name, &anchors) else {
            continue;
        };
        if span.special && !anchors.specials_are_episodes() {
            continue;
        }
        let offset = match span.season {
            Some(season) => match numbering.tag_prior(season) {
                Some(prior) => prior,
                None => continue,
            },
            None if numbering.reading != Reading::Absolute && span.first <= before => {
                return false;
            }
            None => numbering.run_offset(span.first),
        };
        held.extend(span.episodes().map(|n| n - offset));
    }
    (1..=count).all(|episode| held.contains(&episode))
}

/// The videos the item's `.torrent` lists, extras left out. `None` when
/// there is nothing to read: a magnet alone, an NZB (fetching one can count
/// against an indexer's daily limit), a link that doesn't answer.
async fn videos_of(item: &RssItem) -> Option<Arc<Vec<String>>> {
    let protocol = match &item.source {
        RssSource::Indexer { kind, .. } => protocol_for_indexer_kind(kind),
        _ => None,
    };
    if protocol.or_else(|| item_protocol(item)) == Some("usenet") {
        return None;
    }
    let link = [&item.torrent, &item.link]
        .into_iter()
        .find(|url| url.starts_with("http://") || url.starts_with("https://"))?;
    let key = if item.info_hash.is_empty() {
        link
    } else {
        &item.info_hash
    };
    if let Some((read_at, videos)) = LISTS.lock().unwrap().get(key)
        && (videos.is_some() || read_at.elapsed() < RETRY_AFTER)
    {
        return videos.clone();
    }
    let videos = torrent_file::fetch_torrent_file_names(link)
        .await
        .map(|names| {
            names
                .into_iter()
                .filter(|name| {
                    auto_search::is_media_filename(name) && !media::path_names_extras(name)
                })
                .collect::<Vec<String>>()
        })
        .filter(|videos| videos.len() <= MAX_VIDEOS)
        .map(Arc::new);
    let mut lists = LISTS.lock().unwrap();
    if lists.len() >= MAX_LISTS {
        lists.clear();
    }
    lists.insert(key.clone(), (Instant::now(), videos.clone()));
    videos
}
