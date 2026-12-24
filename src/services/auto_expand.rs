//! Sibling auto-expansion for multi-series batch releases.
//!
//! From a batch's file list and its parent's AniList detail, detect sibling
//! entries in the pack (sequels, prequels, side stories whose episodes are
//! present), add each to the library, and write `grabbed_torrent_series`
//! route rows so post-processing moves each file to the right series.
//!
//! Only a pack that a person picked adds series. One that Ryokan chose brings
//! what is missing in the ones there are (`pack_needs`).
//!
//! Runs at grab time once the client has the file list, and again at import
//! time as the fallback when the grab-time pass never ran (a metadata wait
//! that timed out), and for a sequel that only the files' numbers tell: how
//! long the files are has to agree. Takes the file list as an argument, so no
//! client is needed.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use sqlx::SqlitePool;

use crate::models::local_metadata::aired_later;
use crate::models::log::LogCategory;
use crate::models::{episode_tags, grabbed_torrents, metadata_cache, series};
use crate::services::anilist::AnimeDetail;
use crate::services::download_client::{self, DownloadClient};
use crate::services::grab_commit::GrabSeries;
use crate::services::grab_narrowing;
use crate::services::identify::{self, FileOwner, OwnerEntry, PackOwners};
use crate::services::numbering::{Numbering, NumberingSetting, OtherSeasons, Reading};
use crate::services::pack_needs;
use crate::services::post_processing::other_files::{NamedFile, later_season_files};
use crate::services::post_processing::single_entry::{self, PackFile};
use crate::services::post_processing::{self, first_season_only};
use crate::services::release_title::SeriesAnchors;
use crate::services::source::ClassificationResult;
use crate::services::{anibridge, anilist, auto_search, cour_tags, library_add, logger, media};

/// What each sibling's `episode_quality_tags` / `episode_grab_history` rows
/// are written with, so its page shows the download before the import.
pub struct AutoExpandGrabContext {
    pub classification: ClassificationResult,
    pub release_group: String,
    pub size_bytes: i64,
}

impl AutoExpandGrabContext {
    /// For a caller with the grab's row alone. The import classifies what
    /// lands.
    pub fn unread() -> Self {
        Self {
            classification: ClassificationResult::unknown(),
            release_group: String::new(),
            size_bytes: 0,
        }
    }
}

/// Give the files of a pack just grabbed to the series they belong to, so
/// those show the download before the import routes them. A task of its own:
/// the client can take minutes to have the file list. `parent_detail`: `None`
/// for the cached copy.
#[allow(clippy::too_many_arguments)]
pub fn split_pack_when_listed(
    db: &SqlitePool,
    client: &Arc<dyn DownloadClient>,
    info_hash: &str,
    parent_detail: Option<&AnimeDetail>,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    grab_ctx: AutoExpandGrabContext,
) {
    let db = db.clone();
    let client = client.clone();
    let hash = info_hash.to_string();
    let detail = parent_detail.cloned();
    let episodes = parent_episode_numbers.to_vec();
    let title = torrent_title.to_string();
    tokio::spawn(async move {
        let detail = match detail {
            Some(detail) => Some(detail),
            None => grab_narrowing::cached_detail(&db, parent_series_id).await,
        };
        if let Some(detail) = detail {
            expand_when_listed(
                &db,
                client,
                &hash,
                &detail,
                parent_series_id,
                &episodes,
                grab_id,
                &title,
                &grab_ctx,
            )
            .await;
        }
    });
}

/// Wait for the client's file list, then [`expand_from_files`] and have the
/// client skip what nothing needs. With no list by then the post-processing
/// pass goes on asking (`grab_narrowing::settle_owed`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn expand_when_listed(
    db: &SqlitePool,
    client: Arc<dyn DownloadClient>,
    info_hash: &str,
    parent_detail: &AnimeDetail,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    grab_ctx: &AutoExpandGrabContext,
) -> usize {
    // A usenet job is routed at import only: SAB's list for a queued job
    // is what was posted (par2 first), and a route's file numbers would not
    // be those of the unpacked folder.
    if info_hash.is_empty() || client.protocol() == "usenet" {
        return 0;
    }
    let wait = std::time::Duration::from_secs(180);
    let files = match download_client::wait_for_files(&*client, info_hash, wait).await {
        Ok(files) => files,
        Err(e) => {
            logger::info(
                db,
                LogCategory::Library,
                &format!(
                    "auto-expand: grab-time metadata wait failed for '{torrent_title}', post-processing tries again"
                ),
                &e,
            )
            .await;
            return 0;
        }
    };
    // The pass can have been first.
    let Some(_settling) = grab_narrowing::Settling::begin(db, grab_id).await else {
        return 0;
    };
    let filenames: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
    let added = expand_from_files(
        db,
        &filenames,
        parent_detail,
        parent_series_id,
        parent_episode_numbers,
        grab_id,
        torrent_title,
        grab_ctx,
    )
    .await;
    grab_narrowing::settle_split(db, &*client, grab_id, info_hash, torrent_title, &files).await;
    added
}

/// Returns the number of siblings newly added to the library. Route rows are
/// written for siblings already there too.
#[allow(clippy::too_many_arguments)]
pub async fn expand_from_files(
    db: &SqlitePool,
    filenames: &[String],
    parent_detail: &AnimeDetail,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    grab_ctx: &AutoExpandGrabContext,
) -> usize {
    expand(
        db,
        filenames,
        filenames,
        parent_detail,
        parent_series_id,
        parent_episode_numbers,
        grab_id,
        torrent_title,
        torrent_title,
        grab_ctx,
        When::Grabbed,
        None,
    )
    .await
}

/// [`expand_from_files`] for a pack some of whose files are left out
/// (empty names). `whole_list` is the client's list with those files, and
/// `parent_numbering` how the parent reads it (`GrabSeries::numbering_of`):
/// one season's files ticked alone don't say that they are another's.
#[allow(clippy::too_many_arguments)]
pub async fn expand_from_picked_files(
    db: &SqlitePool,
    filenames: &[String],
    whole_list: &[String],
    parent_detail: &AnimeDetail,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    grab_ctx: &AutoExpandGrabContext,
    parent_numbering: Numbering,
) -> usize {
    expand(
        db,
        filenames,
        whole_list,
        parent_detail,
        parent_series_id,
        parent_episode_numbers,
        grab_id,
        torrent_title,
        torrent_title,
        grab_ctx,
        When::Grabbed,
        Some(parent_numbering),
    )
    .await
}

/// [`expand_from_picked_files`] for the import's retry. `parent_episode_numbers` is
/// the grab's own list, never the series' whole range: that is written back as
/// the grab's coverage, and an upgrade of any covered episode removes the pack
/// from the client.
///
/// No `grabbed` tag row is written for the grab's own series: the import
/// writes each landed file's row, and a row here would replace one that
/// describes a file already on disk.
///
/// `pack_title` is the title the files are read by: the grab's, and none for a
/// folder that can hold other downloads' files.
///
/// `source_base` is where the files are. `routed` are those the grab's routes
/// take: with any, all that is left to decide is who gets the files no route
/// takes, by their numbers.
#[allow(clippy::too_many_arguments)]
pub async fn expand_from_files_at_import(
    db: &SqlitePool,
    filenames: &[String],
    whole_list: &[String],
    parent_detail: &AnimeDetail,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    pack_title: &str,
    grab_ctx: &AutoExpandGrabContext,
    parent_numbering: Numbering,
    source_base: &str,
    routed: &HashSet<usize>,
) -> usize {
    expand(
        db,
        filenames,
        whole_list,
        parent_detail,
        parent_series_id,
        parent_episode_numbers,
        grab_id,
        torrent_title,
        pack_title,
        grab_ctx,
        When::Importing {
            source_base,
            routed,
        },
        Some(parent_numbering),
    )
    .await
}

/// For each file of a download, the franchise entry its name gives it to when
/// that is not the series the download was grabbed for
/// (`identify::files_of_other_entries`). `names` is the client's whole list,
/// `release` the title it was grabbed under.
pub async fn files_of_other_entries(
    db: &SqlitePool,
    row: Option<&series::Series>,
    detail: &AnimeDetail,
    names: &[String],
    release: &str,
) -> PackOwners {
    // Which file is a film's or a one-episode entry's is `single_entry`'s to
    // say, and a series packed with one is not added by it.
    if row.is_some_and(single_entry::has_one_slot) {
        return PackOwners::none(names.len());
    }
    // Two files share a name before it counts, and one more differs.
    let videos = names.iter().filter(|n| auto_search::is_media_filename(n));
    if videos.count() < 3 {
        return PackOwners::none(names.len());
    }
    let mut alternates = row.map(|r| r.alternate_title_list()).unwrap_or_default();
    let offset = row.map_or(0, |r| r.cumulative_prior_episodes);
    let mut franchise = identify::load_listed_franchise(db, detail, offset, &alternates).await;
    // An alternate title is often the show's plain name, which is the first
    // season's own: as the series' it would claim that season's files.
    let given = alternates.len();
    alternates.retain(|title| !franchise.titles_another(title));
    if alternates.len() < given {
        franchise = identify::load_listed_franchise(db, detail, offset, &alternates).await;
    }
    // Settled by the person who picked how the numbers count, and by an offset
    // that is their only reading.
    let counts_on = row.and_then(|row| {
        let numbering = row.numbering();
        let automatic =
            NumberingSetting::from_str(&row.episode_numbering) == NumberingSetting::Automatic;
        let open = numbering.reading == Reading::Either || automatic && numbering.offset == 0;
        open.then_some(numbering.offset)
    });
    let (names, release) = (names.to_vec(), release.to_string());
    let count = names.len();
    let read = move || identify::files_of_other_entries(&franchise, &names, &release, counts_on);
    tokio::task::spawn_blocking(read)
        .await
        .unwrap_or_else(|_| PackOwners::none(count))
}

/// `names`, a download's whole list, with an empty name for each file that
/// its own gives to another entry than the library series `row`
/// ([`files_of_other_entries`]). With no detail cached every name stays.
pub(crate) async fn without_other_entries(
    db: &SqlitePool,
    row: &series::Series,
    names: &[String],
    release: &str,
) -> Vec<String> {
    let owners = match metadata_cache::get_by_series_id(db, row.id).await {
        Ok(Some(cached)) => {
            let read = files_of_other_entries(db, Some(row), &cached.detail, names, release);
            read.await.files
        }
        _ => Vec::new(),
    };
    names_left_to_the_parent(names, &owners)
}

/// The offset an entry's own episode numbers are read from in these files:
/// the first of its numberings that puts every file on one of its episodes
/// and no two on the same one. `None` when no numbering does.
fn own_numbering(
    spans: &[media::EpisodeSpan],
    episodes: Option<i32>,
    offsets: &[i32],
) -> Option<i32> {
    let mut held = std::collections::HashSet::new();
    if !spans
        .iter()
        .flat_map(|s| s.episodes())
        .all(|n| held.insert(n))
    {
        return None;
    }
    let first = held.iter().min().copied()?;
    let last = held.iter().max().copied()?;
    offsets.iter().copied().find(|offset| {
        let past = match episodes.filter(|n| *n > 0) {
            // A disc can split an episode AniList counts as one.
            Some(count) => last - offset > count + i32::from(*offset == 0),
            // An airing entry with no count yet: its numbers start at 1.
            None => first - offset != 1,
        };
        first > *offset && !past
    })
}

/// An entry that files of the pack are named as.
struct NamedEntry {
    id: i64,
    files: Vec<usize>,
    /// The entry with those files and the offset their numbers are read with.
    /// `None` when no one offset reads them, or nothing can take them.
    sibling: Option<auto_search::SiblingMatch>,
    /// The files' season tags count from two places in the entry.
    two_offsets: bool,
}

/// The entries the pack's files are named as.
async fn siblings_by_name(
    db: &SqlitePool,
    parent: &AnimeDetail,
    filenames: &[String],
    owners: &[Option<FileOwner>],
) -> Vec<NamedEntry> {
    let mut by_entry: std::collections::BTreeMap<i64, Vec<(usize, &OwnerEntry)>> =
        std::collections::BTreeMap::new();
    for (index, owner) in owners.iter().enumerate() {
        if let Some(FileOwner::Entry(entry)) = owner
            && !entry.special
            && filenames.get(index).is_some_and(|name| !name.is_empty())
        {
            by_entry.entry(entry.id).or_default().push((index, entry));
        }
    }
    let mut out = Vec::new();
    for (id, files) in by_entry {
        // A season tag says where the numbers count from. Files of two seasons
        // that both hold the entry have no one offset, and stay behind.
        let tagged: std::collections::BTreeSet<i32> =
            files.iter().filter_map(|(_, entry)| entry.tagged).collect();
        let mut named = NamedEntry {
            id,
            files: files.iter().map(|(index, _)| *index).collect(),
            sibling: None,
            two_offsets: tagged.len() > 1,
        };
        if !named.two_offsets {
            // A run split at the seasons says where this one begins, and the
            // files beside it have to count from there too.
            let mut offsets: Vec<i32> = tagged.into_iter().collect();
            if offsets.is_empty() {
                let every_file_can = |offset: &i32| {
                    let mut entries = files.iter().map(|(_, entry)| entry);
                    entries.all(|entry| entry.offsets.contains(offset))
                };
                offsets = files[0].1.offsets.clone();
                offsets.retain(every_file_can);
            }
            let title = &files[0].1.title;
            named.sibling = sibling_named(db, parent, filenames, &named, title, &offsets).await;
        }
        out.push(named);
    }
    out
}

/// An entry of the parent's franchise as a sibling with no files yet.
async fn sibling_card(
    db: &SqlitePool,
    parent: &AnimeDetail,
    id: i64,
) -> Option<auto_search::SiblingMatch> {
    let related = parent.relations.iter().find(|rel| {
        rel.id == id
            && rel.media_type.eq_ignore_ascii_case("ANIME")
            && auto_search::is_pack_candidate_relation(&rel.relation_type)
    });
    if let Some(rel) = related {
        return Some(auto_search::SiblingMatch::of(rel));
    }
    // Further along the franchise than the relations reach: only a
    // series the library has.
    let row = series::get_by_anilist_id(db, id).await.ok().flatten()?;
    Some(auto_search::SiblingMatch {
        anilist_id: row.anilist_id,
        mal_id: row.mal_id,
        title_romaji: row.title_romaji,
        title_english: row.title_english,
        title_native: row.title_native,
        cover_url: row.cover_url,
        format: row.format,
        status: row.status,
        episodes: row.episodes,
        season_year: row.season_year,
        matched_subtitle: String::new(),
        file_indices: Vec::new(),
        specials: Vec::new(),
        episode_offset: 0,
        by_number: false,
    })
}

async fn sibling_named(
    db: &SqlitePool,
    parent: &AnimeDetail,
    filenames: &[String],
    named: &NamedEntry,
    title: &str,
    offsets: &[i32],
) -> Option<auto_search::SiblingMatch> {
    let mut sibling = sibling_card(db, parent, named.id).await?;
    let anchors = sibling_anchors(&sibling);
    let spans: Vec<media::EpisodeSpan> = named
        .files
        .iter()
        .map(|i| media::parse_file_path_for(&filenames[*i], &anchors))
        .collect::<Option<_>>()?;
    sibling.episode_offset = own_numbering(&spans, sibling.episodes, offsets)?;
    sibling.matched_subtitle = title.to_string();
    sibling.file_indices = named.files.clone();
    Some(sibling)
}

/// Put what the names say in place of what a subtitle or a range of numbers
/// said of the same entry. The two can disagree on where its numbers count
/// from: a range takes `Mob Psycho 100 II - 13` alone, past the first season's
/// twelve, for the second season's first episode.
fn prefer_names(
    siblings: &mut Vec<auto_search::SiblingMatch>,
    named: Vec<NamedEntry>,
    owners: &[Option<FileOwner>],
) {
    for entry in named {
        let NamedEntry {
            id,
            files,
            sibling,
            two_offsets,
        } = entry;
        let known = siblings.iter_mut().find(|s| s.anilist_id == id);
        // What the entry has beside the named files. Where the two disagree,
        // only a file whose name says nothing against it stays the entry's,
        // and only by its subtitle.
        let others = |known: &auto_search::SiblingMatch, agreed: bool| -> Vec<usize> {
            let stays = |i: usize| agreed || !known.by_number && owners[i].is_none();
            let indices = known.file_indices.iter().copied();
            indices
                .filter(|i| !files.contains(i) && stays(*i))
                .collect()
        };
        match (sibling, known) {
            (Some(mut sibling), Some(known)) => {
                let agreed = known.episode_offset == sibling.episode_offset;
                sibling.file_indices.extend(others(known, agreed));
                sibling.file_indices.sort_unstable();
                sibling.specials = std::mem::take(&mut known.specials);
                *known = sibling;
            }
            (Some(sibling), None) => siblings.push(sibling),
            // The names leave the offset open. A range that took a part of the
            // files knows it no better, and one that took them all is no
            // longer the numbers' word alone.
            (None, Some(known)) => {
                let a_part = !files.iter().all(|i| known.file_indices.contains(i));
                if two_offsets || known.by_number && a_part {
                    known.file_indices = others(known, false);
                } else {
                    known.by_number = false;
                }
            }
            (None, None) => {}
        }
    }
    siblings.retain(|s| !s.file_indices.is_empty() || !s.specials.is_empty());
}

/// Give each season the specials that are named as its episodes are, unless a
/// subtitle gave one to an entry of its own. Their numbers are in no run of
/// episodes, so they say nothing of the offset. Ticked alone, a special brings
/// its season along as an episode would.
async fn add_specials_by_name(
    db: &SqlitePool,
    parent: &AnimeDetail,
    filenames: &[String],
    owners: &[Option<FileOwner>],
    siblings: &mut Vec<auto_search::SiblingMatch>,
) {
    for (index, owner) in owners.iter().enumerate() {
        let Some(FileOwner::Entry(entry)) = owner else {
            continue;
        };
        if !entry.special
            || filenames.get(index).is_none_or(String::is_empty)
            || siblings.iter().any(|s| s.file_indices.contains(&index))
        {
            continue;
        }
        // The import would read it as an episode of any other entry.
        let is_season = |s: &auto_search::SiblingMatch| media::is_tv_format(&s.format);
        match siblings.iter_mut().find(|s| s.anilist_id == entry.id) {
            Some(known) if is_season(known) => {
                known.file_indices.push(index);
                known.file_indices.sort_unstable();
            }
            Some(_) => {}
            None => {
                let card = sibling_card(db, parent, entry.id).await;
                siblings.extend(
                    card.filter(is_season)
                        .map(|card| auto_search::SiblingMatch {
                            matched_subtitle: entry.title.clone(),
                            file_indices: vec![index],
                            ..card
                        }),
                );
            }
        }
    }
}

fn sibling_anchors(sibling: &auto_search::SiblingMatch) -> SeriesAnchors {
    SeriesAnchors::new(&[
        sibling.title_romaji.as_str(),
        sibling.title_english.as_str(),
        sibling.title_native.as_str(),
    ])
    .with_specials_as_episodes(!media::is_tv_format(&sibling.format))
}

