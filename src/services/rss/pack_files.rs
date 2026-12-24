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

use sqlx::SqlitePool;

use super::{RssItem, RssSource, item_protocol};
use crate::models::series::Series;
use crate::services::download_client::protocol_for_indexer_kind;
use crate::services::identify::{self, Franchise};
use crate::services::numbering::{Numbering, Reading};
use crate::services::release_title::{self, SeriesAnchors};
use crate::services::{auto_search, cour_tags, grab_commit, media, torrent_file};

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

/// Why a pack that may be another part of the season is not taken for a
/// later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackRefusal {
    /// There is no file list to say what it holds.
    Unread,
    /// Its files are not this series' episodes, or not all of them.
    OtherFiles,
}

impl PackRefusal {
    /// For a report line that has said the rest.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Unread => "its file list can't be read",
            Self::OtherFiles => "its files don't hold this series' episodes",
        }
    }
}

impl std::fmt::Display for PackRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Its name fits another part of the season as well, and {}",
            self.reason()
        )
    }
}

/// Whether `item`, a pack whose name fits another part of the season
/// as well as `row`, holds every episode of `row`. `named` is the range its
/// title gives (`S01 (14-23)`), empty for most.
pub(super) async fn check(
    db: &SqlitePool,
    row: &Series,
    item: &RssItem,
    named: &HashSet<i32>,
) -> Result<(), PackRefusal> {
    if names_the_part(row, named) {
        return Ok(());
    }
    let Some(videos) = videos_of(item).await else {
        return Err(PackRefusal::Unread);
    };
    // The import's own reading of the download: its season tags
    // (`cour_tags`), `None` where it files nothing, and its bare numbers as
    // one pack (`GrabSeries::numbering_of`).
    let release = cour_tags::Release {
        title: &item.title,
        files: &videos,
        whole_list: &[],
        listed: &videos,
        claimed: &[],
        posted: None,
        is_batch: true,
        left_over: false,
    };
    let Some(tags) = cour_tags::numbering_for(db, row, None, &release).await else {
        return Err(PackRefusal::OtherFiles);
    };
    let pack = grab_commit::GrabSeries::of(db, row)
        .await
        .numbering_of(&item.title, videos.iter().map(String::as_str));
    let numbering = match pack.reading {
        Reading::Absolute => Numbering {
            reading: pack.reading,
            ..tags
        },
        _ => tags,
    };
    if holds_the_part(row, numbering, &videos) {
        Ok(())
    } else {
        Err(PackRefusal::OtherFiles)
    }
}

/// The episodes before `row`, in its season where earlier parts share it.
pub(super) fn before_the_part(row: &Series) -> i32 {
    let numbering = row.numbering();
    numbering
        .tag_season
        .map_or(numbering.absolute_offset(), |tag| tag.prior)
}

/// Whether the range a title gives starts among the episodes before `row`,
/// and so can be an earlier part's.
pub(super) fn starts_before_the_part(row: &Series, named: &HashSet<i32>) -> bool {
    let before = before_the_part(row);
    named.iter().any(|n| *n <= before)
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
/// the import places them. `numbering` is what it reads them with.
///
/// A season's tag counts from its start, and the import leaves the earlier
/// part's files. So it does with a pack numbered through from an earlier part
/// into this one (`38` to `59` for ten episodes after 49), read absolute. Any
/// other bare number at or below what came before says nothing: where the
/// import reads the first cour's `- 01` to `- 13` as this series' own, a pack
/// with one is refused whole.
pub(super) fn holds_the_part(row: &Series, numbering: Numbering, videos: &[String]) -> bool {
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
        if span
            .season
            .is_some_and(|season| !numbering.tag_counts_on(season))
        {
            continue;
        }
        let mut episodes = grab_commit::file_slot_episodes(span, numbering).peekable();
        if span.season.is_none() && span.first <= before && episodes.peek() == Some(&span.first) {
            return false;
        }
        held.extend(episodes);
    }
    (1..=count).all(|episode| held.contains(&episode))
}

/// Whether the pack `item` holds the episodes of `franchise`'s target and of
/// the next part of its season, each once and numbered through. The import
/// splits such a pack between the two.
pub(super) async fn check_both_parts(
    franchise: &Franchise,
    anchors: &SeriesAnchors,
    item: &RssItem,
) -> Result<(), PackRefusal> {
    let videos = videos_of(item).await.ok_or(PackRefusal::Unread)?;
    let read = |name: &String| media::parse_file_path_for(name, anchors);
    let mut spans: Vec<_> = videos.iter().filter_map(read).collect();
    spans.retain(|span| !span.special);
    let mut numbers: Vec<i32> = spans.iter().flat_map(|s| s.first..=s.last).collect();
    numbers.sort_unstable();
    let title = release_title::parse(&item.title);
    let holds_both = spans.iter().all(|span| span.season == spans[0].season)
        && numbers.iter().copied().eq(1..=numbers.len() as i32)
        && identify::holds_the_target_and_the_next(franchise, &title, &HashSet::from_iter(numbers));
    holds_both.then_some(()).ok_or(PackRefusal::OtherFiles)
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