/// How many earlier episodes a pack's files count the parent's own on from:
/// the parent's offset when every number is past it and no file has a season
/// tag (`Mob Psycho 100 - 13` to `- 37` for the second season), else 0. A
/// split part counts on whatever else the pack holds.
///
/// Tags of the TVDB season the parent starts part-way into count on from
/// the episodes before it there (`Numbering::tag_season`): Spy x Family Part
/// 2's `S01E13` to `S01E25` are its own 1 to 13, not a run past its end.
/// They settle a pack that also holds bare numbers.
///
/// Negative for a later season of a show in one entry
/// (`cour_tags::later_season`). Two seasons that start from different
/// episodes have no one offset: 0, and each file is read by its tag.
fn counts_on_from(filenames: &[String], numbering: Numbering, anchors: &SeriesAnchors) -> i32 {
    let mut bare = None;
    let mut tagged = None;
    for name in filenames
        .iter()
        .filter(|name| auto_search::is_media_filename(name))
    {
        let Some(span) = media::parse_file_path_for(name, anchors) else {
            continue;
        };
        if span.special && !anchors.specials_are_episodes()
            || cour_tags::is_another_seasons(&numbering, name, &span)
        {
            continue;
        }
        match numbering.season_of(&span) {
            Some(season) => match numbering.tag_prior(season) {
                Some(prior) if tagged.is_none_or(|other| other == prior) => tagged = Some(prior),
                _ => return 0,
            },
            // Every bare number has to count on for the run to.
            None => {
                let offset = numbering.run_offset(span.first);
                bare = Some(bare.map_or(offset, |least: i32| least.min(offset)));
            }
        }
    }
    tagged.or(bare).unwrap_or(0)
}

/// What the detection is told about `parent`'s relations besides their
/// cards: the season of each and its own relations, from the details this
/// grab fetched (`neighbors`), the cached ones and the mappings. Only a
/// one-episode parent's series are told by it.
async fn pack_facts(
    db: &SqlitePool,
    parent: &AnimeDetail,
    neighbors: &HashMap<i64, AnimeDetail>,
    release: &str,
) -> auto_search::PackFacts {
    let mut facts = auto_search::PackFacts {
        release: release.to_string(),
        ..Default::default()
    };
    if parent.episodes != Some(1) {
        return facts;
    }
    let mut details: HashMap<i64, AnimeDetail> = HashMap::new();
    for rel in &parent.relations {
        let detail = match neighbors.get(&rel.id) {
            Some(detail) => Some(detail.clone()),
            None => metadata_cache::get_by_provider_id(db, rel.id)
                .await
                .ok()
                .flatten()
                .map(|cached| cached.detail),
        };
        details.extend(detail.map(|detail| (rel.id, detail)));
    }
    let further = details.values().flat_map(|detail| &detail.relations);
    for id in parent.relations.iter().chain(further).map(|rel| rel.id) {
        if !facts.seasons.contains_key(&id)
            && let Some(season) = first_season_of(id, details.get(&id)).await
        {
            facts.seasons.insert(id, season);
        }
    }
    facts.relations = details
        .into_iter()
        .map(|(id, detail)| (id, detail.relations))
        .collect();
    facts
}

/// The season an entry's first episode is in: TVDB's by the mappings, or
/// season 1 for one they do not place and that nothing came before. `None`
/// when neither says: a part that begins inside a season, a sequel nobody
/// placed, an entry with no `detail` at hand.
async fn first_season_of(anilist_id: i64, detail: Option<&AnimeDetail>) -> Option<i32> {
    let placed: Vec<_> = anibridge::tvdb_placements(anilist_id)
        .await
        .into_iter()
        .filter(|placed| placed.season > 0)
        .collect();
    if placed.is_empty() {
        return (!follows_another(detail?)).then_some(1);
    }
    let mut from_its_start = placed
        .iter()
        .filter(|placed| placed.episode_offset.unwrap_or(0) == 0);
    match (from_its_start.next(), from_its_start.next()) {
        (Some(only), None) => Some(only.season),
        _ => None,
    }
}

/// Whether an entry has a PREQUEL that did not air after it.
fn follows_another(detail: &AnimeDetail) -> bool {
    detail.relations.iter().any(|rel| {
        rel.media_type.eq_ignore_ascii_case("ANIME")
            && rel.relation_type == "PREQUEL"
            && !aired_later(rel.season_year, detail.season_year)
    })
}

/// The sequels an entry lists that a pack can be numbered on into. Numbers
/// follow the airing order and AniList's links the story, so two kinds are left
/// out: a sequel that aired before the entry, and one beside a prequel of the
/// same length that aired after the entry. A shorter prequel says nothing: it is
/// often a special set earlier.
fn sequels_in_airing_order(detail: &AnimeDetail) -> Vec<i64> {
    let listed = |relation: &'static str| {
        detail.relations.iter().filter(move |rel| {
            rel.relation_type == relation && rel.media_type.eq_ignore_ascii_case("ANIME")
        })
    };
    listed("SEQUEL")
        .filter(|rel| !aired_later(detail.season_year, rel.season_year))
        .filter(|rel| {
            !listed("PREQUEL").any(|prequel| {
                prequel.episodes == rel.episodes
                    && aired_later(prequel.season_year, detail.season_year)
            })
        })
        .map(|rel| rel.id)
        .collect()
}

/// A pack's parent with its neighbors' relations grafted on, and the details
/// of those neighbors.
struct WalkedParent {
    parent: AnimeDetail,
    neighbors: HashMap<i64, AnimeDetail>,
    /// `PackFacts::sequels`.
    sequels: HashMap<i64, Vec<i64>>,
    /// `PackFacts::continuations`.
    continuations: HashSet<i64>,
    /// Whether the parent itself comes after another entry.
    follows_another: bool,
}

/// The parent's sequels, and those of its own prequels and sequels: AniList
/// has Owarimonogatari 2nd Season as the sequel of an earlier arc only.
fn continuations_of(parent: &AnimeDetail, neighbors: &HashMap<i64, AnimeDetail>) -> HashSet<i64> {
    let listed = |detail: &AnimeDetail, relations: &[&str]| -> Vec<i64> {
        let of_a_season = |rel: &&anilist::RelatedEntry| {
            relations.contains(&rel.relation_type.as_str())
                && rel.media_type.eq_ignore_ascii_case("ANIME")
        };
        let relations = detail.relations.iter();
        relations.filter(of_a_season).map(|rel| rel.id).collect()
    };
    let mut out: HashSet<i64> = listed(parent, &["PREQUEL", "SEQUEL"])
        .iter()
        .filter_map(|id| neighbors.get(id))
        .chain([parent])
        .flat_map(|detail| listed(detail, &["SEQUEL"]))
        .collect();
    out.remove(&parent.id);
    out
}

async fn walk_relations(db: &SqlitePool, parent_detail: &AnimeDetail) -> WalkedParent {
    // Depth-1 transitive walk: AniList misses direct edges across split
    // sagas (Owarimonogatari doesn't list Owarimonogatari 2nd Season), so
    // each walkable neighbor's own relations are grafted onto the parent
    // before detection. Capped by `TRANSITIVE_WALK_MAX_FETCHES`. A neighbor
    // that can't be fetched is skipped.
    let mut walk_ids: Vec<i64> = Vec::new();
    let mut walk_id_to_type: std::collections::HashMap<i64, String> =
        std::collections::HashMap::new();
    for rel in &parent_detail.relations {
        if walk_ids.len() >= auto_search::TRANSITIVE_WALK_MAX_FETCHES {
            break;
        }
        if !auto_search::is_transitive_walk_source(&rel.relation_type) {
            continue;
        }
        if !rel.media_type.eq_ignore_ascii_case("ANIME") {
            continue;
        }
        if rel.id <= 0 {
            continue;
        }
        walk_ids.push(rel.id);
        walk_id_to_type.insert(rel.id, rel.relation_type.clone());
    }
    let mut neighbor_details: std::collections::HashMap<i64, anilist::AnimeDetail> =
        if walk_ids.is_empty() {
            std::collections::HashMap::new()
        } else {
            match anilist::get_anime_details_batch(&walk_ids).await {
                Ok(map) => map,
                Err(e) => {
                    tracing::debug!(
                        "auto-expand: transitive neighbor batch fetch failed err={}",
                        e
                    );
                    // Chunks that finished before the failure are in
                    // DETAIL_CACHE.
                    let mut partial = std::collections::HashMap::new();
                    for rel_id in &walk_ids {
                        if let Some(detail) = anilist::cached_anime_detail(*rel_id).await {
                            partial.insert(*rel_id, detail);
                        }
                    }
                    if !partial.is_empty() {
                        tracing::debug!(
                            "auto-expand: recovered {} partial neighbor(s) from DETAIL_CACHE",
                            partial.len()
                        );
                    }
                    partial
                }
            }
        };
    for rel_id in &walk_ids {
        if neighbor_details.contains_key(rel_id) {
            continue;
        }
        if let Ok(Some(cached)) = metadata_cache::get_by_provider_id(db, *rel_id).await {
            neighbor_details.insert(*rel_id, cached.detail);
        } else {
            let rel_type = walk_id_to_type.get(rel_id).cloned().unwrap_or_default();
            tracing::debug!(
                "auto-expand: transitive neighbor missing from batch rel_id={} rel_type={}",
                rel_id,
                rel_type
            );
        }
    }
    let listed_sequels = |detail: &AnimeDetail| (detail.id, sequels_in_airing_order(detail));
    WalkedParent {
        parent: auto_search::expand_parent_with_transitive_relations(
            parent_detail,
            &neighbor_details,
        ),
        sequels: std::iter::once(parent_detail)
            .chain(neighbor_details.values())
            .map(listed_sequels)
            .collect(),
        continuations: continuations_of(parent_detail, &neighbor_details),
        neighbors: neighbor_details,
        follows_another: follows_another(parent_detail),
    }
}

/// The pack's names, another entry's files blank: those say nothing of how
/// the parent's are numbered.
fn names_left_to_the_parent(filenames: &[String], owners: &[Option<FileOwner>]) -> Vec<String> {
    filenames
        .iter()
        .enumerate()
        .map(|(i, name)| match owners.get(i) {
            Some(Some(_)) => String::new(),
            _ => name.clone(),
        })
        .collect()
}

/// The files of a pack that `numbering` gives to another season than the
/// parent's (`cour_tags::is_another_seasons`).
fn files_of_other_seasons(
    filenames: &[String],
    numbering: Numbering,
    anchors: &SeriesAnchors,
) -> HashSet<usize> {
    if numbering.other_seasons.is_empty() {
        return HashSet::new();
    }
    (0..filenames.len())
        .filter(|&i| {
            let name = &filenames[i];
            media::parse_file_path_for(name, anchors)
                .is_some_and(|span| cour_tags::is_another_seasons(&numbering, name, &span))
        })
        .collect()
}

/// The sibling entries a pack's files belong to.
pub(crate) struct PackSiblings {
    pub(crate) siblings: Vec<auto_search::SiblingMatch>,
    /// The parent's part number, when it is one film of a run and the pack
    /// has its film under that number.
    own_film_part: Option<i32>,
}

impl PackSiblings {
    /// The offset the parent's files are read with when its own film is
    /// pinned: the import reads the parent's route with it
    /// (`route_offset_for`), except under the absolute reading.
    pub(crate) fn pinned_offset(&self, numbering: Numbering) -> Option<i32> {
        self.own_film_part
            .filter(|_| numbering.reading != Reading::Absolute)
            .map(|part| part - 1)
    }
}

/// Which files of a pack are sibling entries' and not the parent's, for a
/// parent with one episode, before anything is written. `numbering` and
/// `anchors` are how the parent reads the files, and `release` is the pack's
/// title. No file is another entry's by its name here
/// ([`files_of_other_entries`]).
pub(crate) async fn siblings_of_single_entry(
    db: &SqlitePool,
    release: &str,
    filenames: &[String],
    parent_detail: &AnimeDetail,
    numbering: Numbering,
    anchors: &SeriesAnchors,
) -> PackSiblings {
    let walked = walk_relations(db, parent_detail).await;
    siblings_of(db, release, filenames, &walked, &[], numbering, anchors).await
}

async fn siblings_of(
    db: &SqlitePool,
    release: &str,
    filenames: &[String],
    WalkedParent {
        parent,
        neighbors,
        sequels,
        continuations,
        follows_another,
    }: &WalkedParent,
    owners: &[Option<FileOwner>],
    numbering: Numbering,
    anchors: &SeriesAnchors,
) -> PackSiblings {
    let named_elsewhere = |i: usize| owners.get(i).is_some_and(Option::is_some);
    let parents_names = names_left_to_the_parent(filenames, owners);
    // A one-film part's own film (`S09E02` or `02` of three films numbered
    // 1 to 3, grabbed for Part 2) stays with the parent as its episode 1:
    // what the narrowing leaves of such a pack is that file alone, which
    // the range fallback would read as past the parent's one episode and
    // give to the next part. Its number also says the pack counts on from
    // the earlier parts. Found by the import's own reading of each name.
    let film_part = auto_search::film_part_number(parent);
    let own_film: Option<(i32, Vec<usize>)> = film_part
        .map(|part| {
            let files = (0..filenames.len())
                .filter(|&i| {
                    auto_search::is_media_filename(&filenames[i])
                        && !named_elsewhere(i)
                        && media::parse_file_path_for(&filenames[i], anchors).is_some_and(|span| {
                            !span.special && span.first == part && span.last == part
                        })
                })
                .collect();
            (part, files)
        })
        .filter(|(_, files): &(i32, Vec<usize>)| !files.is_empty());
    let detect_names: Vec<String> = match &own_film {
        Some((_, own)) => filenames
            .iter()
            .enumerate()
            .map(|(i, name)| {
                if own.contains(&i) {
                    String::new()
                } else {
                    name.clone()
                }
            })
            .collect(),
        None => filenames.to_vec(),
    };
    let offset = match &own_film {
        Some((part, _)) => part - 1,
        // No entry's numbers run on from the show's specials.
        None if numbering.tag_prior(0).is_some() => 0,
        None => counts_on_from(&parents_names, numbering, anchors),
    };
    let mut facts = pack_facts(db, parent, neighbors, release).await;
    let others = numbering.other_seasons;
    let apart = match others.has(1, true) {
        true => others,
        // A first season's sequel can number on from it: `S02E13` after
        // twelve episodes.
        false => OtherSeasons {
            from_an_earlier_part: others.from_an_earlier_part,
            ..Default::default()
        },
    };
    let apart = Numbering {
        other_seasons: apart,
        ..numbering
    };
    facts.numbered_apart = files_of_other_seasons(filenames, apart, anchors);
    facts.continuations = Some(continuations.clone());
    // A pack counted from 1 and grabbed for a later season can begin with the
    // seasons before it. Where the parent's episodes end is a guess then, and
    // the parent's sequel must not settle a tie on top of it.
    if offset != 0 || !follows_another {
        facts.sequels = sequels.clone();
    }
    let detect = |names: &[String]| {
        // A film part whose own number is not in the pack as an episode
        // (TVDB's `S00E19`): the numbers do not say where the parts begin, so
        // only a subtitle can name a sibling.
        if film_part.is_some() && own_film.is_none() {
            auto_search::detect_siblings_by_subtitle(names, parent, offset, &facts)
        } else {
            auto_search::detect_siblings_numbered_from(names, parent, offset, &facts)
        }
    };
    let mut siblings = detect(&detect_names);
    if owners.iter().any(Option::is_some) {
        // A file's own name outranks a sibling's subtitle or a range of
        // numbers that would hold it. A name that fits several entries still
        // says its number does not run on from the parent's.
        let contradicted = siblings.iter().any(|s| {
            s.file_indices.iter().any(|i| match owners.get(*i) {
                Some(Some(FileOwner::Entry(e))) if !e.special => e.id != s.anilist_id,
                Some(Some(_)) => s.by_number,
                _ => false,
            })
        });
        if contradicted {
            let by_subtitle: std::collections::HashSet<usize> = siblings
                .iter()
                .filter(|s| !s.by_number)
                .flat_map(|s| s.file_indices.iter().copied())
                .collect();
            let unnamed: Vec<String> = detect_names
                .iter()
                .zip(owners)
                .enumerate()
                .map(|(i, (name, owner))| match owner {
                    None => name.clone(),
                    Some(owner) if !owner.is_sure() && by_subtitle.contains(&i) => name.clone(),
                    Some(_) => String::new(),
                })
                .collect();
            siblings = detect(&unnamed);
        }
        let named = siblings_by_name(db, parent, filenames, owners).await;
        prefer_names(&mut siblings, named, owners);
        add_specials_by_name(db, parent, filenames, owners, &mut siblings).await;
    }
    PackSiblings {
        siblings,
        own_film_part: own_film.map(|(part, _)| part),
    }
}

/// Which of the two call sites is asking.
#[derive(Clone, Copy)]
enum When<'a> {
    Grabbed,
    /// See [`expand_from_files_at_import`].
    Importing {
        source_base: &'a str,
        routed: &'a HashSet<usize>,
    },
}

/// Whether a file that plays `seconds` can be an episode of `minutes`, as
/// AniList rounds it: a quarter off either way, or two minutes for a short.
fn is_about_as_long(seconds: f64, minutes: i32) -> bool {
    let expected = f64::from(minutes) * 60.0;
    (seconds - expected).abs() <= (expected / 4.0).max(120.0)
}

/// How long AniList says an episode of `anilist_id` is, in minutes. `Ok(None)`
/// when it doesn't say, `Err` when it can't be asked.
async fn episode_minutes(
    db: &SqlitePool,
    neighbors: &HashMap<i64, AnimeDetail>,
    anilist_id: i64,
) -> Result<Option<i32>, String> {
    let said = |detail: &AnimeDetail| detail.duration.filter(|minutes| *minutes > 0);
    if let Some(minutes) = neighbors.get(&anilist_id).and_then(said) {
        return Ok(Some(minutes));
    }
    let cached = metadata_cache::get_by_provider_id(db, anilist_id).await;
    if let Some(minutes) = cached.ok().flatten().and_then(|c| said(&c.detail)) {
        return Ok(Some(minutes));
    }
    let asked = anilist::get_anime_details_batch(&[anilist_id]).await?;
    Ok(asked.get(&anilist_id).and_then(said))
}

/// Keep the details that tell the import which files are `sequels`': AniList
/// may not answer by then.
async fn keep_for_the_import(
    db: &SqlitePool,
    neighbors: &HashMap<i64, AnimeDetail>,
    sequels: &[i64],
) {
    let mut unknown = sequels.to_vec();
    unknown.retain(|id| !neighbors.contains_key(id));
    let asked = anilist::get_anime_details_batch(&unknown).await;
    for detail in neighbors.values().chain(asked.unwrap_or_default().values()) {
        if let Ok(None) = metadata_cache::get_by_provider_id(db, detail.id).await {
            let _ = metadata_cache::upsert_provider(db, detail.id, detail.id_mal, detail).await;
        }
    }
}

/// Why the files that only their numbers give to `sibling` are not taken for
/// its episodes: they are not about as long, or that can't be told. With no
/// length on AniList the numbers decide.
async fn not_its_length(
    db: &SqlitePool,
    sibling: &auto_search::SiblingMatch,
    filenames: &[String],
    source_base: &str,
    neighbors: &HashMap<i64, AnimeDetail>,
) -> Option<String> {
    let minutes = match episode_minutes(db, neighbors, sibling.anilist_id).await {
        Ok(Some(minutes)) => minutes,
        Ok(None) => return None,
        Err(e) => return Some(format!("AniList can't say how long its episodes are ({e})")),
    };
    let anchors = sibling_anchors(sibling);
    let files = sibling.file_indices.iter();
    let paths = files.map(|&i| (i, Path::new(source_base).join(&filenames[i])));
    let probes = post_processing::probe_sources(source_base, paths.collect()).await;
    let mut lengths: Vec<f64> = probes
        .into_iter()
        .filter_map(|(i, probe)| {
            let seconds = probe.json()?.seconds()?;
            // A file of two episodes is twice as long.
            let span = media::parse_file_path_for(&filenames[i], &anchors);
            Some(seconds / span.map_or(1, |span| span.episodes().count().max(1)) as f64)
        })
        .collect();
    lengths.sort_by(f64::total_cmp);
    let Some(&typical) = lengths.get(lengths.len() / 2) else {
        return Some("ffprobe can't tell how long the files are".to_string());
    };
    (!is_about_as_long(typical, minutes)).then(|| {
        format!(
            "they are about {:.0} minutes long and its episodes {minutes}",
            typical / 60.0
        )
    })
}

async fn is_in_library(db: &SqlitePool, anilist_id: i64, mal_id: Option<i64>) -> bool {
    let row = library_add::find_by_ids(db, Some(anilist_id), mal_id).await;
    matches!(row, Ok(Some(_)))
}

/// Write the pack's routes, then `grabbed` rows for the siblings' episodes, so
/// their pages show the download. In that order: with the rows alone, the
/// episodes would read as on their way when the pack is split again. `false`
/// when the routes were not saved.
async fn write_routes(
    db: &SqlitePool,
    routes: &[grabbed_torrents::GrabSeriesRoute],
    parent_series_id: i64,
    torrent_title: &str,
    grab_ctx: &AutoExpandGrabContext,
) -> bool {
    if let Err(e) = grabbed_torrents::record_grab_series_routes(db, routes).await {
        logger::warn(
            db,
            LogCategory::Library,
            &format!("auto-expand: failed to write route rows for '{torrent_title}'"),
            &e.to_string(),
        )
        .await;
        return false;
    }
    for route in routes.iter().filter(|r| r.series_id != parent_series_id) {
        for &episode in &route.episode_numbers {
            let tagged = episode_tags::record_grab(
                db,
                route.series_id,
                episode,
                &grab_ctx.classification,
                torrent_title,
                &grab_ctx.release_group,
                grab_ctx.size_bytes,
                true,
            );
            if let Err(e) = tagged.await {
                logger::warn(
                    db,
                    LogCategory::Library,
                    &format!(
                        "Auto-expand: failed to backfill grab history for sibling {} ep {episode}",
                        route.series_id,
                    ),
                    &format!("{torrent_title}: {e}"),
                )
                .await;
            }
        }
    }
    true
}

/// Keep `files`, which no route takes, out of the import: it gives a file
/// without a route to the grab's series.
async fn leave_unrouted_files(db: &SqlitePool, grab_id: i64, torrent_title: &str, files: &[usize]) {
    if let Err(e) = grabbed_torrents::import_only_routed_files(db, grab_id).await {
        logger::warn(
            db,
            LogCategory::Library,
            &format!(
                "Auto-expand: failed to leave {} file(s) of '{torrent_title}' out of the import",
                files.len(),
            ),
            &e.to_string(),
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn expand(
    db: &SqlitePool,
    filenames: &[String],
    whole_list: &[String],
    parent_detail: &AnimeDetail,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    pack_title: &str,
    grab_ctx: &AutoExpandGrabContext,
    when: When<'_>,
    parent_numbering: Option<Numbering>,
) -> usize {
    // Judge the file list before anything is written. A misgrab must not
    // add siblings, write routes or widen the grab's coverage: the
    // unclaimed-files fallback below would route every wrong file to the
    // parent and legitimize it.
    //
    // A stamped verdict is final whoever stamped it (the sweep can condemn
    // the grab between two of the grab-time waiter's polls). Only an unjudged
    // grab is assessed here.
    let already_misgrab = match grabbed_torrents::get_verification(db, grab_id)
        .await
        .as_deref()
    {
        Some("misgrab") => true,
        Some(_) => false,
        None => match grabbed_torrents::get_by_id(db, grab_id).await {
            Ok(Some(grab)) => {
                let row = series::get_by_id(db, parent_series_id).await.ok().flatten();
                let aliases = crate::services::misgrab::aliases_for_detail(
                    db,
                    row.as_ref(),
                    parent_detail.clone(),
                    filenames,
                )
                .await;
                crate::services::misgrab::assess_and_stamp(db, &grab, filenames, &aliases)
                    .await
                    .is_misgrab()
            }
            _ => false,
        },
    };
    if already_misgrab {
        logger::info(
            db,
            LogCategory::Library,
            &format!(
                "Auto-expand: skipping '{}', its files name a different series",
                torrent_title
            ),
            "the misgrab sweep removes and blocklists it",
        )
        .await;
        return 0;
    }

    let parent_title = if !parent_detail.title_english.is_empty() {
        parent_detail.title_english.as_str()
    } else {
        parent_detail.title_romaji.as_str()
    };

    if parent_detail.id <= 0 {
        logger::debug(
            db,
            LogCategory::Library,
            "Auto-expand: skipping sibling detection, parent has no AniList id",
            &format!(
                "parent_series_id={}, torrent='{}'",
                parent_series_id, torrent_title
            ),
        )
        .await;
        return 0;
    }

    logger::debug(
        db,
        LogCategory::Library,
        &format!(
            "Auto-expand: scanning {} file(s) for siblings of '{}'",
            filenames.len(),
            parent_title
        ),
        &format!(
            "parent_anilist_id={}, torrent='{}'",
            parent_detail.id, torrent_title
        ),
    )
    .await;

    let walked = walk_relations(db, parent_detail).await;
    // A number in the parent's own name is never a file's episode, and an
    // absolute-numbered file lands in its relative slot. The anchors are the
    // import's own (`series_anchors`), so both read a file alike.
    let parent_row = series::get_by_id(db, parent_series_id).await.ok().flatten();
    let PackOwners {
        files: owners,
        split_at,
    } = files_of_other_entries(
        db,
        parent_row.as_ref(),
        &walked.parent,
        whole_list,
        pack_title,
    )
    .await;
    let named_elsewhere = |i: usize| owners.get(i).is_some_and(Option::is_some);
    let parents_names = names_left_to_the_parent(filenames, &owners);
    // The import's list can hold other downloads' files. It has judged the
    // seasons of the ones that don't.
    let judged_empty = parent_numbering.is_some_and(|n| n.other_seasons.is_empty());
    let listed = match when {
        When::Importing { .. } if judged_empty => &[],
        _ => whole_list,
    };
    let (parent_numbering, parent_anchors) = match &parent_row {
        Some(row) => {
            let release = cour_tags::Release {
                title: torrent_title,
                files: &parents_names,
                whole_list: &names_left_to_the_parent(whole_list, &owners),
                listed,
                claimed: parent_episode_numbers,
                posted: None,
                // One file ticked of a pack is still a pack's.
                is_batch: whole_list
                    .iter()
                    .filter(|name| auto_search::is_media_filename(name))
                    .count()
                    > 1,
                left_over: owners.iter().any(Option::is_some),
            };
            let Some(tags) = cour_tags::numbering_for(db, row, Some(parent_detail), &release).await
            else {
                logger::info(
                    db,
                    LogCategory::Library,
                    &format!(
                        "Auto-expand: skipping '{}', its season tags can't be read for '{}'",
                        torrent_title, parent_title
                    ),
                    "nothing says which of the series' episodes they are, or that they are its own",
                )
                .await;
                return 0;
            };
            let parent = GrabSeries::of(db, row).await.with_numbering(tags);
            let numbering = match parent_numbering {
                Some(whole_pack) => Numbering {
                    reading: whole_pack.reading,
                    ..tags
                },
                None => parent.numbering_of(torrent_title, filenames.iter().map(String::as_str)),
            };
            (numbering, parent.anchors().clone())
        }
        None => (
            Numbering::default(),
            SeriesAnchors::new(&auto_search::collect_aliases(parent_detail))
                .with_specials_as_episodes(!media::is_tv_format(&parent_detail.format)),
        ),
    };
    let parent_numbering = match split_at {
        Some(offset) => Numbering {
            offset,
            reading: Reading::Either,
            ..parent_numbering
        },
        None => parent_numbering,
    };
    // A file whose season can't be read is nobody's: the import leaves it.
    let read_names: Vec<String> = filenames
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let unread = !named_elsewhere(i)
                && media::parse_file_path_for(name, &parent_anchors)
                    .is_some_and(|span| parent_numbering.is_unread(&span));
            if unread { String::new() } else { name.clone() }
        })
        .collect();
    let filenames = read_names.as_slice();
    let pack = siblings_of(
        db,
        torrent_title,
        filenames,
        &walked,
        &owners,
        parent_numbering,
        &parent_anchors,
    )
    .await;
    let pinned_offset = pack.pinned_offset(parent_numbering);
    let siblings = pack.siblings;

    // No early return without siblings: the parent-file walk below still
    // corrects the grab's `episode_numbers` / `is_batch` from the files. A
    // single-series BD batch whose title names no range is recorded as `[1]`,
    // and the import would then refuse every file past episode 1.
    if siblings.is_empty() {
        logger::info(
            db,
            LogCategory::Library,
            &format!(
                "Auto-expand: no siblings detected in pack '{}', running parent-coverage pass",
                torrent_title
            ),
            &format!(
                "parent='{}', parent_anilist_id={}, files={}",
                parent_title,
                parent_detail.id,
                filenames.len()
            ),
        )
        .await;
    }

    // A person's pick brings every entry in the pack.
    let only_fills = !grabbed_torrents::is_picked_by_person(db, grab_id).await;
    let grabbed = matches!(when, When::Grabbed);
    // The files of siblings that are not in the library, or miss none of
    // their episodes.
    let mut unneeded: HashSet<usize> = HashSet::new();

    let siblings_considered = siblings.len();
    let mut added = 0_usize;
    let mut new_rows = Vec::new();
    let mut claimed: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut claimed_by_films: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut routes: Vec<grabbed_torrents::GrabSeriesRoute> = Vec::new();
    // Files that name a sibling under a number of the show's specials.
    let mut show_specials: std::collections::HashSet<usize> = std::collections::HashSet::new();
    // Files only their numbers give to a sibling, which it does not get.
    let mut not_placed: Vec<usize> = Vec::new();
    // The entries whose files how long they are has yet to give to them.
    let mut left_to_the_import: Vec<i64> = Vec::new();
    let routed = match when {
        When::Importing { routed, .. } if !routed.is_empty() => Some(routed),
        _ => None,
    };

    // The last number before those of the first entry only numbers tell.
    let its_end = siblings
        .iter()
        .filter(|sibling| sibling.by_number)
        .map(|sibling| sibling.episode_offset)
        .min();

    for mut sibling in siblings {
        show_specials.extend(&sibling.specials);
        // Named by specials alone, it gets nothing from the pack, so it is
        // not added either.
        if sibling.file_indices.is_empty() {
            continue;
        }
        // The names had their say when the routes were written.
        if routed.is_some_and(|routed| {
            !sibling.by_number || sibling.file_indices.iter().any(|i| routed.contains(i))
        }) {
            continue;
        }
        let primary_title = if !sibling.title_english.is_empty() {
            sibling.title_english.clone()
        } else {
            sibling.title_romaji.clone()
        };

        if only_fills {
            let needed = if grabbed {
                pack_needs::of_sibling(db, &sibling, filenames, &sibling_anchors(&sibling)).await
            } else if is_in_library(db, sibling.anilist_id, sibling.mal_id).await {
                sibling.file_indices.clone()
            } else {
                Vec::new()
            };
            let all = std::mem::replace(&mut sibling.file_indices, needed);
            let spare = all
                .into_iter()
                .filter(|i| !sibling.file_indices.contains(i));
            let spare: Vec<usize> = spare.collect();
            if !spare.is_empty() {
                logger::info(
                    db,
                    LogCategory::Library,
                    &format!(
                        "Auto-expand: {} file(s) in batch '{torrent_title}' are '{primary_title}' and are not needed",
                        spare.len(),
                    ),
                    &format!(
                        "it is not in the library or has their episodes; anilist_id={}",
                        sibling.anilist_id
                    ),
                )
                .await;
            }
            claimed.extend(&spare);
            if single_entry::one_slot(&sibling.format, sibling.episodes) {
                claimed_by_films.extend(&spare);
            }
            unneeded.extend(spare);
            if sibling.file_indices.is_empty() {
                continue;
            }
        }

        if sibling.by_number {
            let why_not = match when {
                When::Grabbed => Some("how long the files are decides it at the import".into()),
                // Its numbers count on from those files.
                When::Importing { .. } if !not_placed.is_empty() => {
                    Some("their numbers count on from files that stay there too".into())
                }
                When::Importing { source_base, .. } => {
                    not_its_length(db, &sibling, filenames, source_base, &walked.neighbors).await
                }
            };
            if let Some(why_not) = why_not {
                let count = sibling.file_indices.len();
                let detail = format!(
                    "{why_not}; anilist_id={}, matched_subtitle={:?}",
                    sibling.anilist_id, sibling.matched_subtitle
                );
                if matches!(when, When::Grabbed) {
                    left_to_the_import.push(sibling.anilist_id);
                    let message = format!(
                        "Auto-expand: {count} file(s) in batch '{torrent_title}' are numbered as '{primary_title}'"
                    );
                    logger::info(db, LogCategory::Library, &message, &detail).await;
                } else {
                    not_placed.extend(&sibling.file_indices);
                    let message = format!(
                        "Auto-expand: {count} file(s) in batch '{torrent_title}' are numbered as '{primary_title}' but stay in the download"
                    );
                    logger::warn(db, LogCategory::Library, &message, &detail).await;
                }
                claimed.extend(&sibling.file_indices);
                if single_entry::one_slot(&sibling.format, sibling.episodes) {
                    claimed_by_films.extend(&sibling.file_indices);
                }
                continue;
            }
        }

        // Found by AniList id (or its MAL-fallback row promoted), so a
        // sibling already in the library updates in place. A sibling sharing
        // the parent's MAL id stays its own series.
        let upsert_result = crate::services::library_add::upsert_series(
            db,
            series::SeriesCore {
                anilist_id: sibling.anilist_id,
                mal_id: sibling.mal_id,
                title: &primary_title,
                title_romaji: &sibling.title_romaji,
                title_english: &sibling.title_english,
                title_native: &sibling.title_native,
                cover_url: &sibling.cover_url,
                format: &sibling.format,
                status: &sibling.status,
                episodes: sibling.episodes,
                season_year: sibling.season_year,
                // Relation cards carry no end year. The refresh fills it.
                end_year: None,
            },
        )
        .await;
        let (sibling_id, created) = match upsert_result {
            Ok(pair) => pair,
            Err(e) => {
                logger::warn(
                    db,
                    LogCategory::Library,
                    &format!("auto-expand: failed to upsert sibling '{}'", primary_title),
                    &e.to_string(),
                )
                .await;
                continue;
            }
        };

        if created {
            added += 1;
            logger::info(
                db,
                LogCategory::Library,
                &format!(
                    "Auto-expand: added sibling '{}' from batch '{}'",
                    primary_title, torrent_title
                ),
                &format!(
                    "anilist_id={}, matched_subtitle={:?}, files={}",
                    sibling.anilist_id,
                    sibling.matched_subtitle,
                    sibling.file_indices.len()
                ),
            )
            .await;
            new_rows.extend(series::get_by_id(db, sibling_id).await.ok().flatten());
        }

        // The sibling's episodes, relative (offset removed), so
        // `find_imported_for_episode` finds this route for a later upgrade.
        let mut ep_nums: Vec<i32> = Vec::new();
        let sibling_anchors = sibling_anchors(&sibling);
        for &file_idx in &sibling.file_indices {
            if let Some(name) = filenames.get(file_idx)
                && let Some(span) = media::parse_file_path_for(name, &sibling_anchors)
                // A TV sibling's special has no slot, as the parent's below.
                && (!span.special || sibling_anchors.specials_are_episodes())
            {
                // Every episode a multi-episode file holds.
                for raw in span.episodes() {
                    let effective = raw - sibling.episode_offset;
                    if effective > 0 {
                        ep_nums.push(effective);
                    }
                }
            }
        }
        ep_nums.sort_unstable();
        ep_nums.dedup();

        claimed.extend(&sibling.file_indices);
        if single_entry::one_slot(&sibling.format, sibling.episodes) {
            claimed_by_films.extend(&sibling.file_indices);
        }

        routes.push(grabbed_torrents::GrabSeriesRoute {
            grab_id,
            series_id: sibling_id,
            file_indices: sibling.file_indices,
            episode_numbers: ep_nums,
            matched_subtitle: sibling.matched_subtitle,
            episode_offset: sibling.episode_offset,
        });
    }

    library_add::hydrate_beside_grab(db, &new_rows);
    // What a file is when its name leaves it open, for a pack that Ryokan
    // chose: no episode the import would take.
    let mut left_open: HashSet<usize> = HashSet::new();
    if !grabbed {
        not_placed.extend(&unneeded);
    }

    if !left_to_the_import.is_empty() {
        keep_for_the_import(db, &walked.neighbors, &left_to_the_import).await;
    }
    // A few files past those entries' last episode are numbered on from it.
    // The import would file them as extra episodes of the parent.
    let one_slot = parent_row.as_ref().is_some_and(single_entry::has_one_slot);
    if let Some(its_end) = its_end.filter(|_| !one_slot) {
        let left_over = |i: &usize| {
            let name = &filenames[*i];
            auto_search::is_media_filename(name)
                && !claimed.contains(i)
                && !named_elsewhere(*i)
                && !routed.is_some_and(|routed| routed.contains(i))
                && media::parse_file_path_for(name, &parent_anchors)
                    .is_some_and(|span| !span.special && span.first > its_end)
        };
        let left_over: Vec<usize> = (0..filenames.len()).filter(left_over).collect();
        claimed.extend(&left_over);
        if grabbed {
            left_open.extend(left_over);
        } else {
            not_placed.extend(left_over);
        }
    }
    // The rest was settled with the routes there are.
    if routed.is_some() {
        write_routes(db, &routes, parent_series_id, torrent_title, grab_ctx).await;
        if !not_placed.is_empty() {
            leave_unrouted_files(db, grab_id, torrent_title, &not_placed).await;
        }
        return added;
    }

    // A file whose name gives it to an entry nothing above could take it
    // for is no episode of the parent. The import leaves it in the download.
    let others: Vec<usize> = (0..filenames.len())
        .filter(|i| named_elsewhere(*i) && !claimed.contains(i) && !filenames[*i].is_empty())
        .collect();
    for &index in &others {
        // The import can find a place for one of a series that is there.
        let in_library = match &owners[index] {
            Some(FileOwner::Entry(entry)) => is_in_library(db, entry.id, None).await,
            _ => false,
        };
        if !in_library {
            left_open.insert(index);
        }
    }
    let left_out: Vec<&str> = others.iter().map(|&i| filenames[i].as_str()).collect();
    if !left_out.is_empty() {
        logger::warn(
            db,
            LogCategory::Library,
            &format!(
                "Auto-expand: {} file(s) in batch '{}' name another entry than '{}' and stay in the download",
                left_out.len(),
                torrent_title,
                parent_title,
            ),
            &format!("parent_id={}, files={:?}", parent_series_id, left_out),
        )
        .await;
    }

    // A TV show's special is filed in its `Specials` folder under the number
    // it has. For any other parent the import would read `S00E20` as its own
    // episode 20, so the file is left in the download.
    let left_specials = if parent_anchors.specials_are_episodes() {
        show_specials
    } else {
        std::collections::HashSet::new()
    };

    // Every other media file no sibling claimed goes to the parent, but for
    // another season's, which the import leaves as well.
    let another_seasons = files_of_other_seasons(filenames, parent_numbering, &parent_anchors);
    let elsewhere = |i: usize| named_elsewhere(i) || another_seasons.contains(&i);
    let mut parent_file_indices: Vec<usize> = (0..filenames.len())
        .filter(|i| {
            filenames
                .get(*i)
                .map(|n| auto_search::is_media_filename(n))
                .unwrap_or(false)
                && !claimed.contains(i)
                && !elsewhere(*i)
                && !left_specials.contains(i)
        })
        .collect();
    let parent_paths: Vec<String> = parent_file_indices
        .iter()
        .map(|&i| filenames[i].clone())
        .collect();
    // Which of the show's specials are the parent's is known once the
    // siblings have theirs.
    let parent_numbering = match &parent_row {
        Some(row) if parent_anchors.specials_are_episodes() && !claimed.is_empty() => {
            let release = cour_tags::Release {
                title: torrent_title,
                files: &parent_paths,
                whole_list: &[],
                listed: &[],
                claimed: &[],
                posted: None,
                is_batch: true,
                left_over: true,
            };
            let own = cour_tags::own_specials(db, row, Some(parent_detail), &release).await;
            let others = parent_numbering.tag_season.filter(|tag| tag.season != 0);
            parent_numbering.with_tag_season(own.or(others))
        }
        _ => parent_numbering,
    };

    // Write grabbed rows for parent files past `parent_episode_numbers` (a
    // BD can split a double-length episode, giving 13 files for AniList's
    // 12), so they show as downloading at once. Also collect every episode
    // present, to correct the grab's coverage below.
    //
    // The grab's list was read off the ticked files as if all were the
    // parent's. An episode only another entry's file has is not on it, and
    // what the grab wrote for it is undone: nothing of the parent's failed.
    //
    // For a film or one-episode entry a sibling's `01` is no such sign: its
    // own file seldom has the number of its one slot.
    let is_anothers = |i: &usize| elsewhere(*i) || (!one_slot && claimed.contains(i));
    let numbers_of = |anothers: bool| -> std::collections::HashSet<i32> {
        (0..filenames.len())
            .filter(|i| is_anothers(i) == anothers && !left_specials.contains(i))
            // A subtitle left beside a sibling's video holds no episode.
            .filter(|i| auto_search::is_media_filename(&filenames[*i]))
            .filter_map(|i| media::parse_file_path_for(&filenames[i], &parent_anchors))
            .flat_map(|span| {
                crate::services::grab_commit::file_slot_episodes(span, parent_numbering)
            })
            .collect()
    };
    let (theirs, here) = (numbers_of(true), numbers_of(false));
    // A title's range can run past the series' last episode on the other
    // entries' files (`01-38`, the last of them counting from 1 again). A
    // number there that none of its files has is no episode of it either.
    // With no file read the list stays: a lone unnumbered video goes by it.
    let last_episode = parent_row
        .as_ref()
        .filter(|_| !one_slot && !(here.is_empty() && claimed.is_empty()))
        .and_then(|row| row.episodes)
        .filter(|count| *count > 0);
    let past_the_end = |n: &i32| last_episode.is_some_and(|last| *n > last);
    let (not_held, parent_episode_numbers): (Vec<i32>, Vec<i32>) = parent_episode_numbers
        .iter()
        .partition(|n| !here.contains(n) && (theirs.contains(n) || past_the_end(n)));
    if !not_held.is_empty() {
        let _ = episode_tags::clear_grab_rows_for_removal(
            db,
            parent_series_id,
            torrent_title,
            Some(&not_held),
        )
        .await;
    }
    let parent_eps_covered: std::collections::HashSet<i32> =
        parent_episode_numbers.iter().copied().collect();
    let mut all_parent_eps: std::collections::BTreeSet<i32> =
        parent_eps_covered.iter().copied().collect();
    // A film's pack can hold a whole series, whose episodes the grab does
    // not cover. The import reads the files the same way, a sibling series'
    // among them.
    let single = match &parent_row {
        Some(row) => {
            let mut files = PackFile::all_of(filenames.iter().map(String::as_str));
            files.retain(|f| !claimed_by_films.contains(&f.idx));
            single_entry::read_for_series(db, row, files).await
        }
        None => None,
    }
    .unwrap_or_default();
    let mut parent_files: Vec<NamedFile<'_>> = parent_file_indices
        .iter()
        .filter(|idx| !single.others.contains(idx))
        .filter_map(|&idx| {
            let path = filenames.get(idx)?;
            let span = media::parse_file_path_for(path, &parent_anchors)?;
            Some(NamedFile { idx, path, span })
        })
        // A TV series' special goes to Specials with no slot: tagging its
        // number would mark a regular episode grabbed, and the specials
        // cleanup would then delete that row.
        .filter(|f| !f.span.special || parent_anchors.specials_are_episodes())
        .collect();
    // The import leaves a later season's files where they are, so its `13`
    // is no thirteenth episode of a first season of twelve. Except one whose
    // tag says where in the series it falls.
    if let Some(row) = &parent_row
        && first_season_only(db, row).await
    {
        let counts_on = |f: &NamedFile<'_>| {
            f.span
                .season
                .is_some_and(|season| parent_numbering.tag_counts_on(season))
        };
        let (its_own, mut others): (Vec<_>, Vec<_>) = parent_files.into_iter().partition(counts_on);
        let later = later_season_files(&others);
        others.retain(|f| !later.contains(&f.idx));
        left_open.extend(later);
        parent_files = its_own;
        parent_files.append(&mut others);
    }
    for NamedFile { idx, span, .. } in parent_files {
        let slots: Vec<i32> = match pinned_offset {
            _ if single.entry == Some(idx) => vec![1],
            Some(offset) => (span.first - offset..=span.last - offset).collect(),
            None => {
                crate::services::grab_commit::file_slot_episodes(span, parent_numbering).collect()
            }
        };
        if slots.iter().all(|&slot| slot <= 0) {
            left_open.insert(idx);
        }
        for raw_ep in slots {
            if raw_ep <= 0 {
                continue;
            }
            all_parent_eps.insert(raw_ep);
            if matches!(when, When::Importing { .. }) || parent_eps_covered.contains(&raw_ep) {
                continue;
            }
            if let Err(e) = episode_tags::record_grab(
                db,
                parent_series_id,
                raw_ep,
                &grab_ctx.classification,
                torrent_title,
                &grab_ctx.release_group,
                grab_ctx.size_bytes,
                true,
            )
            .await
            {
                logger::warn(
                    db,
                    LogCategory::Library,
                    &format!(
                        "Auto-expand: failed to backfill grab history for parent {} ep {} (AL-overflow)",
                        parent_series_id, raw_ep,
                    ),
                    &format!("{}: {}", torrent_title, e),
                )
                .await;
            }
        }
    }

    // Widen the grab's coverage to the files found, which the import's
    // `grab_claims_episode` reads, for a title that names no batch or
    // range. Only above one episode, so a single grab never becomes a batch,
    // or with a sequel's files in it, which the import only looks for in one.
    let parent_ep_vec: Vec<i32> = all_parent_eps.iter().copied().collect();
    if (parent_ep_vec.len() > 1 || !not_held.is_empty() || !left_to_the_import.is_empty())
        && let Err(e) =
            grabbed_torrents::update_episode_coverage(db, grab_id, &parent_ep_vec, true).await
    {
        logger::warn(
            db,
            LogCategory::Library,
            &format!(
                "Auto-expand: failed to update grab {} episode coverage (parent {})",
                grab_id, parent_series_id,
            ),
            &format!("{}: {}", torrent_title, e),
        )
        .await;
    }

    if only_fills && grabbed {
        let unread = (0..filenames.len()).filter(|&i| filenames[i] != whole_list[i]);
        left_open.extend(unread);
        left_open.extend(another_seasons.difference(&claimed));
        left_open.extend(&left_specials);
        if single.entry.is_some() {
            left_open.extend(&single.others);
        }
        let holds_some = match one_slot {
            true => single.entry.is_some(),
            false => !here.is_empty(),
        };
        let holds_all = one_slot || parent_episode_numbers.iter().all(|n| here.contains(n));
        if holds_some && holds_all {
            unneeded.extend(left_open);
        }
        let is_episode = |i: &usize| {
            claimed.contains(i)
                || single.entry == Some(*i)
                || media::parse_file_path_for(&whole_list[*i], &parent_anchors)
                    .is_some_and(|span| !span.special)
        };
        let episodes = (0..whole_list.len()).filter(is_episode).collect();
        let extras =
            pack_needs::extras_beside(whole_list, &parent_file_indices, &episodes, &unneeded);
        unneeded.extend(extras);
        parent_file_indices.retain(|i| !unneeded.contains(i));
        let brings_some = holds_some || !routes.is_empty() || !left_to_the_import.is_empty();
        if !unneeded.is_empty() {
            let needed = (0..whole_list.len()).filter(|i| !unneeded.contains(i));
            let needed: Vec<usize> = needed.collect();
            // Before the routes: a pass that finds these splits no more.
            let skipped = brings_some
                && grabbed_torrents::set_own_files(db, grab_id, Some(&needed))
                    .await
                    .is_ok();
            // Downloaded all the same, they are no episodes of the parent.
            if !skipped {
                not_placed.extend(&unneeded);
            }
        }
    }

    let nothing_is_the_parents = parent_file_indices.is_empty();
    // The import reads the parent's files by the series' numbering unless a
    // route says otherwise.
    if (!routes.is_empty()
        || !unneeded.is_empty()
        || pinned_offset.is_some()
        || split_at.is_some()
        || !left_specials.is_empty()
        || !not_placed.is_empty())
        && !parent_file_indices.is_empty()
    {
        if !routes.is_empty() {
            logger::warn(
                db,
                LogCategory::Library,
                &format!(
                    "Auto-expand: {} unclaimed file(s) in batch '{}' routed to parent series",
                    parent_file_indices.len(),
                    torrent_title,
                ),
                &format!(
                    "parent_id={}, siblings_added={}, unclaimed_count={}",
                    parent_series_id,
                    added,
                    parent_file_indices.len()
                ),
            )
            .await;
        }

        routes.push(grabbed_torrents::GrabSeriesRoute {
            grab_id,
            series_id: parent_series_id,
            file_indices: parent_file_indices,
            episode_numbers: parent_episode_numbers.to_vec(),
            matched_subtitle: String::new(),
            // No offset unless the files count on from earlier seasons or,
            // around a pinned film, earlier parts; a split part's always
            // do. The import reads a split part's own route with its
            // numbering, not this offset (`route_offset_for`), so a tag
            // counts as the coverage above.
            episode_offset: match (parent_numbering.reading, pinned_offset) {
                (Reading::Absolute, _) => parent_numbering.offset,
                (_, Some(offset)) => offset,
                _ => counts_on_from(&parent_paths, parent_numbering, &parent_anchors),
            },
        });
    }

    let written = write_routes(db, &routes, parent_series_id, torrent_title, grab_ctx).await;

    // With no routes written the mark would import nothing at all, and the
    // import runs this again when it finds none. That is right for a pack
    // whose files are all of series that are not in the library.
    let of_absent_series = only_fills && nothing_is_the_parents;
    if written && !not_placed.is_empty() && (!routes.is_empty() || of_absent_series) {
        leave_unrouted_files(db, grab_id, torrent_title, &not_placed).await;
    }
    if written && !left_specials.is_empty() {
        let specials: Vec<usize> = left_specials.iter().copied().collect();
        leave_unrouted_files(db, grab_id, torrent_title, &specials).await;
        logger::info(
            db,
            LogCategory::Library,
            &format!(
                "Auto-expand: leaving {} special(s) of '{}' in the download, numbered as the show's and not as '{}'",
                left_specials.len(),
                torrent_title,
                parent_title,
            ),
            &format!("grab_id={}, file_indices={:?}", grab_id, left_specials),
        )
        .await;
    }

    logger::info(
        db,
        LogCategory::Library,
        &format!(
            "Auto-expand: finished batch '{}' — {} sibling(s) added",
            torrent_title, added
        ),
        &format!(
            "parent='{}', siblings_considered={}, routes_written={}",
            parent_title,
            siblings_considered,
            routes.len()
        ),
    )
    .await;

    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::anilist::RelatedEntry;
    use crate::services::numbering::{SeasonReading, TagSeason};

    fn empty_anime_detail(id: i64, title_english: &str, episodes: Option<i32>) -> AnimeDetail {
        AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: title_english.to_string(),
            title_english: title_english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes,
            duration: Some(24),
            season: String::new(),
            season_year: Some(2014),
            end_year: Some(2014),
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

    fn related_entry(id: i64, title_english: &str, episodes: Option<i32>) -> RelatedEntry {
        RelatedEntry {
            id,
            id_mal: None,
            title_romaji: title_english.to_string(),
            title_english: title_english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes,
            relation_type: "SIDE_STORY".to_string(),
            season_year: Some(2014),
            media_type: "ANIME".to_string(),
        }
    }

    /// A relation's season is TVDB's, or 1 for one that nothing came before
    /// by its details, the cached ones when AniList did not answer. One that
    /// neither places has none.
    #[tokio::test]
    async fn a_relations_season_is_known_or_absent() {
        let db = crate::test_support::in_memory_pool().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[
            (10, 1, 2, Some(0)),
            // Every season of a long show.
            (11, 2, 1, Some(0)),
            (11, 2, 2, Some(-32)),
            // The second half of a season.
            (12, 3, 1, Some(12)),
            // Specials alone.
            (13, 4, 0, Some(0)),
        ])
        .await;
        let prequel = |id: i64, year: i32| RelatedEntry {
            relation_type: "PREQUEL".to_string(),
            season_year: Some(year),
            ..related_entry(id, "Earlier", Some(12))
        };
        let with_relations = |id: i64, relations: Vec<RelatedEntry>| AnimeDetail {
            relations,
            ..empty_anime_detail(id, "Relation", Some(12))
        };
        // Told later, set earlier.
        let first = with_relations(14, vec![prequel(20, 2016)]);
        let sequel = with_relations(15, vec![prequel(21, 2012)]);
        for detail in [&first, &sequel] {
            metadata_cache::upsert_provider(&db, detail.id, None, detail)
                .await
                .unwrap();
        }
        let mut parent = empty_anime_detail(1, "Special", Some(1));
        parent.relations = (10..=16)
            .map(|id| related_entry(id, "Relation", Some(12)))
            .collect();
        let fetched = HashMap::from([(13, with_relations(13, Vec::new()))]);

        let facts = pack_facts(&db, &parent, &fetched, "Release").await;

        let mut seasons: Vec<(i64, i32)> = facts.seasons.into_iter().collect();
        seasons.sort_unstable();
        assert_eq!(seasons, [(10, 2), (11, 1), (13, 1), (14, 1)]);
        let mut known: Vec<i64> = facts.relations.into_keys().collect();
        known.sort_unstable();
        assert_eq!(known, [13, 14, 15]);
        assert_eq!(facts.release, "Release");

        // An entry with episodes of its own is not told by any of it.
        parent.episodes = Some(12);
        let facts = pack_facts(&db, &parent, &fetched, "Release").await;
        assert!(facts.seasons.is_empty() && facts.relations.is_empty());
    }

    /// The grab-time pass never ran, so the grab has no routes. A later
    /// call adds the sibling (Egypt-hen) and writes both routes, the
    /// sibling's at offset 24 so E25 to E48 are its 1 to 24.
    #[tokio::test]
    async fn expand_from_files_rescues_grab_when_called_at_post_processing_time() {
        let db = crate::test_support::in_memory_pool().await;

        let (parent_id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id: 20899,
                mal_id: None,
                title: "JoJo's Bizarre Adventure: Stardust Crusaders",
                title_romaji: "JoJo no Kimyou na Bouken: Stardust Crusaders",
                title_english: "JoJo's Bizarre Adventure: Stardust Crusaders",
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(24),
                season_year: Some(2014),
                end_year: Some(2014),
            },
        )
        .await
        .expect("parent upsert");

        let grab_id = grabbed_torrents::record_grab(
            &db,
            "slowtrackerhash000000000000000000000000000",
            "[HorribleSubs] JoJo's Bizarre Adventure - Stardust Crusaders (1-48) [720p] (Unofficial Batch)",
            parent_id,
            &[],
            true,
        )
        .await
        .expect("record_grab")
        .expect("grab inserted");

        let routes_before = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .expect("get_series_routes");
        assert!(
            routes_before.is_empty(),
            "precondition: grab-time auto-expand failed, no routes yet"
        );

        let mut parent_detail = empty_anime_detail(
            20899,
            "JoJo's Bizarre Adventure: Stardust Crusaders",
            Some(24),
        );
        let mut sequel = related_entry(
            22663,
            "JoJo's Bizarre Adventure: Stardust Crusaders - Egypt-hen",
            Some(24),
        );
        sequel.relation_type = "SEQUEL".to_string();
        parent_detail.relations.push(sequel);

        let filenames: Vec<String> = (1..=48)
            .map(|n| format!("[Group] JoJo Stardust - {:02} [720p].mkv", n))
            .collect();

        cache_length(&db, 22663, Some(24)).await;
        let added = expand_downloaded(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &(1..=24).collect::<Vec<_>>(),
            grab_id,
            "[Group] JoJo P3 (1-48)",
            Numbering::relative(),
            1420,
        )
        .await;

        assert_eq!(added, 1, "Egypt-hen should be auto-added at retry time");

        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .expect("get_series_routes");
        assert_eq!(routes.len(), 2, "sibling + parent route written");

        let sibling_route = routes
            .iter()
            .find(|r| r.series_id != parent_id)
            .expect("sibling route present");
        assert_eq!(
            sibling_route.episode_offset, 24,
            "absolute numbering → offset = parent_cap = 24"
        );
        assert_eq!(
            sibling_route.episode_numbers,
            (1..=24).collect::<Vec<_>>(),
            "sibling eps 25..=48 map to local 1..=24"
        );

        let parent_route = routes
            .iter()
            .find(|r| r.series_id == parent_id)
            .expect("parent route present");
        assert_eq!(parent_route.file_indices, (0..=23).collect::<Vec<_>>());
        assert_eq!(parent_route.episode_offset, 0);
    }

    #[test]
    fn a_pack_counts_on_only_when_every_number_is_past_the_earlier_episodes() {
        let anchors = SeriesAnchors::new(&["Mob Psycho 100 II"]);
        let files = |numbers: &[&str]| -> Vec<String> {
            numbers
                .iter()
                .map(|n| format!("[G] Mob Psycho 100 - {n}.mkv"))
                .collect()
        };
        let either = Numbering::either(12);
        let on = |names: &[String], numbering| counts_on_from(names, numbering, &anchors);
        assert_eq!(on(&files(&["13", "14", "37"]), either), 12);
        assert_eq!(on(&files(&["13", "NCOP1", "OVA 01"]), either), 12);
        assert_eq!(on(&files(&["01", "13"]), either), 0, "its own numbers");
        assert_eq!(on(&files(&["S02E13", "14"]), either), 0, "a tag counts");
        assert_eq!(on(&files(&["NCOP1"]), either), 0, "nothing says so");
        assert_eq!(on(&files(&["13"]), Numbering::relative()), 0);
        // A split part is numbered on whatever else the pack holds.
        let split = Numbering {
            reading: Reading::Absolute,
            ..either
        };
        assert_eq!(on(&files(&["01", "13"]), split), 12);
        // A tag of the TVDB season the parent sits in counts on, a tag of
        // any other season within it.
        let placed = either.with_tag_season(Some(TagSeason {
            season: 1,
            prior: 12,
        }));
        assert_eq!(on(&files(&["S01E13", "S01E25"]), placed), 12);
        assert_eq!(on(&files(&["S01E01", "S01E25"]), placed), 12);
        assert_eq!(on(&files(&["S02E13", "S02E14"]), placed), 0);
        // Its season holds fewer episodes before it than the show does.
        let later = Numbering::either(38).with_tag_season(Some(TagSeason {
            season: 2,
            prior: 13,
        }));
        assert_eq!(on(&files(&["S02E01", "S02E25"]), later), 13);
        assert_eq!(on(&files(&["39", "50"]), later), 38);
        assert_eq!(on(&files(&["S02E14", "S02E25", "01"]), later), 13);
        // Or nothing before it counts but in its season.
        let ona = Numbering::relative().with_tag_season(later.tag_season);
        assert_eq!(on(&files(&["S02E14", "S02E25"]), ona), 13);
        assert_eq!(on(&files(&["14", "25"]), ona), 0);
        // A later season of one entry counts back, and two have no one offset.
        let several = [(2, -32), (3, -53)]
            .into_iter()
            .try_fold(Numbering::relative(), |numbering, (season, prior)| {
                numbering.with_release_season(season, SeasonReading::From(prior))
            })
            .unwrap();
        assert_eq!(on(&files(&["S02E01", "S02E21"]), several), -32);
        assert_eq!(on(&files(&["S02E21", "S03E01"]), several), 0);
        assert_eq!(on(&files(&["S01E32", "S02E01"]), several), 0);
    }

    /// The last season's pack of a show in one entry runs up to the show's
    /// end: its files are the show's, not the next entry's.
    #[tokio::test]
    async fn the_last_seasons_pack_of_one_entry_stays_with_it() {
        use crate::services::cour_tags::fixtures::{HUNTER_2011, make_one_entry_show};
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let show = crate::test_support::seed_series(&db, HUNTER_2011, "Show Title").await;
        make_one_entry_show(&db, show, HUNTER_2011, "Show Title", Some(148)).await;
        crate::test_support::seed_series(&db, 900001, "Show Title Next").await;
        let mut detail = empty_anime_detail(HUNTER_2011, "Show Title", Some(148));
        let mut sequel = related_entry(900001, "Show Title Next", Some(12));
        sequel.relation_type = "SEQUEL".to_string();
        detail.relations.push(sequel);
        crate::models::local_metadata::replace_relations_for_provider(&db, HUNTER_2011, &detail)
            .await
            .unwrap();
        let title = "[Group] Show Title S03 (1080p)";
        let grab_id = grabbed_torrents::record_grab(&db, "laterpack", title, show, &[], true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = (1..=12)
            .map(|n| format!("[Group] Show Title - S03E{n:02} (1080p).mkv"))
            .collect();

        expand_from_files_at_import(
            &db,
            &files,
            &files,
            &detail,
            show,
            &[],
            grab_id,
            title,
            title,
            &AutoExpandGrabContext {
                classification: ClassificationResult::unknown(),
                release_group: String::new(),
                size_bytes: 0,
            },
            Numbering::relative(),
            "",
            &HashSet::new(),
        )
        .await;

        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        assert!(routes.is_empty(), "{routes:?}");
        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, (137..=148).collect::<Vec<_>>());
    }

    /// One file ticked of a later season's pack: the grab covers the
    /// episode it is in the whole of it, and not its own number too.
    #[tokio::test]
    async fn one_file_of_a_later_seasons_pack_is_read_as_the_packs() {
        use crate::services::cour_tags::fixtures::{HUNTER_2011, make_one_entry_show};
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let show = crate::test_support::seed_series(&db, HUNTER_2011, "Show Title").await;
        make_one_entry_show(&db, show, HUNTER_2011, "Show Title", Some(148)).await;
        let title = "[Group] Show Title (1080p)";
        let grab_id = grabbed_torrents::record_grab(&db, "onefile", title, show, &[121], true)
            .await
            .unwrap()
            .unwrap();
        let whole_list: Vec<String> = (1..=78)
            .map(|n| format!("[Group] Show Title - S02E{n:02} (1080p).mkv"))
            .collect();
        let names = whole_list.iter().map(String::as_str);
        let ticked = crate::services::grab_commit::selected_file_names(names, &[62]);

        expand_from_picked_files(
            &db,
            &ticked,
            &whole_list,
            &empty_anime_detail(HUNTER_2011, "Show Title", Some(148)),
            show,
            &[121],
            grab_id,
            title,
            &AutoExpandGrabContext {
                classification: ClassificationResult::unknown(),
                release_group: String::new(),
                size_bytes: 0,
            },
            Numbering::relative(),
        )
        .await;

        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, [121]);
    }

    /// A later cour's own pack tagged the TVDB way (13 episodes after
    /// twelve in one TVDB season, `S01E13` to `S01E25`): nothing in it is
    /// past the cour's end, so no file goes to the next season, and the
    /// grab covers the cour's 13 episodes.
    #[tokio::test]
    async fn a_tvdb_tagged_pack_of_a_later_cour_stays_with_it() {
        let db = crate::test_support::in_memory_pool().await;
        let cour = crate::test_support::seed_series(&db, 142838, "Show Title Part 2").await;
        let next = crate::test_support::seed_series(&db, 158927, "Show Title Season 2").await;
        sqlx::query(
            "UPDATE series SET format = 'TV', episodes = 13, cumulative_prior_episodes = 12, \
             cumulative_offset_source = 'rule', cumulative_offset_season = 1 WHERE id = ?",
        )
        .bind(cour)
        .execute(&db)
        .await
        .unwrap();
        let mut detail = empty_anime_detail(142838, "Show Title Part 2", Some(13));
        let mut sequel = related_entry(158927, "Show Title Season 2", Some(12));
        sequel.relation_type = "SEQUEL".to_string();
        detail.relations.push(sequel);
        let title = "[Group] Show Title Part 2 (BD 1080p) (Batch)";
        let grab_id = grabbed_torrents::record_grab(&db, "courpack", title, cour, &[], true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = (13..=25)
            .map(|n| format!("[Group] Show Title - S01E{n:02} (BD 1080p).mkv"))
            .collect();

        let added = expand_from_files_at_import(
            &db,
            &files,
            &files,
            &detail,
            cour,
            &[],
            grab_id,
            title,
            title,
            &AutoExpandGrabContext {
                classification: ClassificationResult::unknown(),
                release_group: String::new(),
                size_bytes: 0,
            },
            Numbering::either(12).with_tag_season(Some(TagSeason {
                season: 1,
                prior: 12,
            })),
            "",
            &HashSet::new(),
        )
        .await;

        assert_eq!(added, 0);
        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        assert!(
            routes.iter().all(|r| r.series_id != next),
            "the cour's files were routed to the next season: {routes:?}"
        );
        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, (1..=13).collect::<Vec<_>>());
    }

    /// The second cour's own pack under the season's name, with TVDB's
    /// season 17 and with a rip's season 1 (`S01E14` to `S01E26`): it stays
    /// with the cour. The first, whose subtitle that name is, isn't added
    /// for it, nor the third.
    #[tokio::test]
    async fn a_later_cours_pack_under_the_seasons_name_stays_with_it() {
        use crate::services::cour_tags::fixtures::{
            SEPARATION, detail, make_series, seed_franchise,
        };
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let cour = crate::test_support::seed_series(&db, 1, "Show Title").await;
        make_series(&db, cour, SEPARATION).await;
        seed_franchise(&db).await;
        let title = "[Group] BLEACH Thousand-Year Blood War - The Separation (BD 1080p)";
        let row = series::get_by_id(&db, cour).await.unwrap().unwrap();
        let numbering = row.numbering();
        for (hash, season) in [("tvdbpack", 17), ("rippack", 1)] {
            let grab_id = grabbed_torrents::record_grab(&db, hash, title, cour, &[], true)
                .await
                .unwrap()
                .unwrap();
            let files: Vec<String> = (14..=26)
                .map(|n| {
                    format!(
                        "[Group] BLEACH Thousand-Year Blood War - S{season:02}E{n:02} (BD 1080p).mkv"
                    )
                })
                .collect();

            let added = expand_from_files_at_import(
                &db,
                &files,
                &files,
                &detail(SEPARATION),
                cour,
                &[],
                grab_id,
                title,
                title,
                &AutoExpandGrabContext {
                    classification: ClassificationResult::unknown(),
                    release_group: String::new(),
                    size_bytes: 0,
                },
                numbering,
                "",
                &HashSet::new(),
            )
            .await;

            assert_eq!(added, 0, "season {season}");
            let routes = grabbed_torrents::get_series_routes(&db, grab_id)
                .await
                .unwrap();
            assert!(
                routes.iter().all(|route| route.series_id == cour),
                "season {season}: {routes:?}"
            );
            let grab = grabbed_torrents::get_by_id(&db, grab_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                grab.episode_numbers,
                (1..=13).collect::<Vec<_>>(),
                "season {season}"
            );
        }
    }

    /// The whole way for a II + III pack numbered through: the routes
    /// put `13` to `25` on the second season as its 1 to 13, and `26` to
    /// `37` on the third, which is in the library, as its 1 to 12.
    #[tokio::test]
    async fn a_numbered_through_pack_is_split_between_its_two_seasons() {
        let db = crate::test_support::in_memory_pool().await;
        let second = crate::test_support::seed_series(&db, 101338, "Mob Psycho 100 II").await;
        let third = crate::test_support::seed_series(&db, 140439, "Mob Psycho 100 III").await;
        sqlx::query(
            "UPDATE series SET format = 'TV', episodes = 13, cumulative_prior_episodes = 12 \
             WHERE id = ?",
        )
        .bind(second)
        .execute(&db)
        .await
        .unwrap();
        let mut detail = empty_anime_detail(101338, "Mob Psycho 100 II", Some(13));
        let mut sequel = related_entry(140439, "Mob Psycho 100 III", Some(12));
        sequel.relation_type = "SEQUEL".to_string();
        detail.relations.push(sequel);
        let title = "[Group] Mob Psycho 100 II + III [1080p]";
        let grab_id = grabbed_torrents::record_grab(&db, "mobpack", title, second, &[], true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = (13..=37)
            .map(|n| format!("[Group] Mob Psycho 100 - {n} [1080p].mkv"))
            .collect();

        cache_length(&db, 140439, Some(24)).await;
        let numbering = Numbering::either(12);
        let added = expand_downloaded(
            &db,
            &files,
            &detail,
            second,
            &[],
            grab_id,
            title,
            numbering,
            1420,
        )
        .await;

        assert_eq!(added, 0, "the third season was there already");
        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        let of = |series: i64| routes.iter().find(|r| r.series_id == series).unwrap();
        assert_eq!(of(second).file_indices, (0..=12).collect::<Vec<_>>());
        assert_eq!(of(second).episode_offset, 12);
        assert_eq!(of(third).file_indices, (13..=24).collect::<Vec<_>>());
        assert_eq!(of(third).episode_offset, 25);
        assert_eq!(of(third).episode_numbers, (1..=12).collect::<Vec<_>>());
        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, (1..=13).collect::<Vec<_>>());
    }

    /// The next cour's subtitles are no more the first's episodes than its
    /// videos are.
    #[tokio::test]
    async fn a_next_cours_subtitles_hold_no_episode_of_the_first() {
        let db = crate::test_support::in_memory_pool().await;
        let first = crate::test_support::seed_series(&db, 990_001, "Quiet Harbor").await;
        crate::test_support::seed_series(&db, 990_002, "Quiet Harbor Cour 2").await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12 WHERE id = ?")
            .bind(first)
            .execute(&db)
            .await
            .unwrap();
        let mut detail = empty_anime_detail(990_001, "Quiet Harbor", Some(12));
        let mut sequel = related_entry(990_002, "Quiet Harbor Cour 2", Some(12));
        sequel.relation_type = "SEQUEL".to_string();
        detail.relations.push(sequel);
        let title = "[Group] Quiet Harbor (01-24) [1080p]";
        let ticked: Vec<i32> = (12..=24).collect();
        let grab_id = grabbed_torrents::record_grab(&db, "harborpack", title, first, &ticked, true)
            .await
            .unwrap()
            .unwrap();
        let ctx = unknown_ctx();
        for n in &ticked {
            episode_tags::record_grab(&db, first, *n, &ctx.classification, title, "", 0, true)
                .await
                .unwrap();
        }
        let whole_list: Vec<String> = (1..=24)
            .flat_map(|n| {
                ["mkv", "ass"].map(|ext| format!("[Group] Quiet Harbor - {n:02} [1080p].{ext}"))
            })
            .collect();
        let mut files = whole_list.clone();
        files[..22].fill(String::new());

        expand_from_picked_files(
            &db,
            &files,
            &whole_list,
            &detail,
            first,
            &ticked,
            grab_id,
            title,
            &ctx,
            Numbering::default(),
        )
        .await;

        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, [12]);
        let tags = episode_tags::get_for_series(&db, first).await.unwrap();
        let tagged: Vec<i32> = tags.into_keys().collect();
        assert_eq!(tagged, [12]);
    }

    /// A title's numbers past the series' last episode are its own when a file
    /// has them (a bundled OVA). One of its real episodes that no file has
    /// stays on the list, for the import to say it was missing.
    #[tokio::test]
    async fn a_number_past_the_last_episode_needs_a_file() {
        let numbered = |numbers: &[i32]| -> Vec<String> {
            numbers
                .iter()
                .map(|n| format!("[Group] Quiet Harbor - {n:02} [1080p].mkv"))
                .collect()
        };
        let most: Vec<i32> = (1..=11).chain([13]).collect();
        let unnumbered = vec!["[Group] Quiet Harbor [1080p].mkv".to_string()];
        for (episodes, range, files, expected) in [
            (Some(12), 1..=26, numbered(&most), 1..=13),
            // How many episodes there are is not known.
            (None, 1..=26, numbered(&most), 1..=26),
            // The import gives a lone unnumbered video the grab's episode.
            (Some(12), 13..=13, unnumbered, 13..=13),
        ] {
            let case = format!("{episodes:?}, {range:?}, {} file(s)", files.len());
            let db = crate::test_support::in_memory_pool().await;
            let id = crate::test_support::seed_series(&db, 990_011, "Quiet Harbor").await;
            sqlx::query("UPDATE series SET format = 'TV', episodes = ? WHERE id = ?")
                .bind(episodes)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
            let detail = empty_anime_detail(990_011, "Quiet Harbor", episodes);
            let title = format!(
                "[Group] Quiet Harbor ({:02}-{:02}) [1080p]",
                range.start(),
                range.end()
            );
            let listed: Vec<i32> = range.collect();
            let grab_id = grabbed_torrents::record_grab(&db, "harbor", &title, id, &listed, true)
                .await
                .unwrap()
                .unwrap();
            let ctx = unknown_ctx();
            for n in &listed {
                episode_tags::record_grab(&db, id, *n, &ctx.classification, &title, "", 0, true)
                    .await
                    .unwrap();
            }

            expand_from_files(&db, &files, &detail, id, &listed, grab_id, &title, &ctx).await;

            let expected: Vec<i32> = expected.collect();
            let grab = grabbed_torrents::get_by_id(&db, grab_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(grab.episode_numbers, expected, "{case}");
            let tags = episode_tags::get_for_series(&db, id).await.unwrap();
            let mut tagged: Vec<i32> = tags.into_keys().collect();
            tagged.sort_unstable();
            assert_eq!(tagged, expected, "{case}");
        }
    }

    /// TVDB has the 40-episode first series in two seasons. Its `S02E01` is
    /// its episode 21, and files of both seasons have no one offset.
    #[tokio::test]
    async fn a_season_tag_places_a_long_series_files_among_its_own_episodes() {
        let db = crate::test_support::in_memory_pool().await;
        let next = crate::test_support::seed_series(&db, 9202, "Show Next").await;
        let long = crate::test_support::seed_series(&db, 9201, "Show").await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12 WHERE id = ?")
            .bind(next)
            .execute(&db)
            .await
            .unwrap();
        crate::services::anibridge::seed_tvdb_placements_for_tests(&[
            (9201, 7, 1, Some(0)),
            (9201, 7, 2, Some(-20)),
            (9202, 7, 3, Some(0)),
        ])
        .await;
        let mut detail = empty_anime_detail(9202, "Show Next", Some(12));
        let mut prequel = related_entry(9201, "Show", Some(40));
        prequel.relation_type = "PREQUEL".to_string();
        detail.relations.push(prequel);
        crate::models::local_metadata::replace_relations_for_provider(&db, 9202, &detail)
            .await
            .unwrap();
        let tagged =
            |season: i32| (1..=20).map(move |n| format!("[Group] Show - S{season:02}E{n:02}.mkv"));
        let own: Vec<String> = (1..=12)
            .map(|n| format!("[Group] Show Next - {n:02}.mkv"))
            .collect();
        let both: Vec<String> = tagged(1).chain(tagged(2)).collect();
        for (hash, others, expected) in [
            ("longone", tagged(2).collect(), Some(-20)),
            ("longboth", both, None),
        ] {
            let title = "[Group] Show Next + Show [BD 1080p]";
            let grab_id = grabbed_torrents::record_grab(&db, hash, title, next, &[], true)
                .await
                .unwrap()
                .unwrap();
            let files: Vec<String> = own.iter().cloned().chain(others).collect();
            expand_from_files_at_import(
                &db,
                &files,
                &files,
                &detail,
                next,
                &[],
                grab_id,
                title,
                title,
                &unknown_ctx(),
                Numbering::default(),
                "",
                &HashSet::new(),
            )
            .await;
            let routes = grabbed_torrents::get_series_routes(&db, grab_id)
                .await
                .unwrap();
            let route = routes.iter().find(|r| r.series_id == long);
            assert_eq!(route.map(|r| r.episode_offset), expected, "{routes:?}");
            if let Some(route) = route {
                assert_eq!(route.episode_numbers, (21..=40).collect::<Vec<_>>());
            }
        }
    }

    /// A complete pack for a first season of 12: the second season's `S2 -
    /// 13` is no thirteenth episode of the first, which the import never
    /// files and the page would show as downloading.
    #[tokio::test]
    async fn a_later_seasons_files_are_not_the_first_seasons_episodes() {
        let db = crate::test_support::in_memory_pool().await;
        let first = crate::test_support::seed_series(&db, 21507, "Mob Psycho 100").await;
        sqlx::query(
            "UPDATE series SET format = 'TV', episodes = 12, cumulative_offset_known = 1 \
             WHERE id = ?",
        )
        .bind(first)
        .execute(&db)
        .await
        .unwrap();
        let mut detail = empty_anime_detail(21507, "Mob Psycho 100", Some(12));
        for (id, name, episodes) in [
            (101338, "Mob Psycho 100 II", 13),
            (140439, "Mob Psycho 100 III", 12),
        ] {
            let mut sequel = related_entry(id, name, Some(episodes));
            sequel.relation_type = "SEQUEL".to_string();
            detail.relations.push(sequel);
        }
        let title = "[ShafinKun] Mob Psycho 100 Complete [S01-S03 + OVA] [720p Dual Audio CC]";
        let grab_id = grabbed_torrents::record_grab(&db, "mobcomplete", title, first, &[1], true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = (1..=12)
            .map(|n| format!("[ShafinKun] Mob Psycho 100 - {n:02} 720p BD Dual Audio HEVC.mkv"))
            .chain((1..=13).map(|n| {
                format!("[ShafinKun] Mob Psycho 100 S2 - {n:02} 720p Dual Audio x265.mkv")
            }))
            .chain(
                (1..=12)
                    .map(|n| format!("[ShafinKun] Mob Psycho 100 III - {n} 720p Dual Audio.mkv")),
            )
            .collect();

        let added = expand_from_files(
            &db,
            &files,
            &detail,
            first,
            &[1],
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;

        // The other seasons' files are theirs by name.
        assert_eq!(added, 2);
        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, (1..=12).collect::<Vec<_>>());
        let rows: Vec<i32> = sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags WHERE series_id = ? ORDER BY 1",
        )
        .bind(first)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(rows, (2..=12).collect::<Vec<_>>());
    }

    /// The details of a season a pack added are asked for until they come,
    /// after a restart too.
    #[tokio::test]
    async fn the_seasons_a_pack_adds_have_their_metadata_on_order() {
        let db = crate::test_support::in_memory_pool().await;
        let first = crate::test_support::seed_series(&db, 21507, "Mob Psycho 100").await;
        let mut detail = empty_anime_detail(21507, "Mob Psycho 100", Some(12));
        let mut sequel = related_entry(101338, "Mob Psycho 100 II", Some(13));
        sequel.relation_type = "SEQUEL".to_string();
        detail.relations.push(sequel);
        let title = "[ShafinKun] Mob Psycho 100 Complete [S01-S03 + OVA] [720p Dual Audio CC]";
        let grab_id = grabbed_torrents::record_grab(&db, "moborder", title, first, &[], true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = (1..=12)
            .map(|n| format!("[ShafinKun] Mob Psycho 100 - {n:02} 720p BD Dual Audio HEVC.mkv"))
            .chain((1..=13).map(|n| {
                format!("[ShafinKun] Mob Psycho 100 S2 - {n:02} 720p Dual Audio x265.mkv")
            }))
            .collect();
        let added = expand_from_files(
            &db,
            &files,
            &detail,
            first,
            &[],
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;
        assert_eq!(added, 1);

        let mut pending = Vec::new();
        for _ in 0..200 {
            pending = series::with_hydration_pending(&db).await.unwrap();
            if !pending.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let pending: Vec<_> = pending
            .iter()
            .map(|(row, how)| (row.anilist_id, *how))
            .collect();
        assert_eq!(pending, [(101338, series::Hydration::BesideGrab)]);
    }

    /// The whole show grabbed for its second part, as one run: nothing in it
    /// is past the part's last episode, so no later series is added for the
    /// files after its 26th.
    #[tokio::test]
    async fn a_pack_of_every_part_of_the_show_adds_no_later_series() {
        use crate::test_support::{STONE_OCEAN_2, count_series, in_memory_pool, seed_sequel};
        let db = in_memory_pool().await;
        let part_two = seed_sequel(&db, &STONE_OCEAN_2).await;
        let mut detail =
            empty_anime_detail(STONE_OCEAN_2.anilist_id, STONE_OCEAN_2.english, Some(26));
        detail.title_romaji = STONE_OCEAN_2.romaji.to_string();
        for (id, title, episodes, relation) in [
            (
                STONE_OCEAN_2.prequel_id,
                STONE_OCEAN_2.prequel_english,
                12,
                "PREQUEL",
            ),
            (
                190327,
                "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
                1,
                "SEQUEL",
            ),
            (
                210482,
                "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE",
                11,
                "SEQUEL",
            ),
        ] {
            let mut related = related_entry(id, title, Some(episodes));
            related.relation_type = relation.to_string();
            detail.relations.push(related);
        }
        let title = "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 1+2+3) [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub] [Batch]";
        let grab_id = grabbed_torrents::record_grab(&db, "stoneall", title, part_two, &[], true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = (1..=38)
            .map(|n| format!("JoJo's Bizarre Adventure Part 6 - Stone Ocean - {n:02}.mkv"))
            .collect();

        let added = expand_from_files(
            &db,
            &files,
            &detail,
            part_two,
            &[],
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;

        assert_eq!(added, 0);
        assert_eq!(told_by_number(&db).await, 0);
        assert_eq!(count_series(&db).await, 1);
        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        assert!(routes.iter().all(|r| r.series_id == part_two), "{routes:?}");
        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, (1..=26).collect::<Vec<_>>());
    }

    /// A pack grabbed for a season's second part that ends with the first:
    /// season 1's `S01E01` to `S01E12` are not the part's twelve episodes,
    /// so the grab is for none of them.
    #[tokio::test]
    async fn a_pack_without_the_parts_own_files_covers_none_of_its_episodes() {
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        cour_tags::fixtures::make_rezero_part_2(&db, id).await;
        let detail = metadata_cache::get_by_series_id(&db, id)
            .await
            .unwrap()
            .unwrap()
            .detail;
        let title = "[Group] Re Zero S1+S2 [BD][1080p]";
        let episodes: Vec<i32> = (1..=12).collect();
        let grab_id = grabbed_torrents::record_grab(&db, "nopart", title, id, &episodes, true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = [(1, 25), (2, 13)]
            .into_iter()
            .flat_map(|(season, last)| {
                (1..=last).map(move |n| format!("Season {season}/ReZERO - S{season:02}E{n:02}.mkv"))
            })
            .collect();
        expand_from_files(
            &db,
            &files,
            &detail,
            id,
            &episodes,
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;
        let recorded: String =
            sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
                .bind(grab_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(recorded, "[]");
    }

    /// A season's pack numbered through both its parts, grabbed for the
    /// second. The 24 files start right past the second part's twelve, as
    /// many as the next season has, and none of them is its episode.
    #[tokio::test]
    async fn a_pack_of_a_seasons_two_parts_adds_no_later_season() {
        use crate::test_support::{Sequel, count_series, in_memory_pool, seed_sequel};
        const SECOND_PART: Sequel = Sequel {
            anilist_id: 9303,
            romaji: "Show Title Season 2 Part 2",
            english: "Show Title Season 2 Part 2",
            episodes: 12,
            prequel_id: 9302,
            prequel_romaji: "Show Title Season 2",
            prequel_english: "Show Title Season 2",
            prequel_episodes: 24,
        };
        let db = in_memory_pool().await;
        let second_part = seed_sequel(&db, &SECOND_PART).await;
        let mut detail = empty_anime_detail(SECOND_PART.anilist_id, SECOND_PART.english, Some(12));
        for (id, title, episodes, relation) in [
            (9302, "Show Title Season 2", 12, "PREQUEL"),
            (9304, "Show Title Season 3", 24, "SEQUEL"),
        ] {
            let mut related = related_entry(id, title, Some(episodes));
            related.relation_type = relation.to_string();
            detail.relations.push(related);
        }
        let title = "[Group] Show Title S2 [BD 1080p]";
        let grab_id = grabbed_torrents::record_grab(&db, "twoparts", title, second_part, &[], true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = (13..=36)
            .map(|n| format!("[Group] Show Title - {n} [BD 1080p].mkv"))
            .collect();

        let added = expand_from_files(
            &db,
            &files,
            &detail,
            second_part,
            &[],
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;

        assert_eq!(added, 0);
        assert_eq!(told_by_number(&db).await, 0);
        assert_eq!(count_series(&db).await, 1);
        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        assert!(
            routes.iter().all(|r| r.series_id == second_part),
            "{routes:?}"
        );
        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, (1..=12).collect::<Vec<_>>());
    }

    /// Two one-film parts of a trilogy in the library, the second with the
    /// offset a relations rule gives it, and a sequel relation to the
    /// third. Returns (second, third, the second's detail).
    async fn seed_film_parts(db: &SqlitePool) -> (i64, i64, AnimeDetail) {
        let second = crate::test_support::seed_series(db, 9002, "Show Title Part 2: Second").await;
        let third = crate::test_support::seed_series(db, 9003, "Show Title Part 3: Third").await;
        for (id, offset) in [(second, 1), (third, 2)] {
            sqlx::query(
                "UPDATE series SET format = 'MOVIE', episodes = 1, \
                 cumulative_prior_episodes = ?, cumulative_offset_source = 'rule' WHERE id = ?",
            )
            .bind(offset)
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        }
        let mut detail = empty_anime_detail(9002, "Show Title Part 2: Second", Some(1));
        detail.format = "MOVIE".to_string();
        let mut sequel = related_entry(9003, "Show Title Part 3: Third", Some(1));
        sequel.relation_type = "SEQUEL".to_string();
        sequel.format = "MOVIE".to_string();
        detail.relations.push(sequel);
        (second, third, detail)
    }

    fn film_pack() -> Vec<String> {
        ["First", "Second", "Third"]
            .iter()
            .enumerate()
            .map(|(i, name)| format!("[G] Show Title - S09E{:02} - {name}.mkv", i + 1))
            .collect()
    }

    fn unknown_ctx() -> AutoExpandGrabContext {
        AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: String::new(),
            size_bytes: 0,
        }
    }

    /// What the caches hold of `id`, whose episodes are of `minutes`.
    async fn cache_length(db: &SqlitePool, id: i64, minutes: Option<i32>) {
        let mut detail = empty_anime_detail(id, "Show Title", Some(12));
        detail.duration = minutes;
        metadata_cache::upsert_provider(db, id, None, &detail)
            .await
            .unwrap();
    }

    /// How many entries the log names whose files only the numbers tell.
    async fn told_by_number(db: &SqlitePool) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM logs WHERE message LIKE 'Auto-expand: % are numbered as %'",
        )
        .fetch_one(db)
        .await
        .unwrap()
    }

    /// What the import makes of a pack all of whose files are downloaded and
    /// play `seconds`.
    #[allow(clippy::too_many_arguments)]
    async fn expand_downloaded(
        db: &SqlitePool,
        files: &[String],
        detail: &AnimeDetail,
        parent: i64,
        claimed: &[i32],
        grab_id: i64,
        title: &str,
        numbering: Numbering,
        seconds: u32,
    ) -> usize {
        let base = tempfile::TempDir::new().unwrap();
        for file in files {
            std::fs::write(base.path().join(file), file).unwrap();
        }
        let tools = tempfile::TempDir::new().unwrap();
        let ffprobe = crate::services::source_ffprobe::program_saying(tools.path(), seconds);
        let routes = grabbed_torrents::get_series_routes(db, grab_id)
            .await
            .unwrap();
        let routed = routes.into_iter().flat_map(|r| r.file_indices).collect();
        let source_base = base.path().to_str().unwrap();
        let ctx = unknown_ctx();
        let expansion = expand_from_files_at_import(
            db,
            files,
            files,
            detail,
            parent,
            claimed,
            grab_id,
            title,
            title,
            &ctx,
            numbering,
            source_base,
            &routed,
        );
        crate::services::source_ffprobe::with_test_program(&ffprobe, expansion).await
    }

    /// A pack of a film and two seasons is read by the film's own rule when
    /// it was grabbed for the film: the seasons are not added by it. Grabbed
    /// for the first season, the second's files are the second's.
    #[tokio::test]
    async fn a_films_pack_gives_its_seasons_to_nobody() {
        let db = crate::test_support::in_memory_pool().await;
        let film = crate::test_support::seed_series(&db, 9101, "Show Title Zero").await;
        let first = crate::test_support::seed_series(&db, 9102, "Show Title").await;
        for (id, format, episodes) in [(film, "MOVIE", 1), (first, "TV", 12)] {
            sqlx::query("UPDATE series SET format = ?, episodes = ? WHERE id = ?")
                .bind(format)
                .bind(episodes)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
        let of = |relation: &str, mut entry: RelatedEntry| {
            entry.relation_type = relation.to_string();
            entry
        };
        let second = || related_entry(9103, "Show Title Season 2", Some(12));
        let mut of_film = empty_anime_detail(9101, "Show Title Zero", Some(1));
        of_film.format = "MOVIE".to_string();
        let season = related_entry(9102, "Show Title", Some(12));
        of_film.relations = vec![of("SEQUEL", season), of("SEQUEL", second())];
        let mut of_first = empty_anime_detail(9102, "Show Title", Some(12));
        of_first.relations = vec![of("SEQUEL", second())];

        let mut files = vec!["[Group] Show Title Zero.mkv".to_string()];
        files.extend((1..=12).map(|n| format!("[Group] Show Title - {n:02}.mkv")));
        files.extend((1..=12).map(|n| format!("[Group] Show Title Season 2 - {n:02}.mkv")));
        let row = |id| {
            let db = &db;
            async move { series::get_by_id(db, id).await.unwrap() }
        };

        let owners =
            files_of_other_entries(&db, row(film).await.as_ref(), &of_film, &files, "").await;
        let owners = owners.files;
        assert!(owners.iter().all(Option::is_none), "{owners:?}");
        let owners =
            files_of_other_entries(&db, row(first).await.as_ref(), &of_first, &files, "").await;
        let owners = owners.files;
        assert!(owners[..13].iter().all(Option::is_none), "{owners:?}");
        assert!(
            owners[13..]
                .iter()
                .all(|o| matches!(o, Some(FileOwner::Entry(e)) if e.id == 9103)),
            "{owners:?}"
        );
    }

    /// `[HorribleSubs] My Hero Academia (01-63)`, taken for the third season
    /// while the first one's name is an alternate title of it.
    #[tokio::test]
    async fn the_shows_name_as_an_alternate_title_leaves_each_season_its_files() {
        let db = crate::test_support::in_memory_pool().await;
        let show = [
            (21459, "Boku no Hero Academia", "My Hero Academia", 13, 2016),
            (
                21856,
                "Boku no Hero Academia 2",
                "My Hero Academia Season 2",
                25,
                2017,
            ),
            (
                100166,
                "Boku no Hero Academia 3",
                "My Hero Academia Season 3",
                25,
                2018,
            ),
        ];
        let details = show.map(|(id, romaji, english, episodes, year)| {
            let mut detail = empty_anime_detail(id, english, Some(episodes));
            detail.title_romaji = romaji.to_string();
            detail.season_year = Some(year);
            detail.end_year = Some(year);
            detail
        });
        for (n, detail) in details.iter().enumerate() {
            let mut detail = detail.clone();
            for (other, relation) in [(n.checked_sub(1), "PREQUEL"), (Some(n + 1), "SEQUEL")] {
                let Some(other) = other.and_then(|n| details.get(n)) else {
                    continue;
                };
                let mut entry = related_entry(other.id, &other.title_english, other.episodes);
                entry.title_romaji = other.title_romaji.clone();
                entry.relation_type = relation.to_string();
                entry.season_year = other.season_year;
                detail.relations.push(entry);
            }
            crate::models::local_metadata::replace_relations_for_provider(&db, detail.id, &detail)
                .await
                .unwrap();
            metadata_cache::upsert_provider(&db, detail.id, None, &detail)
                .await
                .unwrap();
        }
        let id = crate::test_support::seed_series(&db, 100166, "Boku no Hero Academia 3").await;
        let release = "[HorribleSubs] My Hero Academia (01-63) [1080p] (Batch)";
        let files: Vec<String> = (1..=63)
            .map(|n| format!("[HorribleSubs] My Hero Academia - {n:02} [1080p].mkv"))
            .collect();
        let detail = metadata_cache::get_by_provider_id(&db, 100166).await;
        let detail = detail.unwrap().unwrap().detail;
        for alternate in ["", "My Hero Academia", "Boku no Hero Academia\nHeroaca 3"] {
            sqlx::query(
                "UPDATE series SET alternate_titles = ?, episodes = 25,
                    cumulative_prior_episodes = 38, cumulative_offset_source = 'walk'
                 WHERE id = ?",
            )
            .bind(alternate)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
            let row = series::get_by_id(&db, id).await.unwrap();
            let owners = files_of_other_entries(&db, row.as_ref(), &detail, &files, release).await;
            let owners: Vec<Option<i64>> = owners
                .files
                .into_iter()
                .map(|owner| match owner? {
                    FileOwner::Entry(entry) => Some(entry.id),
                    FileOwner::Unclear => Some(0),
                })
                .collect();
            let season = |id, episodes| std::iter::repeat_n(id, episodes);
            let want: Vec<Option<i64>> = season(Some(21459), 13)
                .chain(season(Some(21856), 25))
                .chain(season(None, 25))
                .collect();
            assert_eq!(owners, want, "{alternate:?}");
        }
    }

    /// A pack of three films numbered 1 to 3, narrowed for Part 2 to its
    /// `S09E02`: the import's retry sees that one file. It is Part 2's
    /// episode 1, never Part 3's, whose film it would replace.
    #[tokio::test]
    async fn a_narrowed_part_film_stays_with_its_part() {
        let db = crate::test_support::in_memory_pool().await;
        let (second, third, detail) = seed_film_parts(&db).await;
        let title = "[G] Show Title Films (BD 1080p)";
        let grab_id = grabbed_torrents::record_grab(&db, "filmpack", title, second, &[1], true)
            .await
            .unwrap()
            .unwrap();
        let pack = film_pack();
        let files = vec![String::new(), pack[1].clone(), String::new()];

        expand_from_files_at_import(
            &db,
            &files,
            &pack,
            &detail,
            second,
            &[1],
            grab_id,
            title,
            title,
            &unknown_ctx(),
            Numbering::either(1),
            "",
            &HashSet::new(),
        )
        .await;

        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        assert!(
            routes.iter().all(|r| r.series_id != third),
            "Part 2's film was routed to Part 3"
        );
        let own = routes.iter().find(|r| r.series_id == second).unwrap();
        assert_eq!(own.file_indices, vec![1]);
        assert_eq!(own.episode_offset, 1, "S09E02 is its episode 1");
        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(grab.episode_numbers, vec![1]);
    }

    /// The whole pack, grabbed for Part 2: its own film stays with it, the
    /// third film is Part 3's, and the first, an earlier part's, reads as
    /// no episode of Part 2.
    #[tokio::test]
    async fn a_whole_film_pack_files_each_part_by_its_number() {
        let db = crate::test_support::in_memory_pool().await;
        let (second, third, detail) = seed_film_parts(&db).await;
        let title = "[G] Show Title Films (BD 1080p)";
        let grab_id =
            grabbed_torrents::record_grab(&db, "wholefilmpack", title, second, &[1], true)
                .await
                .unwrap()
                .unwrap();

        let pack = film_pack();
        expand_from_files(
            &db,
            &pack,
            &detail,
            second,
            &[1],
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;
        assert_eq!(told_by_number(&db).await, 1);
        cache_length(&db, 9003, Some(90)).await;
        let numbering = Numbering::either(1);
        expand_downloaded(
            &db,
            &pack,
            &detail,
            second,
            &[1],
            grab_id,
            title,
            numbering,
            5200,
        )
        .await;

        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        let of = |series: i64| routes.iter().find(|r| r.series_id == series).unwrap();
        assert_eq!(of(third).file_indices, vec![2]);
        assert_eq!(of(third).episode_offset, 2);
        assert_eq!(of(third).episode_numbers, vec![1]);
        assert_eq!(of(second).file_indices, vec![0, 1]);
        assert_eq!(of(second).episode_offset, 1);
        let tags = episode_tags::get_for_series(&db, second).await.unwrap();
        assert!(!tags.contains_key(&2), "no episode 2 of a film is grabbed");
    }

    /// The films numbered with no season tag (`Show Title 02`): the same
    /// split as the tagged pack.
    #[tokio::test]
    async fn a_film_pack_numbered_without_a_tag_files_each_part_by_its_number() {
        let db = crate::test_support::in_memory_pool().await;
        let (second, third, detail) = seed_film_parts(&db).await;
        let title = "[G] Show Title [BD 1080p]";
        let grab_id =
            grabbed_torrents::record_grab(&db, "plainfilmpack", title, second, &[1], true)
                .await
                .unwrap()
                .unwrap();
        let files: Vec<String> = (1..=3)
            .map(|n| format!("[G] Show Title {n:02} [BD 1080p] [ABCD123{n}].mkv"))
            .collect();

        expand_from_files(
            &db,
            &files,
            &detail,
            second,
            &[1],
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;
        cache_length(&db, 9003, Some(90)).await;
        let numbering = Numbering::either(1);
        expand_downloaded(
            &db,
            &files,
            &detail,
            second,
            &[1],
            grab_id,
            title,
            numbering,
            5200,
        )
        .await;

        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        let of = |series: i64| routes.iter().find(|r| r.series_id == series).unwrap();
        assert_eq!(of(third).file_indices, vec![2]);
        assert_eq!(of(third).episode_offset, 2);
        assert_eq!(of(second).file_indices, vec![0, 1]);
        assert_eq!(of(second).episode_offset, 1);
    }

    fn numbered(range: std::ops::RangeInclusive<i32>) -> Vec<String> {
        range
            .map(|n| format!("[Group] Show Title - {n:02} [1080p].mkv"))
            .collect()
    }

    /// Season 1 of twelve episodes in the library, and its grab. Its sequel and
    /// that one's, both of twelve too, are not.
    async fn numbered_through_grab() -> (SqlitePool, i64, i64, AnimeDetail) {
        let db = crate::test_support::in_memory_pool().await;
        let first = crate::test_support::seed_series(&db, 9201, "Show Title").await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12")
            .execute(&db)
            .await
            .unwrap();
        let sequel_of = |parent: AnimeDetail, id: i64, title: &str| {
            let mut sequel = related_entry(id, title, Some(12));
            sequel.relation_type = "SEQUEL".to_string();
            AnimeDetail {
                relations: vec![sequel],
                ..parent
            }
        };
        let detail = empty_anime_detail(9201, "Show Title", Some(12));
        let detail = sequel_of(detail, 9202, "Show Title Season 2");
        let mut second = empty_anime_detail(9202, "Show Title Season 2", Some(12));
        second.duration = Some(24);
        let second = sequel_of(second, 9203, "Show Title Season 3");
        metadata_cache::upsert_provider(&db, 9202, None, &second)
            .await
            .unwrap();
        cache_length(&db, 9203, Some(24)).await;
        let episodes: Vec<i32> = (1..=12).collect();
        let title = "[Group] Show Title (01-36) [1080p]";
        let grab = grabbed_torrents::record_grab(&db, "numbered", title, first, &episodes, true)
            .await
            .unwrap()
            .unwrap();
        (db, first, grab, detail)
    }

    /// The routes as (AniList id, files, offset), the first season's too.
    async fn routed(db: &SqlitePool, grab: i64) -> Vec<(i64, Vec<usize>, i32)> {
        let mut out = Vec::new();
        for route in grabbed_torrents::get_series_routes(db, grab).await.unwrap() {
            let row = series::get_by_id(db, route.series_id).await.unwrap();
            let id = row.unwrap().anilist_id;
            out.push((id, route.file_indices, route.episode_offset));
        }
        out.sort();
        out
    }

    #[test]
    fn a_file_is_about_as_long_as_the_episodes_it_can_be() {
        for (minutes, seconds, is_as_long) in [
            (24, 1420.0, true),
            (24, 1790.0, true),
            (24, 600.0, false),
            (24, 2900.0, false),
            (4, 1420.0, false),
            (4, 330.0, true),
        ] {
            assert_eq!(
                is_about_as_long(seconds, minutes),
                is_as_long,
                "{minutes} {seconds}"
            );
        }
    }

    /// Files that only their numbers give to a sequel are given to nobody at
    /// the grab, which keeps what the import needs to know of the sequels.
    #[tokio::test]
    async fn a_sequel_told_by_number_is_left_to_the_import() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let files = numbered(1..=36);
        let title = "[Group] Show Title (01-36) [1080p]";
        let episodes: Vec<i32> = (1..=12).collect();
        let (db, first, grab, detail) = numbered_through_grab().await;
        sqlx::query("DELETE FROM provider_metadata_cache")
            .execute(&db)
            .await
            .unwrap();
        let entry = |id: i64, title: &str| {
            serde_json::json!({
                "id": id, "type": "ANIME", "title": {"romaji": title, "english": title},
                "format": "TV", "status": "FINISHED", "episodes": 12, "duration": 24,
            })
        };
        let third = entry(9203, "Show Title Season 3");
        let mut second = entry(9202, "Show Title Season 2");
        second["relations"] =
            serde_json::json!({"edges": [{"relationType": "SEQUEL", "node": third}]});
        let server = MockServer::start().await;
        let known = serde_json::json!({ "data": { "Page": { "media": [second, third] } } });
        Mock::given(matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(known))
            .mount(&server)
            .await;
        let _anilist = crate::services::anilist::api_for_test(server.uri());

        let ctx = unknown_ctx();
        let added =
            expand_from_files(&db, &files, &detail, first, &episodes, grab, title, &ctx).await;

        assert_eq!(added, 0);
        assert_eq!(told_by_number(&db).await, 2);
        assert_eq!(routed(&db, grab).await, []);
        assert!(!grabbed_torrents::imports_routed_files_only(&db, grab).await);
        for sequel in [9202, 9203] {
            let kept = metadata_cache::get_by_provider_id(&db, sequel).await;
            assert_eq!(kept.unwrap().unwrap().detail.duration, Some(24));
        }
    }

    /// At the import a sequel gets the files its numbers give it when they are
    /// about as long as its episodes. The sequel after it counts on from those
    /// files, so it gets none without them.
    #[tokio::test]
    async fn a_sequel_told_by_number_has_to_be_as_long() {
        let files = numbered(1..=36);
        let title = "[Group] Show Title (01-36) [1080p]";
        let episodes: Vec<i32> = (1..=12).collect();
        // AniList's minutes for the two sequels, the files' seconds, and how
        // many of the sequels get theirs.
        for (second, third, seconds, theirs) in [
            (24, 24, 1420, 2),
            (24, 5, 1420, 1),
            (5, 24, 1420, 0),
            (24, 24, 0, 0),
        ] {
            let case = format!("{second} {third} {seconds}");
            let (db, first, grab, detail) = numbered_through_grab().await;
            for (sequel, minutes) in [(9202, second), (9203, third)] {
                sqlx::query(
                    "UPDATE provider_metadata_cache \
                     SET detail_json = json_set(detail_json, '$.duration', ?) WHERE provider_id = ?",
                )
                .bind(minutes)
                .bind(sequel)
                .execute(&db)
                .await
                .unwrap();
            }

            let relative = Numbering::relative();
            let added = expand_downloaded(
                &db, &files, &detail, first, &episodes, grab, title, relative, seconds,
            )
            .await;

            let mut expected = vec![
                (9201, (0..12).collect::<Vec<_>>(), 0),
                (9202, (12..24).collect(), 12),
                (9203, (24..36).collect(), 24),
            ];
            expected.truncate(1 + theirs);
            assert_eq!(routed(&db, grab).await, expected, "{case}");
            assert_eq!(added, theirs, "{case}");
            assert_eq!(
                grabbed_torrents::imports_routed_files_only(&db, grab).await,
                theirs < 2,
                "{case}: a file nobody gets is not the first season's"
            );
        }
    }

    /// Two files past the last sequel's end are numbered on from it. They are no
    /// extra episodes of the first season, and stay in the download.
    #[tokio::test]
    async fn files_past_a_sequels_end_are_not_the_first_seasons() {
        let files = numbered(1..=38);
        let title = "[Group] Show Title (01-38) [1080p]";
        let episodes: Vec<i32> = (1..=12).collect();
        let (db, first, grab, detail) = numbered_through_grab().await;
        let ctx = unknown_ctx();
        expand_from_files(&db, &files, &detail, first, &episodes, grab, title, &ctx).await;
        let tags = episode_tags::get_for_series(&db, first).await.unwrap();
        assert!(tags.is_empty(), "no 37th episode of it is downloading");

        let relative = Numbering::relative();
        expand_downloaded(
            &db, &files, &detail, first, &episodes, grab, title, relative, 1420,
        )
        .await;

        let routes = routed(&db, grab).await;
        assert_eq!(routes.len(), 3, "{routes:?}");
        assert_eq!(routes[0].1, (0..12).collect::<Vec<_>>());
        assert!(grabbed_torrents::imports_routed_files_only(&db, grab).await);
        let row = grabbed_torrents::get_by_id(&db, grab).await.unwrap();
        assert_eq!(row.unwrap().episode_numbers, episodes);
    }

    /// AniList has no length for the sequel: its numbers decide. When AniList
    /// can't be asked, nothing is taken for its episodes.
    #[tokio::test]
    async fn a_sequel_of_unknown_length_goes_by_its_numbers() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let files = numbered(1..=24);
        let title = "[Group] Show Title (01-24) [1080p]";
        let episodes: Vec<i32> = (1..=12).collect();
        let server = MockServer::start().await;
        let nothing = serde_json::json!({ "data": { "Page": { "media": [] } } });
        Mock::given(matchers::any())
            .respond_with(ResponseTemplate::new(200).set_body_json(nothing))
            .mount(&server)
            .await;
        for (answers, is_its) in [(true, true), (false, false)] {
            let (db, first, grab, detail) = numbered_through_grab().await;
            cache_length(&db, 9202, None).await;
            let _anilist = answers.then(|| crate::services::anilist::api_for_test(server.uri()));
            let relative = Numbering::relative();
            expand_downloaded(
                &db, &files, &detail, first, &episodes, grab, title, relative, 600,
            )
            .await;
            let ids: Vec<i64> = routed(&db, grab).await.into_iter().map(|r| r.0).collect();
            let expected: &[i64] = if is_its { &[9201, 9202] } else { &[9201] };
            assert_eq!(ids, expected, "AniList answers: {answers}");
        }
    }

    /// With the names' routes written at the grab, the import settles only what
    /// the numbers tell, and touches nothing else.
    #[tokio::test]
    async fn the_import_settles_only_the_files_no_route_takes() {
        let files = numbered(1..=24);
        let title = "[Group] Show Title (01-24) [1080p]";
        let episodes: Vec<i32> = (1..=12).collect();
        for (seconds, is_its) in [(1420, true), (300, false)] {
            let (db, first, grab, detail) = numbered_through_grab().await;
            let own = grabbed_torrents::GrabSeriesRoute {
                grab_id: grab,
                series_id: first,
                file_indices: (0..12).collect(),
                episode_numbers: episodes.clone(),
                matched_subtitle: "as it was".to_string(),
                episode_offset: 0,
            };
            grabbed_torrents::record_grab_series_routes(&db, &[own])
                .await
                .unwrap();
            let relative = Numbering::relative();
            expand_downloaded(
                &db, &files, &detail, first, &episodes, grab, title, relative, seconds,
            )
            .await;

            let routes = grabbed_torrents::get_series_routes(&db, grab)
                .await
                .unwrap();
            let own = routes.iter().find(|r| r.series_id == first).unwrap();
            assert_eq!(own.matched_subtitle, "as it was");
            let second = routes.iter().find(|r| r.series_id != first);
            let second = second.map(|r| r.file_indices.clone());
            assert_eq!(second, is_its.then(|| (12..24).collect()));
            assert_eq!(
                grabbed_torrents::imports_routed_files_only(&db, grab).await,
                !is_its
            );
        }
    }

    /// AniList lists Owarimonogatari 2nd Season (99423) as a sequel of
    /// Tsukimonogatari and not of Owarimonogatari (21262). A side story's
    /// sequel continues the side story.
    #[test]
    fn a_continuation_can_be_the_sequel_of_the_season_beside() {
        let with = |id: i64, relations: &[(i64, &str)]| {
            let mut detail = empty_anime_detail(id, "Show Title", Some(12));
            for (id, relation) in relations {
                let mut entry = related_entry(*id, "Show Title", Some(12));
                entry.relation_type = relation.to_string();
                detail.relations.push(entry);
            }
            detail
        };
        let parent = with(21262, &[(1, "PREQUEL"), (2, "SEQUEL"), (3, "SIDE_STORY")]);
        let neighbors = HashMap::from([
            (1, with(1, &[(21262, "SEQUEL"), (99423, "SEQUEL")])),
            (2, with(2, &[(5, "SEQUEL"), (6, "SPIN_OFF")])),
            (3, with(3, &[(7, "SEQUEL")])),
        ]);
        let continuations = continuations_of(&parent, &neighbors);
        assert_eq!(continuations, HashSet::from([2, 5, 99423]));
    }

    /// Names that fit a range of numbers make it more than the numbers' word.
    #[test]
    fn a_range_whose_files_are_named_is_told_by_name() {
        for (named, by_number) in [(vec![12, 13], false), (vec![], true)] {
            let mut sequel =
                auto_search::SiblingMatch::of(&related_entry(9202, "Show Title II", Some(12)));
            sequel.file_indices = vec![12, 13];
            sequel.by_number = true;
            let mut siblings = vec![sequel];
            let entries = named
                .first()
                .map(|_| NamedEntry {
                    id: 9202,
                    files: named.clone(),
                    sibling: None,
                    two_offsets: false,
                })
                .into_iter()
                .collect();
            prefer_names(&mut siblings, entries, &vec![None; 14]);
            assert_eq!(siblings[0].file_indices, [12, 13]);
            assert_eq!(siblings[0].by_number, by_number);
        }
    }

    /// The films as TVDB's specials (`S00E02`, `S00E19`, `S00E20`): no file
    /// is the part's number as an episode, so nothing is routed by number.
    #[tokio::test]
    async fn a_film_pack_numbered_as_specials_routes_nothing_by_number() {
        let db = crate::test_support::in_memory_pool().await;
        let (second, third, detail) = seed_film_parts(&db).await;
        let title = "Show.Title.2009.S00.1080p.BluRay";
        let grab_id =
            grabbed_torrents::record_grab(&db, "specialsfilmpack", title, second, &[1], true)
                .await
                .unwrap()
                .unwrap();
        let files: Vec<String> = [(2, "I.First"), (19, "II.Second"), (20, "III.Third")]
            .iter()
            .map(|(n, name)| {
                format!("Show.Title.2009.S00E{n:02}.Show.Title.{name}.1080p.BluRay.mkv")
            })
            .collect();

        expand_from_files(
            &db,
            &files,
            &detail,
            second,
            &[1],
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;

        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        assert!(
            routes
                .iter()
                .all(|r| r.series_id != third || r.file_indices == vec![2]),
            "another part's film was routed to Part 3: {:?}",
            routes
                .iter()
                .map(|r| (r.series_id, r.file_indices.clone()))
                .collect::<Vec<_>>()
        );
    }

    /// A TV sibling's own special goes to its `Specials` folder: its number
    /// marks no episode of the sibling as downloading, nor as covered.
    #[tokio::test]
    async fn a_siblings_special_covers_no_episode_of_it() {
        let db = crate::test_support::in_memory_pool().await;
        let parent = crate::test_support::seed_series(&db, 100, "Show Title").await;
        let sibling = crate::test_support::seed_series(&db, 201, "Show Title: Lost Harbor").await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12")
            .execute(&db)
            .await
            .unwrap();
        let mut detail = empty_anime_detail(100, "Show Title", Some(12));
        detail.relations = vec![related_entry(201, "Show Title: Lost Harbor", Some(12))];
        let title = "[Group] Show Title + Lost Harbor [BD 1080p]";
        let grab_id = grabbed_torrents::record_grab(&db, "tvspecial", title, parent, &[1], true)
            .await
            .unwrap()
            .unwrap();
        let files = [
            "[Group] Show Title - 01.mkv",
            "[Group] Show Title - Lost Harbor - 01.mkv",
            "[Group] Show Title - S00E05 - Lost Harbor.mkv",
        ]
        .map(String::from);

        expand_from_files(
            &db,
            &files,
            &detail,
            parent,
            &[1],
            grab_id,
            title,
            &unknown_ctx(),
        )
        .await;

        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        let route = routes.iter().find(|r| r.series_id == sibling).unwrap();
        assert_eq!(route.file_indices, [1, 2]);
        assert_eq!(route.episode_numbers, [1]);
        let grabbed: Vec<i32> = sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags WHERE series_id = ?",
        )
        .bind(sibling)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(grabbed, [1]);
    }

    /// Season 2's special ticked alone in a pack grabbed for season 1, whose
    /// other names say whose it is. It is season 2's, no episode of either.
    #[tokio::test]
    async fn a_special_ticked_alone_goes_to_the_season_it_is_named_as() {
        let db = crate::test_support::in_memory_pool().await;
        let first = crate::test_support::seed_series(&db, 9102, "Show Title").await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12")
            .execute(&db)
            .await
            .unwrap();
        let mut detail = empty_anime_detail(9102, "Show Title", Some(12));
        let mut second = related_entry(9103, "Show Title Season 2", Some(12));
        second.relation_type = "SEQUEL".to_string();
        let mut own_entry = related_entry(9104, "Show Title Season 2: Lost Harbor", Some(1));
        own_entry.format = "OVA".to_string();
        detail.relations = vec![second, own_entry];
        let mut pack: Vec<String> = (1..=12)
            .map(|n| format!("[Group] Show Title [{n:02}].mkv"))
            .chain((1..=12).map(|n| format!("[Group] Show Title S2 [{n:02}].mkv")))
            .collect();
        pack.push("[Group] Show Title S2 [SP01].mkv".to_string());
        pack.push("[Group] Show Title S2 - OVA 1 - Lost Harbor.mkv".to_string());

        for (hash, special, owner) in [("sp", 24, 9103), ("ova", 25, 9104)] {
            let title = "[Group] Show Title [S1-S2 Fin]";
            let grab_id = grabbed_torrents::record_grab(&db, hash, title, first, &[], true)
                .await
                .unwrap()
                .unwrap();
            let mut ticked = vec![String::new(); pack.len()];
            ticked[special].clone_from(&pack[special]);

            let added = expand_from_picked_files(
                &db,
                &ticked,
                &pack,
                &detail,
                first,
                &[],
                grab_id,
                title,
                &unknown_ctx(),
                Numbering::default(),
            )
            .await;

            assert_eq!(added, 1, "{hash}");
            let routes = grabbed_torrents::get_series_routes(&db, grab_id)
                .await
                .unwrap();
            let [route] = routes.as_slice() else {
                panic!("{hash}: {routes:?}");
            };
            let row = series::get_by_anilist_id(&db, owner)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(route.series_id, row.id, "{hash}");
            assert_eq!(route.file_indices, [special], "{hash}");
        }
        // The OVA is an entry of its own with one episode. The special is none.
        let tagged: Vec<(i64, i32)> = sqlx::query_as(
            "SELECT s.anilist_id, t.episode_number FROM episode_quality_tags t \
             JOIN series s ON s.id = t.series_id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(tagged, [(9104, 1)]);
    }

    /// A parent file past `parent_episode_numbers` (the BD's E13 of
    /// AniList's 12) gets a grabbed row at once.
    #[tokio::test]
    async fn expand_writes_grab_tag_for_parent_al_overflow_episodes() {
        let db = crate::test_support::in_memory_pool().await;

        let (parent_id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id: 21262,
                mal_id: None,
                title: "Owarimonogatari",
                title_romaji: "Owarimonogatari",
                title_english: "Owarimonogatari",
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(12),
                season_year: Some(2015),
                end_year: Some(2015),
            },
        )
        .await
        .expect("parent upsert");

        let grab_id = grabbed_torrents::record_grab(
            &db,
            "owarialoverflowbackfill00000000000000000000",
            "[Group] Monogatari - S07 [BD 1080p HEVC Opus]",
            parent_id,
            &[],
            true,
        )
        .await
        .expect("record_grab")
        .expect("grab inserted");

        let mut parent_detail = empty_anime_detail(21262, "Owarimonogatari", Some(12));
        parent_detail.relations.push(related_entry(
            21745,
            "Owarimonogatari Second Season",
            Some(7),
        ));

        // 13 parent files and 7 sibling files; the caller passes 1..=12.
        let mut filenames: Vec<String> = Vec::new();
        for n in 1..=13 {
            filenames.push(format!(
                "[Group] Monogatari - S07E{:02} - Owarimonogatari (BD 1080p).mkv",
                n
            ));
        }
        for n in 14..=20 {
            filenames.push(format!(
                "[Group] Monogatari - S07E{:02} - Owarimonogatari Second Season (Ge) (BD 1080p).mkv",
                n
            ));
        }
        let parent_episode_numbers: Vec<i32> = (1..=12).collect();

        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: String::new(),
            size_bytes: 0,
        };

        expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &parent_episode_numbers,
            grab_id,
            "[Group] Monogatari - S07 [BD 1080p HEVC Opus]",
            &ctx,
        )
        .await;

        let tags = episode_tags::get_for_series(&db, parent_id)
            .await
            .expect("get_for_series");
        assert!(
            tags.contains_key(&13),
            "auto-expand must backfill a grab tag for AL-overflow ep 13 so the UI renders it during the download; got tags for {:?}",
            tags.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            tags.get(&13).unwrap().state,
            "grabbed",
            "ep 13 tag should start in 'grabbed' state (post-processing will flip to 'completed')"
        );
    }

    /// A BD batch whose title names no range or batch marker is recorded as
    /// `[1]`, not a batch. Its twelve files widen the grab to 1..=12 and
    /// make it a batch, or the import refuses every file past episode 1.
    /// Its special is no episode 13.
    #[tokio::test]
    async fn expand_corrects_grab_row_when_title_misses_batch_indicators() {
        let db = crate::test_support::in_memory_pool().await;

        let (parent_id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id: 99041,
                mal_id: None,
                title: "Land of the Lustrous",
                title_romaji: "Houseki no Kuni",
                title_english: "Land of the Lustrous",
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(12),
                season_year: Some(2017),
                end_year: Some(2017),
            },
        )
        .await
        .expect("parent upsert");

        let torrent_title =
            "[Group] Land of the Lustrous [Dual-Audio][BDRip 1080p Hi10 FLAC] | Houseki no Kuni";
        let grab_id = grabbed_torrents::record_grab(
            &db,
            "9a73f66894222116fd1f306331bfa3c8c4834af0",
            torrent_title,
            parent_id,
            &[1],
            false,
        )
        .await
        .expect("record_grab")
        .expect("grab inserted");

        let parent_detail = empty_anime_detail(99041, "Land of the Lustrous", Some(12));
        let mut filenames: Vec<String> = (1..=12)
            .map(|n| {
                format!(
                    "[Group] Land of the Lustrous - {:02} (BD 1080p Hi10 FLAC).mkv",
                    n
                )
            })
            .collect();
        filenames.push("[Group] Land of the Lustrous - S00E13 (BD 1080p Hi10 FLAC).mkv".into());
        let parent_episode_numbers: Vec<i32> = vec![1];

        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: String::new(),
            size_bytes: 0,
        };

        expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &parent_episode_numbers,
            grab_id,
            torrent_title,
            &ctx,
        )
        .await;

        let row: (String, i64) =
            sqlx::query_as("SELECT episode_numbers, is_batch FROM grabbed_torrents WHERE id = ?")
                .bind(grab_id)
                .fetch_one(&db)
                .await
                .expect("fetch grab row");
        let eps: Vec<i32> =
            serde_json::from_str(&row.0).expect("episode_numbers parses as JSON array");
        assert_eq!(
            eps,
            (1..=12).collect::<Vec<i32>>(),
            "grab row should be corrected to cover the 12 discovered episodes"
        );
        assert_eq!(row.1, 1, "grab row should be flipped to is_batch=true");
    }

    #[tokio::test]
    async fn expand_from_files_ignores_files_the_client_was_told_to_skip() {
        // A file-picker pick of one file: skipped files arrive as empty
        // names (index-aligned with the client's list) and must neither
        // widen the grab nor show as downloading.
        let db = crate::test_support::in_memory_pool().await;
        let (parent_id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id: 130003,
                mal_id: None,
                title: "BOCCHI THE ROCK!",
                title_romaji: "BOCCHI THE ROCK!",
                title_english: "Bocchi the Rock!",
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(12),
                season_year: Some(2022),
                end_year: None,
            },
        )
        .await
        .unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let title = "[Group] Bocchi the Rock! (Season 1) [BD 1080p] (Batch)";
        let grab_id = grabbed_torrents::record_grab(&db, hash, title, parent_id, &[2], true)
            .await
            .unwrap()
            .unwrap();
        let parent_detail = empty_anime_detail(130003, "BOCCHI THE ROCK!", Some(12));
        let filenames: Vec<String> = (1..=12)
            .map(|n| {
                if n == 2 {
                    format!(
                        "[Group] Bocchi the Rock! (Season 01)/[Group] Bocchi the Rock! - {n:02}.mkv"
                    )
                } else {
                    String::new()
                }
            })
            .collect();
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: "Group".to_string(),
            size_bytes: 0,
        };

        let added = expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &[2],
            grab_id,
            title,
            &ctx,
        )
        .await;

        assert_eq!(added, 0);
        let row = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.episode_numbers,
            vec![2],
            "skipped files do not widen the grab"
        );
        let tagged: Vec<i32> = sqlx::query_scalar(
            "SELECT episode_number FROM episode_grab_history WHERE series_id = ? ORDER BY episode_number",
        )
        .bind(parent_id)
        .fetch_all(&db)
        .await
        .unwrap();
        assert!(
            tagged.iter().all(|ep| *ep == 2),
            "no downloading tag for a skipped episode: {tagged:?}"
        );
    }

    /// The import's retry adds what the files hold to the grab's own list
    /// and writes no `grabbed` row for the grab's series.
    #[tokio::test]
    async fn the_import_time_retry_adds_only_what_the_files_hold() {
        let db = crate::test_support::in_memory_pool().await;
        let (parent_id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id: 154587,
                mal_id: None,
                title: "Sousou no Frieren",
                title_romaji: "Sousou no Frieren",
                title_english: "Frieren: Beyond Journey's End",
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(28),
                season_year: Some(2023),
                end_year: Some(2024),
            },
        )
        .await
        .unwrap();
        let title = "[Group] Sousou no Frieren (07-08) [BD 1080p]";
        let grab_id = grabbed_torrents::record_grab(
            &db,
            "89abcdef0123456789abcdef0123456789abcdef",
            title,
            parent_id,
            &[7, 8],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        let parent_detail = empty_anime_detail(154587, "Sousou no Frieren", Some(28));
        let filenames: Vec<String> = [7, 8, 9]
            .iter()
            .map(|n| format!("[Group] Sousou no Frieren - S01E{n:02}.mkv"))
            .collect();
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: String::new(),
            size_bytes: 0,
        };

        expand_from_files_at_import(
            &db,
            &filenames,
            &filenames,
            &parent_detail,
            parent_id,
            &[7, 8],
            grab_id,
            title,
            title,
            &ctx,
            Numbering::relative(),
            "",
            &HashSet::new(),
        )
        .await;

        let row = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.episode_numbers, vec![7, 8, 9]);
        let tagged: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
                .bind(parent_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(tagged, 0, "the import writes the rows of what it lands");
    }

    #[tokio::test]
    async fn expand_from_files_honors_a_verdict_the_sweep_already_stamped() {
        // The sweep condemned and removed the grab before the grab-time
        // waiter got the file list. A stamped misgrab is final, even for
        // files that would verify on their own.
        let db = crate::test_support::in_memory_pool().await;
        let (parent_id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id: 21521,
                mal_id: None,
                title: "Kowaremono: Risa THE ANIMATION",
                title_romaji: "Kowaremono: Risa THE ANIMATION",
                title_english: "",
                title_native: "",
                cover_url: "",
                format: "OVA",
                status: "FINISHED",
                episodes: Some(1),
                season_year: Some(2016),
                end_year: None,
            },
        )
        .await
        .unwrap();
        let hash = "fedcbafedcbafedcbafedcbafedcbafedcbafedc";
        let grab_id = grabbed_torrents::record_grab(
            &db,
            hash,
            "[Group] Kowaremono Risa The Animation 01-02",
            parent_id,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        grabbed_torrents::stamp_verification(&db, grab_id, "misgrab", "{}")
            .await
            .unwrap();
        grabbed_torrents::mark_failed_by_hash_with_reason(&db, hash, "misgrab")
            .await
            .unwrap();
        grabbed_torrents::set_misgrab_action(&db, grab_id, "removed")
            .await
            .unwrap();
        let parent_detail = empty_anime_detail(21521, "Kowaremono: Risa THE ANIMATION", Some(1));
        // Files that name the series: a fresh verdict would say verified.
        let filenames: Vec<String> = vec![
            "[Group] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01.mkv"
                .to_string(),
            "[Group] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 02.mkv"
                .to_string(),
        ];
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: "Group".to_string(),
            size_bytes: 0,
        };

        let added = expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &[1],
            grab_id,
            "[Group] Kowaremono Risa The Animation 01-02",
            &ctx,
        )
        .await;

        assert_eq!(added, 0);
        let row = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.verification.as_deref(),
            Some("misgrab"),
            "stamp untouched"
        );
        assert_eq!(row.state, "failed", "the blocklist entry survives");
        assert_eq!(row.episode_numbers, vec![1], "coverage not widened");
        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        assert!(routes.is_empty(), "no routes: {routes:?}");
        let history: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_grab_history WHERE series_id = ?")
                .bind(parent_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(history, 0, "no grabbed rows for a removed download");
        let logged: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logs WHERE message LIKE 'Auto-expand: skipping%'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(logged, 1);

        // A stamped verified grab is not judged again either.
        let ok_id = grabbed_torrents::record_grab(
            &db,
            "0123456789012345678901234567890123456789",
            "[Group] Kowaremono Risa The Animation 01-02 v2",
            parent_id,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        grabbed_torrents::stamp_verification(&db, ok_id, "whitelisted", "{}")
            .await
            .unwrap();
        let _ = expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &[1],
            ok_id,
            "[Group] Kowaremono Risa The Animation 01-02 v2",
            &ctx,
        )
        .await;
        let verdict_logs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logs WHERE message LIKE 'Grab verified as%' OR message LIKE 'Misgrab detected%'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(verdict_logs, 0, "stamped rows are never re-judged");
    }

    #[tokio::test]
    async fn expand_from_files_writes_nothing_for_a_misgrab() {
        // A misgrab returns before any write; otherwise the unclaimed-files
        // fallback routes every wrong file to the parent.
        let db = crate::test_support::in_memory_pool().await;
        let (parent_id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id: 21521,
                mal_id: None,
                title: "Kowaremono: Risa THE ANIMATION",
                title_romaji: "Kowaremono: Risa THE ANIMATION",
                title_english: "",
                title_native: "",
                cover_url: "",
                format: "OVA",
                status: "FINISHED",
                episodes: Some(1),
                season_year: Some(2016),
                end_year: None,
            },
        )
        .await
        .unwrap();
        let grab_id = grabbed_torrents::record_grab(
            &db,
            "1234567890abcdef1234567890abcdef12345678",
            "[GroupA] Grisaia Phantom Trigger The Animation",
            parent_id,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        let parent_detail = empty_anime_detail(21521, "Kowaremono: Risa THE ANIMATION", Some(1));
        let filenames: Vec<String> = vec![
            "[GroupA] Grisaia Phantom Trigger The Animation - 01 (BD 1920p x.264-10Bit Flac) [2E112DAF].mkv".to_string(),
            "[GroupA] Grisaia Phantom Trigger The Animation - 02 (BD 1920p x.264-10Bit Flac) [02964F5A].mkv".to_string(),
        ];
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: "GroupA".to_string(),
            size_bytes: 0,
        };

        let added = expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &[1],
            grab_id,
            "[GroupA] Grisaia Phantom Trigger The Animation",
            &ctx,
        )
        .await;

        assert_eq!(added, 0);
        assert_eq!(
            grabbed_torrents::get_verification(&db, grab_id)
                .await
                .as_deref(),
            Some("misgrab")
        );
        let routes = grabbed_torrents::get_series_routes(&db, grab_id)
            .await
            .unwrap();
        assert!(routes.is_empty(), "no routes for a misgrab: {routes:?}");
        let row = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.episode_numbers,
            vec![1],
            "coverage must not be rewritten"
        );
        assert!(!row.is_batch);
        let history: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM episode_grab_history WHERE series_id = ? AND episode_number = 2",
        )
        .bind(parent_id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(history, 0, "no AL-overflow backfill for a misgrab");

        // The right release is verified and proceeds.
        let good_id = grabbed_torrents::record_grab(
            &db,
            "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
            "[GroupB] Kowaremono Risa The Animation 01-02",
            parent_id,
            &[1],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        let good_files = vec![
            "[GroupB] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01.mkv"
                .to_string(),
            "[GroupB] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 02.mkv"
                .to_string(),
        ];
        let _ = expand_from_files(
            &db,
            &good_files,
            &parent_detail,
            parent_id,
            &[1],
            good_id,
            "[GroupB] Kowaremono Risa The Animation 01-02",
            &ctx,
        )
        .await;
        assert_eq!(
            grabbed_torrents::get_verification(&db, good_id)
                .await
                .as_deref(),
            Some("verified")
        );
    }
    #[tokio::test]
    async fn the_verdict_knows_the_series_alternate_titles() {
        // A pack named by the series' alternate title verifies here as a
        // single file does on the import path.
        let db = crate::test_support::in_memory_pool().await;
        let (parent_id, _) = series::upsert(
            &db,
            series::SeriesCore {
                anilist_id: 163134,
                mal_id: None,
                title: "Seitokai ni mo Ana wa Aru!",
                title_romaji: "Seitokai ni mo Ana wa Aru!",
                title_english: "",
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(12),
                season_year: Some(2026),
                end_year: None,
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE series SET alternate_titles = 'Nama Anaru' WHERE id = ?")
            .bind(parent_id)
            .execute(&db)
            .await
            .unwrap();
        let title = "[BH13] Nama Anaru (01-02)";
        let grab_id = grabbed_torrents::record_grab(
            &db,
            "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
            title,
            parent_id,
            &[1, 2],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        let parent_detail = empty_anime_detail(163134, "Seitokai ni mo Ana wa Aru!", Some(12));
        let filenames: Vec<String> = vec![
            "[BH13] Nama Anaru (01-02)/[BH13] Nama Anaru - 01 [1080p].mkv".to_string(),
            "[BH13] Nama Anaru (01-02)/[BH13] Nama Anaru - 02 [1080p].mkv".to_string(),
        ];
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: "BH13".to_string(),
            size_bytes: 0,
        };

        expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &[1, 2],
            grab_id,
            title,
            &ctx,
        )
        .await;

        assert_eq!(
            grabbed_torrents::get_verification(&db, grab_id)
                .await
                .as_deref(),
            Some("verified")
        );
    }
}
