//! Season numbers read for one release, where one name alone can't say what
//! they count: a later cour's season, and those of a show AniList keeps as
//! one entry over several TVDB seasons.
//!
//! A marker before a bare number names TVDB's season: `S2 - 15` is
//! `S02E15`, Re:Zero 2nd Season Part 2's episode 2. Other groups count the
//! cour itself from 1 behind the same marker, so it is read as the tag only
//! when the grab is for that episode, or when the number can't be the
//! cour's own and `identify` says the name is the cour's.
//!
//! A tag can also give the season another number than TVDB. TVDB keeps the
//! four cours of BLEACH: Thousand-Year Blood War in season 17, so `S17E42`
//! is The Calamity's episode 2 (`Numbering::tag_season`), and Crunchyroll
//! rips number the same run as season 1, `S01E42`. By its numbers alone
//! that tag could as well be the show's first season, so it counts on only
//! when they can't be the cour's own and `identify` says the name is the
//! cour's. A cour longer than what comes before it has some of the numbers
//! itself: `Stone Ocean S01E13` is Part 2's episode 1 or its 13. Then a grab
//! for episode 1 settles it, unless the name says the part.
//!
//! One Piece is one entry, and TVDB's `S23E01` its episode 1156
//! ([`later_season`]). Read within its season, that tag is episode 1. Not
//! every site counts by TVDB, so something else in the release has to agree
//! ([`OneEntry::read`]).
//!
//! Season 0 is numbered the same way: TVDB lists all of a show's films and
//! OVAs together in it, so the file of a film grabbed for itself can be
//! `S00E08` ([`specials_before`]).
//!
//! What a season's numbers count from shows in all of them, and in no other
//! season's. So each season of a pack is read by itself, and by every file
//! of it the client lists: the picker shows what the import files, whichever
//! files are ticked beside it. Only what the mappings say of the others
//! ([`stands`]) makes one more or less likely: beside a season that isn't the
//! series', a short one is another entry's too, however well its numbers fit.
//!
//! A download that names several seasons numbers the show's, and there a
//! tag is never the cour's own `S01`: [`other_seasons`] says which seasons
//! are other entries', and [`is_another_seasons`] which files.

mod one_entry;

use std::collections::BTreeMap;
use std::sync::Arc;

use sqlx::SqlitePool;
use time::Date;

pub(crate) use one_entry::{OneEntry, Single, TagReading, Tagged};

use crate::models::metadata_cache;
use crate::models::series::Series;
use crate::services::anibridge::{self, TvdbPlacement};
use crate::services::anilist::{AnimeDetail, plausible_episode_count};
use crate::services::identify::{self, Franchise, Specials, Verdict};
use crate::services::media::{self, EpisodeSpan};
use crate::services::numbering::{
    self, Numbering, NumberingSetting, OtherSeasons, SeasonReading, SeasonSet, TagSeason,
};
use crate::services::own_season::{self, SeasonRun};
use crate::services::post_processing::{name_is_an_extra, single_entry};
use crate::services::release_title::SeriesAnchors;
use crate::services::{auto_search, grab_commit, release_title};

/// How far past a series' last known episode a number may be and still be
/// its own: a bundled OVA numbered on, or a count that lags what has aired.
const NEAR_THE_END: i32 = 3;

/// A download, as it was grabbed for a series.
pub struct Release<'a> {
    pub title: &'a str,
    /// The names of the files it downloads. One that is no video is passed
    /// over.
    pub files: &'a [String],
    /// Every file the client lists, the ones left out of the download too.
    /// A file another entry has is blank or missing: its season says nothing
    /// of this one's. Empty where that is `files`.
    pub whole_list: &'a [String],
    /// The same with other entries' files in it, for which seasons are there:
    /// `S01E05` ticked alone says nothing of the `S02` files beside it. Empty
    /// where the list may hold other downloads' files.
    pub listed: &'a [String],
    /// The episodes the grab is for. Read for a single release only.
    pub claimed: &'a [i32],
    /// The day it was posted, where the grab knows it. Read for a single
    /// release only.
    pub posted: Option<Date>,
    pub is_batch: bool,
    /// `files` are what is left once other entries have theirs.
    pub left_over: bool,
}

/// How many episodes the series has.
#[derive(Clone, Copy)]
struct Count {
    known: i32,
    /// False for the episodes aired so far.
    is_final: bool,
}

impl Count {
    fn of(row: &Series, detail: Option<&AnimeDetail>) -> Option<Self> {
        let plausible = |n: i32| plausible_episode_count(n.into());
        if let Some(known) = row
            .episodes
            .and_then(plausible)
            .or_else(|| detail.and_then(|d| d.episodes).and_then(plausible))
        {
            return Some(Self {
                known,
                is_final: true,
            });
        }
        detail
            .and_then(|d| plausible(d.effective_episode_count()))
            .map(|known| Self {
                known,
                is_final: false,
            })
    }
}

/// The TVDB seasons `row`'s entry sits in, for [`OneEntry`]. None where
/// the user says releases number the series the way AniList does.
pub(crate) async fn placements_of(row: &Series) -> Vec<TvdbPlacement> {
    if NumberingSetting::from_str(&row.episode_numbering) == NumberingSetting::AniList {
        return Vec::new();
    }
    anibridge::tvdb_placements(row.anilist_id).await
}

/// How a release's tags of TVDB's `season`, holding `first` to `last`,
/// number an entry that runs over that season and an earlier one. `prior`
/// is negative: the season starts again at 1 and the entry does not.
///
/// `None` leaves the tag as it is read without this, for a season the entry
/// starts with, and where the numbers can be something else:
/// - past the season's end, or all from where the entry's own number has got
///   to. Web rips write that number behind a season (`S25E1216`).
/// - in a season the mappings place twice, or over the end of the one before
///   (they give One Piece's episode 143 as both `S08E13` and `S09E01`).
fn later_season(
    placements: &[TvdbPlacement],
    season: i32,
    first: i32,
    last: i32,
) -> Option<TagSeason> {
    let mut placed = placements.iter().filter(|p| p.season == season);
    let (Some(here), None) = (placed.next(), placed.next()) else {
        return None;
    };
    let prior = here.episode_offset.filter(|offset| *offset < 0)?;
    // The entry's own number for the season's episode 1.
    let start = 1 - prior;
    let end = here.last.unwrap_or(start - 1);
    if first < 1 || first >= start || last > end {
        return None;
    }
    let earlier = || {
        placements
            .iter()
            .filter(|p| p.tvdb_id == here.tvdb_id && (1..season).contains(&p.season))
    };
    let before = earlier().map(|p| p.season).max()?;
    earlier()
        .filter(|p| p.season == before)
        .filter_map(|p| Some(p.last? - p.episode_offset?))
        .any(|end| end < start)
        .then_some(TagSeason { season, prior })
}

/// The last episode of an entry that a pack of TVDB's `season` can hold, for
/// an entry TVDB has in several seasons (`i32::MAX` for any other).
///
/// `None` where the season opens part-way into the entry (TVDB's second of
/// Naruto Shippuden is its 33 to 53). Its files are `S02E01` on, and the
/// import reads those as the entry's first episodes.
pub(crate) fn last_in_season(placements: &[TvdbPlacement], season: i32) -> Option<i32> {
    let (here, elsewhere): (Vec<&TvdbPlacement>, Vec<_>) = placements
        .iter()
        .filter(|p| p.season > 0)
        .partition(|p| p.season == season);
    if here.is_empty() || elsewhere.is_empty() {
        return Some(i32::MAX);
    }
    here.iter()
        .filter_map(|p| Some((p.episode_offset.filter(|start| *start >= 0)?, p.last)))
        .map(|(start, last)| last.map_or(i32::MAX, |last| last - start))
        .max()
}

/// Whether the mappings put the entry in `season` where its files are when
/// they are read as the series' releases are: in the season it starts with or
/// part-way into, or one with the entry's own numbers.
fn stands(own: Numbering, placements: &[TvdbPlacement], season: i32) -> bool {
    own.tag_season.is_some_and(|tag| tag.season == season)
        || placements
            .iter()
            .any(|p| p.season == season && p.episode_offset.is_some_and(|offset| offset <= 0))
}

/// How many of the show's specials come before an entry's own in the season 0
/// tags of its files, when those are its whole run: as many as it has
/// `episodes`, one after another. A film's `S00E31` is its one episode. With
/// a gap, or a part of the run, no number says which episode it is.
///
/// A file with no number is `None`. A run that starts later than 1 has to be
/// all of the files: beside numbers of its own, one offset can't serve both.
pub(crate) fn specials_before(files: &[Option<EpisodeSpan>], episodes: Option<i32>) -> Option<i32> {
    let special = |span: &Option<EpisodeSpan>| span.filter(|s| s.season == Some(0));
    let numbers: std::collections::BTreeSet<i32> = files
        .iter()
        .filter_map(special)
        .flat_map(|span| span.episodes())
        .collect();
    let (first, count) = numbers.first().copied().zip(episodes)?;
    let all_specials = files.iter().all(|span| special(span).is_some());
    ((first == 1 || first > 1 && all_specials)
        && numbers.into_iter().eq(first..first.saturating_add(count)))
    .then_some(first - 1)
}

/// Whether the `count` specials called `names`, `prior` of the show's before
/// them, are the target's episodes. A run of the right length is another
/// entry's as likely, and as the film's one episode it would replace the
/// film. So neither their titles nor TVDB's numbers may say it is another's.
///
/// One special that is `left_over` has to be known as the target's: any one
/// file is as long as a film.
pub(crate) fn are_the_targets(
    franchise: &Franchise,
    names: &[String],
    prior: i32,
    count: i32,
    left_over: bool,
) -> bool {
    let numbers = prior.saturating_add(1)..=prior.saturating_add(count);
    match identify::whose_specials(franchise, names, numbers) {
        Specials::Targets => true,
        Specials::Unclaimed => !left_over || count > 1,
        Specials::Anothers | Specials::Unknown => false,
    }
}

/// Season 0 as `row`'s own files in `release` count on in it
/// ([`specials_before`]), when they start past the show's first special and
/// are not known to be another entry's ([`are_the_targets`]). `None` for a TV
/// series, whose specials are no episodes of it.
pub(crate) async fn own_specials(
    db: &SqlitePool,
    row: &Series,
    detail: Option<&AnimeDetail>,
    release: &Release<'_>,
) -> Option<TagSeason> {
    let anchors = grab_commit::series_anchors(row);
    if !anchors.specials_are_episodes() {
        return None;
    }
    let count = if single_entry::has_one_slot(row) {
        1
    } else {
        Count::of(row, detail).filter(|count| count.is_final)?.known
    };
    let videos = |names: &[String]| -> Vec<String> {
        names
            .iter()
            .filter(|name| {
                auto_search::is_media_filename(name)
                    && !media::path_names_extras(name)
                    && !name_is_an_extra(name, &anchors)
            })
            .cloned()
            .collect()
    };
    let before = |names: &[String]| {
        let spans: Vec<Option<EpisodeSpan>> = names
            .iter()
            .map(|name| media::parse_file_path_for(name, &anchors))
            .collect();
        specials_before(&spans, Some(count))
    };
    let files = videos(release.files);
    // A few files ticked of the run are numbered as all of it is.
    let prior = before(&files)
        .or_else(|| before(&videos(release.whole_list)))
        .filter(|prior| *prior > 0)?;

    let cached = cached_detail(db, row, detail).await;
    let detail = detail.or(cached.as_ref())?;
    anibridge::wait_if_expected().await;
    let franchise = franchise_of(db, row, detail).await;
    let names: Vec<String> = files.iter().map(|name| base_name(name)).collect();
    let left_over = release.left_over;
    // Each name is parsed once more: kept off the Tokio workers.
    tokio::task::spawn_blocking(move || {
        are_the_targets(&franchise, &names, prior, count, left_over)
    })
    .await
    .unwrap_or(false)
    .then_some(TagSeason { season: 0, prior })
}

/// `row`'s detail out of the cache, for a caller that has none.
async fn cached_detail(
    db: &SqlitePool,
    row: &Series,
    detail: Option<&AnimeDetail>,
) -> Option<AnimeDetail> {
    if detail.is_some() {
        return None;
    }
    let cached = metadata_cache::get_by_series_id(db, row.id).await;
    cached.ok().flatten().map(|cached| cached.detail)
}

/// `row`'s franchise, for reading the show's specials in a release's title
/// ([`are_the_targets`]). `None` for a TV series and while no detail of it is
/// cached.
pub(crate) async fn franchise_for_specials(
    db: &SqlitePool,
    row: &Series,
) -> Option<Arc<Franchise>> {
    if media::is_tv_format(&row.format) {
        return None;
    }
    let detail = cached_detail(db, row, None).await?;
    Some(franchise_of(db, row, &detail).await)
}

/// The numbering `row`'s files in `release` are read with: the series' own,
/// with each season whose tags or markers count on from the earlier cours,
/// or are a [`later_season`] of the entry, read so. Season 0's can count on
/// from the show's other specials ([`own_specials`]). A pack's is the same
/// whichever of its files are ticked. Seasons that are other entries'
/// ([`other_seasons`]) are left out, and say nothing of the rest.
///
/// A season of a pack that nothing explains is [`SeasonReading::Unknown`],
/// and none of its files may be filed: one whose run goes past the series'
/// last episode, its first files an earlier entry's as likely as the series'
/// own, or one that starts inside the entry with only TVDB's word for it
/// ([`TagReading::Unsure`]) or under another entry's name. Nor any the
/// mappings don't put the entry in ([`stands`]), once another season of the
/// pack isn't numbered as the series' releases are. `None` when that is every
/// season the release holds, a single one's too.
///
/// `detail` is the series' cached detail when the caller has it.
pub async fn numbering_for(
    db: &SqlitePool,
    row: &Series,
    detail: Option<&AnimeDetail>,
    release: &Release<'_>,
) -> Option<Numbering> {
    if let Some(specials) = own_specials(db, row, detail, release).await {
        return Some(row.numbering().with_tag_season(Some(specials)));
    }
    let anchors = grab_commit::series_anchors(row);
    let others = other_seasons(db, row, release.listed, &anchors).await;
    let own = Numbering {
        other_seasons: others,
        // The whole pack says so, whichever files of it these are.
        marks_are_tags: others.from_an_earlier_part != SeasonSet::default(),
        ..row.numbering()
    };
    let one_entry = OneEntry::of(db, row).await;
    if own.tag_season.is_none() && one_entry.is_none() {
        return Some(own);
    }
    let names = if release.is_batch && !release.whole_list.is_empty() {
        release.whole_list
    } else {
        release.files
    };
    let seasons = seasons_of(names, &anchors);
    // A single release says its season only when all its files do. None of two
    // later ones is numbered as the entry is.
    if !release.is_batch && seasons.len() > 1 {
        let later = |name: &SeasonName| name.tag.filter(|season| *season > 1);
        let unread = one_entry.as_ref().is_some_and(|entry| {
            let mut tags = seasons.keys().filter_map(later);
            seasons.keys().all(|name| later(name).is_some())
                && tags.any(|season| entry.starts_again_in(season))
        });
        return (!unread).then_some(own);
    }
    let placements = placements_of(row).await;

    let cached = cached_detail(db, row, detail).await;
    let detail = detail.or(cached.as_ref());
    let mut reads = Vec::with_capacity(seasons.len());
    for (name, files) in &seasons {
        let mut read =
            match read_season(db, own, row, detail, release, one_entry.as_ref(), files).await {
                Read::From(tags) if splits_elsewhere(&placements, &seasons, tags) => Read::Unknown,
                read => read,
            };
        let mut files = files.clone();
        // Another season's files say nothing of how the series' are numbered.
        // Not before the mappings had their say: a later season of a show in
        // one entry is one of the others until they have placed it.
        if !matches!(read, Read::From(tags) if tags.prior < 0) {
            let all = files.len();
            files.retain(|(name, span)| !is_another_seasons(&own, name, span));
            if files.is_empty() {
                continue;
            }
            if files.len() < all {
                read = read_season(db, own, row, detail, release, one_entry.as_ref(), &files).await;
            }
        }
        reads.push((name, read));
    }
    let numbered_apart = reads
        .iter()
        .any(|(_, read)| !matches!(read, Read::AsTheSeries));
    let mut numbering = own;
    let mut all_unread = !reads.is_empty();
    for (name, read) in reads {
        let season = name.tag.or(name.marker);
        let stands = |season| stands(own, &placements, season);
        let reading = match read {
            Read::AsTheSeries if numbered_apart && !season.is_none_or(stands) => {
                Some(SeasonReading::Unknown)
            }
            Read::AsTheSeries => None,
            Read::MarksAsTags => {
                numbering = numbering.with_marks_as_tags();
                None
            }
            Read::From(tags) => Some(SeasonReading::From(tags.prior)),
            Read::Unknown => Some(SeasonReading::Unknown),
        };
        all_unread &= reading == Some(SeasonReading::Unknown);
        if let (Some(season), Some(reading)) = (season, reading) {
            numbering = numbering.with_release_season(season, reading)?;
        }
    }
    (!all_unread).then_some(numbering)
}

/// How the files of one season in a release are read.
enum Read {
    /// As in any release of the series.
    AsTheSeries,
    /// Their tags count on from another episode.
    From(TagSeason),
    /// Their markers count as tags of the series' own TVDB season.
    MarksAsTags,
    Unknown,
}

/// How `files`, all that `release` has of one season, are read.
async fn read_season(
    db: &SqlitePool,
    numbering: Numbering,
    row: &Series,
    detail: Option<&AnimeDetail>,
    release: &Release<'_>,
    one_entry: Option<&OneEntry>,
    files: &[NamedSpan<'_>],
) -> Read {
    let spans: Vec<EpisodeSpan> = files.iter().map(|(_, span)| *span).collect();
    if let Some(entry) = one_entry
        && let Some(season) = spans[0].season.filter(|season| *season > 1)
    {
        match read_in_one_entry(entry, row, season, files, release) {
            TagReading::Unsure => return Read::Unknown,
            TagReading::CountsOn(tags) => {
                let names = files.iter().map(|(name, _)| *name);
                let anothers = match detail {
                    Some(detail) => {
                        names_another_entry(db, row, detail, release.title, names).await
                    }
                    None => false,
                };
                return if anothers {
                    Read::Unknown
                } else {
                    Read::From(tags)
                };
            }
            TagReading::AsEver => {}
        }
    }

    let marked = marked_season(numbering, &spans);
    if marked.is_some() && numbering.marks_are_tags {
        return Read::MarksAsTags;
    }
    let Some(tags) = marked.or_else(|| earlier_season(numbering, &spans)) else {
        return Read::AsTheSeries;
    };
    // The season, the number and the grab all say the same episode.
    if marked.is_some() && grab_counts_on(tags.prior, &spans, row, release) {
        return Read::MarksAsTags;
    }
    let Some(count) = Count::of(row, detail) else {
        return Read::AsTheSeries;
    };
    let runs_past = match marked {
        Some(_) => marks_run_past_the_end(tags.prior, &spans, count, release),
        None => {
            runs_past_the_end(tags.prior, &spans, count, release)
                || grab_and_name_count_on(db, row, tags.prior, files, release).await
        }
    };
    if !runs_past {
        return Read::AsTheSeries;
    }

    let own: Vec<String> = files
        .iter()
        .filter(|(_, span)| counted_on(tags.prior, span, count, release))
        .map(|(name, _)| base_name(name))
        .collect();
    if !own.is_empty()
        && (marked.is_some() || own_run_or_whole_season(tags.prior, &spans, count))
        && let Some(detail) = detail
    {
        let franchise = franchise_of(db, row, detail).await;
        let title = release.title.to_string();
        // Each file name is parsed once more: kept off the Tokio workers.
        let is_the_cours = tokio::task::spawn_blocking(move || {
            names_the_target(&franchise, tags.season, &title, &own)
        })
        .await
        .unwrap_or(false);
        if is_the_cours {
            return match marked {
                Some(_) => Read::MarksAsTags,
                None => Read::From(tags),
            };
        }
    }
    // A bare number past the offset already counts on by as many. One at or
    // below it reads as the cour's own, and may as well be an earlier cour's.
    let reads_alike = marked.is_some()
        && numbering.absolute_offset() == tags.prior
        && spans.iter().all(|span| span.first > tags.prior);
    if reads_alike || !(release.is_batch && count.is_final) {
        Read::AsTheSeries
    } else {
        Read::Unknown
    }
}

/// A file and the episodes its name gives it.
type NamedSpan<'a> = (&'a String, EpisodeSpan);

/// The season a file's name gives, both `None` for a bare number.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SeasonName {
    tag: Option<i32>,
    marker: Option<i32>,
}

type Seasons<'a> = BTreeMap<SeasonName, Vec<NamedSpan<'a>>>;

/// The videos among `names` that are numbered as episodes, by season.
fn seasons_of<'a>(names: &'a [String], anchors: &SeriesAnchors) -> Seasons<'a> {
    let mut seasons = Seasons::new();
    for name in names {
        if auto_search::is_media_filename(name)
            && !media::path_names_extras(name)
            && let Some(span) = media::parse_file_path_for(name, anchors)
            && (!span.special || anchors.specials_are_episodes())
        {
            let season = SeasonName {
                tag: span.season,
                marker: span.marked_season.filter(|_| span.season.is_none()),
            };
            seasons.entry(season).or_default().push((name, span));
        }
    }
    seasons
}

/// Whether a season before the [`later_season`] `tags` ends at another
/// episode in the pack than TVDB's does. It splits the show at other places
/// then (Netflix has six seasons where TVDB has three), or lacks files, and
/// nothing says where this one starts.
fn splits_elsewhere(placements: &[TvdbPlacement], seasons: &Seasons, tags: TagSeason) -> bool {
    tags.prior < 0
        && seasons.iter().any(|(name, files)| {
            let end = placements
                .iter()
                .filter(|p| (1..tags.season).contains(&p.season) && Some(p.season) == name.tag)
                .filter_map(|p| p.last)
                .max();
            let last = files.iter().map(|(_, span)| span.last).max();
            end.is_some() && last != end
        })
}

/// TVDB's season the series starts part-way into, when every file has a
/// bare number behind a marker of it (`S2 - 15`).
fn marked_season(numbering: Numbering, spans: &[EpisodeSpan]) -> Option<TagSeason> {
    numbering.tag_season.filter(|own| {
        !spans.is_empty()
            && spans
                .iter()
                .all(|span| span.season.is_none() && span.marked_season == Some(own.season))
    })
}

/// Whether a single release is for the episode each file holds counting on,
/// by the grab's list or, with none, by the release's title (`S02E15` over a
/// file named `S2 - 15`).
fn grab_counts_on(prior: i32, spans: &[EpisodeSpan], row: &Series, release: &Release<'_>) -> bool {
    if release.is_batch {
        return false;
    }
    let titles_own;
    let claimed = if release.claimed.is_empty() {
        let series = grab_commit::GrabSeries::from_row(row);
        titles_own = grab_commit::relative_title_episodes(release.title, &series, None);
        &titles_own
    } else {
        release.claimed
    };
    spans
        .iter()
        .all(|span| claims_counted_on(prior, span, claimed))
}

/// [`runs_past_the_end`] for markers of TVDB's own season: a single file's
/// number just past the end is the next cour's there, as a bundled extra
/// would be numbered past the whole season. A pack with numbers the series
/// has as well needs one well past the end.
fn marks_run_past_the_end(
    prior: i32,
    spans: &[EpisodeSpan],
    count: Count,
    release: &Release<'_>,
) -> bool {
    let end = count.known.saturating_add(NEAR_THE_END);
    let own_end = if count.is_final { count.known } else { end };
    let in_the_cour = |span: &EpisodeSpan| span.first > prior && span.last - prior <= own_end;
    spans
        .iter()
        .all(|span| span.first > own_end && in_the_cour(span))
        || (release.is_batch
            && spans
                .iter()
                .any(|span| span.first > end && in_the_cour(span))
            && spans.iter().all(|span| span.last - prior <= end))
}

fn base_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

async fn franchise_of(db: &SqlitePool, row: &Series, detail: &AnimeDetail) -> Arc<Franchise> {
    let named = auto_search::with_alternate_titles(detail.clone(), &row.alternate_titles);
    let offset = row.numbering().offset;
    identify::load_franchise(db, &named, offset, &row.alternate_title_list()).await
}

/// How the tags of a later `season` in `files`, all that `release` has of it,
/// are read for a show in one entry ([`OneEntry::read`]).
fn read_in_one_entry(
    entry: &OneEntry,
    row: &Series,
    season: i32,
    files: &[NamedSpan<'_>],
    release: &Release<'_>,
) -> TagReading {
    let anchors = grab_commit::series_anchors(row);
    // A file ticked of a pack whose title doesn't say it is one. Not by
    // `whole_list`, which can be a folder that other downloads share.
    let listed = if release.is_batch {
        Vec::new()
    } else {
        let tag = SeasonName {
            tag: Some(season),
            marker: None,
        };
        let mut seasons = seasons_of(release.listed, &anchors);
        seasons.remove(&tag).unwrap_or_default()
    };
    let is_pack = release.is_batch || listed.len() > files.len();
    let season_files = if listed.len() > files.len() {
        &listed
    } else {
        files
    };
    let mut run: Vec<Tagged<'_>> = season_files
        .iter()
        .map(|(name, span)| Tagged {
            name: name.rsplit(['/', '\\']).next().unwrap_or(name),
            first: span.first,
            last: span.last,
        })
        .collect();
    // The file inside can be named shorter than its release.
    if !is_pack && let Some(tag) = run.first().copied() {
        let title = release_title::parse(release.title);
        let numbers = title.for_series(&anchors).episodes;
        if numbering::season_tag(&title) == Some(season) && numbers.contains(&tag.first) {
            run.push(Tagged {
                name: release.title,
                ..tag
            });
        }
    }
    let single = Single {
        title: release.title,
        claimed: release.claimed,
        posted: release.posted,
    };
    entry.read(season, &run, (!is_pack).then_some(single))
}

/// Whether the release or a file of it goes by the name of another entry of
/// the franchise. A streaming site's season can be another entry than
/// TVDB's: ADN's `Gintama S03` is `Gintama Enchousen`, TVDB's is the first
/// series'.
async fn names_another_entry(
    db: &SqlitePool,
    row: &Series,
    detail: &AnimeDetail,
    title: &str,
    files: impl Iterator<Item = &String>,
) -> bool {
    let franchise = franchise_of(db, row, detail).await;
    if identify::lists_another_entry(&franchise, title) {
        return true;
    }
    let names: Vec<String> = std::iter::once(title.to_string())
        .chain(files.map(|name| base_name(name)))
        .collect();
    // Each name is parsed once more: kept off the Tokio workers.
    tokio::task::spawn_blocking(move || {
        names.iter().any(|name| {
            matches!(
                identify::identify(&franchise, name),
                Verdict::Rival(_) | Verdict::Ambiguous { .. }
            )
        })
    })
    .await
    .unwrap_or(true)
}

/// The seasons of the download whose client lists `listed` that are other
/// entries' of the show than `row` ([`own_season::other_seasons`]).
pub async fn other_seasons(
    db: &SqlitePool,
    row: &Series,
    listed: &[String],
    anchors: &SeriesAnchors,
) -> OtherSeasons {
    let (listed, anchors) = (listed.to_vec(), anchors.clone());
    // A pack has hundreds of names, and each is parsed.
    let held = tokio::task::spawn_blocking(move || seasons_held(&listed, &anchors))
        .await
        .unwrap_or_default();
    own_season::other_seasons(db, row, &held).await
}

/// Every season the files of a download name, with the numbers under it.
fn seasons_held(listed: &[String], anchors: &SeriesAnchors) -> BTreeMap<i32, SeasonRun> {
    let mut held: BTreeMap<i32, SeasonRun> = BTreeMap::new();
    for path in listed.iter().filter(|p| auto_search::is_media_filename(p)) {
        if media::path_names_extras(path) {
            continue;
        }
        if let Some(span) = media::parse_file_path_for(path, anchors)
            && !span.special
            && let Some(season) = season_of_file(path, &span)
        {
            held.entry(season).or_default().add(season, &span);
        }
    }
    held
}

/// Whether a file of the download `numbering` was read for is another
/// season's than the series, or an earlier part's of the same one, so its
/// number is none of the series' episodes.
pub(crate) fn is_another_seasons(numbering: &Numbering, path: &str, span: &EpisodeSpan) -> bool {
    !numbering.other_seasons.is_empty()
        && season_of_file(path, span).is_some_and(|season| numbering.leaves_out(season, span))
}

/// The season a download's file says it is of: by its tag, else by the
/// season named before its number (`Show S1 - 05`) or its folder's (`Season
/// 1/`). A name that gives several (`Show S1+S2`) gives none, and neither
/// does a file whose name and folder disagree.
///
/// A folder of a later season has the word over a tag of season 1. Some
/// groups number every season from `S01E01`.
pub(crate) fn season_of_file(path: &str, span: &EpisodeSpan) -> Option<i32> {
    let mut names = path.rsplit(['/', '\\']);
    let file = names.next().unwrap_or(path);
    let folder = names.find_map(media::folder_names_season);
    let season = match span.season {
        Some(1) => folder.filter(|season| *season > 1).or(Some(1)),
        Some(season) => Some(season),
        None => {
            // Not the whole name: an episode's title can end in a numeral
            // (`Steins;Gate - 02 - Beta World Line II`).
            let named = span.marked_season.or_else(|| {
                let show = release_title::parse(file).series_title?;
                media::folder_names_season(&show)
            });
            match (named, folder) {
                (Some(named), Some(folder)) if named != folder => None,
                _ => named.or(folder),
            }
        }
    };
    season.filter(|season| *season > 0)
}

/// The one season every file is tagged with, when it comes before the TVDB
/// season the series starts part-way into, and the episodes that would come
/// before the series in it: as many as in TVDB's. That one is read by the
/// numbering, and a later one counts within itself.
fn earlier_season(numbering: Numbering, spans: &[EpisodeSpan]) -> Option<TagSeason> {
    let own = numbering.tag_season?;
    let season = spans.first()?.season?;
    ((1..own.season).contains(&season) && spans.iter().all(|span| span.season == Some(season)))
        .then_some(TagSeason {
            season,
            prior: own.prior,
        })
}

/// Whether the numbers can't be the series' own. A number just past the
/// end counts only when the grab says which episode it is.
fn runs_past_the_end(
    prior: i32,
    spans: &[EpisodeSpan],
    count: Count,
    release: &Release<'_>,
) -> bool {
    let far = |span: &EpisodeSpan| span.last > count.known.saturating_add(NEAR_THE_END);
    if release.is_batch {
        return spans.iter().any(far);
    }
    spans.iter().all(far)
        || (count.is_final
            && spans
                .iter()
                .all(|span| span.first > count.known && counted_by_grab(prior, span, release)))
}

/// Whether a single release is grabbed for the episode each file holds
/// counting on, under the name of the cours before the series. A name that
/// says the part can be numbered within it.
async fn grab_and_name_count_on(
    db: &SqlitePool,
    row: &Series,
    prior: i32,
    files: &[(&String, EpisodeSpan)],
    release: &Release<'_>,
) -> bool {
    if !files
        .iter()
        .all(|(_, span)| counted_by_grab(prior, span, release))
    {
        return false;
    }
    let series = grab_commit::GrabSeries::of(db, row).await;
    std::iter::once(release.title.to_string())
        .chain(files.iter().map(|(name, _)| base_name(name)))
        .map(|name| release_title::parse(&name))
        .filter(|named| named.series_title.is_some())
        .all(|named| series.goes_by_an_earlier_name(&named))
}

/// Whether a single release's grab is for the episode the file holds
/// counting on, and not for the number it is tagged with.
fn counted_by_grab(prior: i32, span: &EpisodeSpan, release: &Release<'_>) -> bool {
    !release.is_batch && claims_counted_on(prior, span, release.claimed)
}

fn claims_counted_on(prior: i32, span: &EpisodeSpan, claimed: &[i32]) -> bool {
    span.first > prior && claimed.contains(&(span.first - prior)) && !claimed.contains(&span.first)
}

/// Whether the file is one of the series' episodes counting on.
fn counted_on(prior: i32, span: &EpisodeSpan, count: Count, release: &Release<'_>) -> bool {
    let last = if count.is_final {
        count.known
    } else {
        count.known.saturating_add(NEAR_THE_END)
    };
    span.first > prior && (span.last - prior <= last || counted_by_grab(prior, span, release))
}

/// Whether the run holds nothing of the earlier cours, or all of this one.
/// A pack that starts among the earlier numbers and stops inside the cour
/// is more likely numbered some other way.
fn own_run_or_whole_season(prior: i32, spans: &[EpisodeSpan], count: Count) -> bool {
    spans.iter().all(|span| span.first > prior)
        || spans
            .iter()
            .any(|span| span.last >= prior.saturating_add(count.known))
}

/// Whether every file (or the release, where the files name no show) is the
/// target's by name. `identify` presumes the target, so its word counts only
/// when the entry TVDB keeps in `season` is there to be told apart from it.
fn names_the_target(franchise: &Franchise, season: i32, title: &str, files: &[String]) -> bool {
    if !franchise.knows_another_in_season(season) {
        return false;
    }
    let mut unnamed = false;
    for file in files {
        match identify::identify(franchise, file) {
            Verdict::Target => {}
            Verdict::Neither => unnamed = true,
            Verdict::Rival(_) | Verdict::Ambiguous { .. } | Verdict::Spans => return false,
        }
    }
    !unnamed
        || matches!(
            identify::identify(franchise, title),
            Verdict::Target | Verdict::Spans
        )
}

/// The Thousand-Year Blood War cours as the caches hold them after an add:
/// TVDB keeps them all in season 17, and the 2004 series in the seasons
/// before.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub(crate) const TYBW: i64 = 116674;
    pub(crate) const SEPARATION: i64 = 159322;
    pub(crate) const CONFLICT: i64 = 169755;
    pub(crate) const CALAMITY: i64 = 185874;

    pub(crate) const ONE_PIECE: i64 = 21;
    pub(crate) const DRAGON_BALL: i64 = 223;
    pub(crate) const NARUTO: i64 = 20;
    pub(crate) const SHIPPUDEN: i64 = 1735;
    pub(crate) const HUNTER_2011: i64 = 11061;
    pub(crate) const GINTAMA: i64 = 918;
    pub(crate) const DRAGON_BALL_SUPER: i64 = 21175;
    pub(crate) const YU_YU_HAKUSHO: i64 = 392;
    pub(crate) const DXD_HERO: i64 = 97767;
    pub(crate) const SAEKANO_FLAT: i64 = 21180;
    pub(crate) const KIMI_NI_TODOKE_2: i64 = 9656;
    pub(crate) const POKEMON_AG: i64 = 1564;
    pub(crate) const HETALIA_OVA: i64 = 17273;

    /// Shows AniList keeps as one entry over several TVDB seasons, as the
    /// mappings hold them: some of the seasons, and AniDB's word on
    /// Shippuden's first, which disagrees with the others. Then four whose
    /// episode 0 AniList counts and TVDB has with the specials, and an OVA
    /// TVDB has in two places.
    pub(crate) const ONE_ENTRY_SHOWS: &str = r#"{
        "anilist:21": {
            "tvdb_show:81797:s0": {"542": "39"},
            "tvdb_show:81797:s1": {"1-8": "1-8"},
            "tvdb_show:81797:s2": {"9-30": "1-22"},
            "tvdb_show:81797:s8": {"131-143": "1-13"},
            "tvdb_show:81797:s9": {"143-195": "1-52"},
            "tvdb_show:81797:s10": {"196-226": "1-31"},
            "tvdb_show:81797:s11": {"227-325": "1-99"},
            "tvdb_show:81797:s14": {"482-516": "1-35"},
            "tvdb_show:81797:s15": {"517-541": "1-25", "543-579": "26-62"},
            "tvdb_show:81797:s16": {"580-628": "1-49"},
            "tvdb_show:81797:s21": {"892-1085": "1-194"},
            "tvdb_show:81797:s22": {"1086-1155": "1-70"},
            "tvdb_show:81797:s23": {"1156-": "1-"}
        },
        "anilist:223": {
            "tvdb_show:76666:s1": {"1-13": "1-13"},
            "tvdb_show:76666:s2": {"14-28": "1-15"},
            "tvdb_show:76666:s3": {"29-68": "1-40"}
        },
        "anilist:20": {
            "tvdb_show:78857:s1": {"1-35": "1-35"},
            "tvdb_show:78857:s2": {"36-83": "1-48"},
            "tvdb_show:78857:s3": {"84-131": "1-48"},
            "tvdb_show:78857:s4": {"132-179": "1-48"}
        },
        "anilist:1735": {
            "tvdb_show:79824:s1": {"1-32": "1-32"},
            "tvdb_show:79824:s2": {"33-53": "1-21"},
            "tvdb_show:79824:s11": {"223-242": "1-20"}
        },
        "anilist:21175": {
            "tvdb_show:295068:s1": {"1-14": "1-14"},
            "tvdb_show:295068:s2": {"15-27": "1-13"},
            "tvdb_show:295068:s3": {"28-46": "1-19"}
        },
        "anilist:392": {
            "tvdb_show:76665:s1": {"1-25": "1-25"},
            "tvdb_show:76665:s2": {"26-66": "1-41"}
        },
        "anidb:4880:R": {
            "anilist:1735": {"1-500": "1-500"},
            "tvdb_show:79824:s1": {"1": "1", "10-21": "10-21", "198-205": "2-9", "269-274": "27-32"},
            "tvdb_show:79824:s2": {"33-53": "1-21"}
        },
        "anilist:11061": {
            "tvdb_show:252322:s1": {"1-58": "1-58"},
            "tvdb_show:252322:s2": {"59-136": "1-78"},
            "tvdb_show:252322:s3": {"137-148": "1-12"}
        },
        "anilist:918": {
            "tvdb_show:79895:s1": {"1-49": "1-49"},
            "tvdb_show:79895:s2": {"50-99": "1-50"},
            "tvdb_show:79895:s3": {"100-150": "1-51"},
            "tvdb_show:79895:s4": {"151-201": "1-51"}
        },
        "anilist:20996": {"tvdb_show:79895:s7": {"1-51": "1-51"}},
        "anilist:97767": {
            "tvdb_show:254653:s0": {"1": "18"},
            "tvdb_show:254653:s4": {"2-13": "1-12"}
        },
        "anilist:21180": {
            "tvdb_show:281275:s0": {"1": "2"},
            "tvdb_show:281275:s2": {"2-12": "1-11"}
        },
        "anilist:9656": {
            "tvdb_show:117801:s0": {"1": "1"},
            "tvdb_show:117801:s2": {"2-13": "1-12"}
        },
        "anilist:1564": {
            "tvdb_show:76703:s0": {"1": "74"},
            "tvdb_show:76703:s6": {"2-41": "1-40"},
            "tvdb_show:76703:s7": {"42-93": "1-52"}
        },
        "anilist:17273": {
            "tvdb_show:88161:s0": {"1-4": "13-16"},
            "tvdb_show:88161:s3": {"1-4": "21-24"}
        }
    }"#;

    /// Makes `series_id` the show `id` of [`ONE_ENTRY_SHOWS`], `episodes`
    /// long, or airing with none.
    pub(crate) async fn make_one_entry_show(
        db: &SqlitePool,
        series_id: i64,
        id: i64,
        title: &str,
        episodes: Option<i32>,
    ) {
        sqlx::query(
            "UPDATE series SET anilist_id = ?, title_romaji = ?, title_english = ?, \
             format = 'TV', episodes = ? WHERE id = ?",
        )
        .bind(id)
        .bind(title)
        .bind(title)
        .bind(episodes)
        .bind(series_id)
        .execute(db)
        .await
        .unwrap();
        crate::services::anibridge::seed_mappings_for_tests(ONE_ENTRY_SHOWS).await;
    }

    /// The episodes a refresh stores for them that the tests ask about:
    /// `(show, number, title, day it aired)`.
    const EPISODES: [(i64, i32, &str, &str); 22] = [
        (
            ONE_PIECE,
            16,
            "Protect Kaya! The Usopp Pirates' Great Efforts!",
            "2000-03-08",
        ),
        (
            ONE_PIECE,
            382,
            "The Slow-Slow Menace! 'Silver Fox' Foxy Returns!",
            "2008-12-21",
        ),
        (
            ONE_PIECE,
            497,
            "Leaving the Dadan Family for Good?! The Kids' Hideout Has Been Built!",
            "2011-05-08",
        ),
        (
            ONE_PIECE,
            1112,
            "Clash! Shanks vs. Eustass Kid",
            "2024-07-14",
        ),
        (
            ONE_PIECE,
            1156,
            "The Long-sought Elbaph! The Big Reunion Banquet",
            "2026-04-05",
        ),
        (
            ONE_PIECE,
            1157,
            "Nami in a Fix! An Adventure in Block Kingdom",
            "2026-04-12",
        ),
        (DRAGON_BALL, 29, "The Roaming Lake", "1986-09-10"),
        (NARUTO, 132, "For a Friend", "2005-04-27"),
        (SHIPPUDEN, 5, "The Kazekage Stands Tall", "2007-03-15"),
        (SHIPPUDEN, 37, "Untitled", "2007-11-29"),
        (SHIPPUDEN, 219, "Kakashi Hatake, the Hokage", "2011-07-07"),
        (
            SHIPPUDEN,
            220,
            "Prophecy of the Great Lord Elder",
            "2011-07-21",
        ),
        (SHIPPUDEN, 223, "The Young Man and the Sea", "2011-08-04"),
        (SHIPPUDEN, 224, "The Ninja of Benisu", "2011-08-11"),
        (
            DRAGON_BALL_SUPER,
            3,
            "Where Does the Dream Continue?! Find Super Saiyan God!",
            "2015-07-19",
        ),
        (
            DRAGON_BALL_SUPER,
            17,
            "Pan is Born! And Goku Goes Off on a Training Journey!?",
            "2015-11-01",
        ),
        (YU_YU_HAKUSHO, 1, "Surprised to be Dead", "1992-10-10"),
        (YU_YU_HAKUSHO, 26, "Toguro Returns", "1993-04-17"),
        (
            YU_YU_HAKUSHO,
            27,
            "The Dark Tournament Begins",
            "1993-04-24",
        ),
        (YU_YU_HAKUSHO, 28, "First Fight", "1993-05-01"),
        (YU_YU_HAKUSHO, 52, "The Death of Genkai", "1993-10-16"),
        (HUNTER_2011, 63, "A Hard Master?", "2013-01-13"),
    ];

    /// Stores what a refresh knows of the show `id`'s episodes.
    pub(crate) async fn seed_episodes(db: &SqlitePool, series_id: i64, id: i64) {
        for (_, number, title, aired) in EPISODES.iter().filter(|episode| episode.0 == id) {
            sqlx::query(
                "INSERT OR REPLACE INTO series_episode_metadata \
                 (series_id, episode_number, title, aired) VALUES (?, ?, ?, ?)",
            )
            .bind(series_id)
            .bind(number)
            .bind(title)
            .bind(aired)
            .execute(db)
            .await
            .unwrap();
        }
    }

    /// `(AniList id, romaji, English, episodes, year, earlier cours'
    /// episodes)`, in order.
    const ENTRIES: [(i64, &str, &str, i32, i32, i32); 5] = [
        (269, "BLEACH", "Bleach", 366, 2004, 0),
        (
            TYBW,
            "BLEACH: Sennen Kessen-hen",
            "BLEACH: Thousand-Year Blood War",
            13,
            2022,
            0,
        ),
        (
            SEPARATION,
            "BLEACH: Sennen Kessen-hen - Ketsubetsu-tan",
            "BLEACH: Thousand-Year Blood War - The Separation",
            13,
            2023,
            13,
        ),
        (
            CONFLICT,
            "BLEACH: Sennen Kessen-hen - Soukoku-tan",
            "BLEACH: Thousand-Year Blood War - The Conflict",
            14,
            2024,
            26,
        ),
        (
            CALAMITY,
            "BLEACH: Sennen Kessen-hen - Kashin-tan",
            "BLEACH: Thousand-Year Blood War - The Calamity",
            10,
            2026,
            40,
        ),
    ];

    /// The entry's detail as AniList gives it: its own relations are the
    /// cours beside it.
    pub(crate) fn detail(id: i64) -> AnimeDetail {
        let (at, entry) = ENTRIES
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.0 == id)
            .unwrap();
        let beside = [(at.checked_sub(1), "PREQUEL"), (Some(at + 1), "SEQUEL")];
        let relations = beside
            .into_iter()
            .filter_map(|(at, relation)| Some((ENTRIES.get(at?)?, relation)))
            .map(|(entry, relation)| crate::services::anilist::RelatedEntry {
                id: entry.0,
                id_mal: None,
                title_romaji: entry.1.to_string(),
                title_english: entry.2.to_string(),
                title_native: String::new(),
                cover_url: String::new(),
                format: "TV".to_string(),
                status: "FINISHED".to_string(),
                status_display: "Finished".to_string(),
                episodes: Some(entry.3),
                relation_type: relation.to_string(),
                season_year: Some(entry.4),
                media_type: "ANIME".to_string(),
            })
            .collect();
        AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: entry.1.to_string(),
            title_english: entry.2.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes: Some(entry.3),
            duration: Some(24),
            season: String::new(),
            season_year: Some(entry.4),
            end_year: Some(entry.4),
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
            relations,
        }
    }

    /// The relation rows and TVDB placements of the whole franchise.
    pub(crate) async fn seed_franchise(db: &SqlitePool) {
        for pair in ENTRIES.windows(2) {
            for (from, to, relation) in [
                (&pair[0], &pair[1], "SEQUEL"),
                (&pair[1], &pair[0], "PREQUEL"),
            ] {
                sqlx::query(
                    "INSERT INTO provider_relations_cache \
                     (provider_id, related_provider_id, title_romaji, title_english, format, \
                      status, episodes, relation_type, season_year, media_type) \
                     VALUES (?, ?, ?, ?, 'TV', 'FINISHED', ?, ?, ?, 'ANIME')",
                )
                .bind(from.0)
                .bind(to.0)
                .bind(to.1)
                .bind(to.2)
                .bind(to.3)
                .bind(relation)
                .bind(to.4)
                .execute(db)
                .await
                .unwrap();
            }
        }
        crate::services::anibridge::seed_tvdb_placements_for_tests(&[
            (269, 74796, 1, Some(0)),
            (269, 74796, 2, Some(-20)),
            (TYBW, 74796, 17, Some(0)),
            (SEPARATION, 74796, 17, Some(13)),
            (CONFLICT, 74796, 17, Some(26)),
            (CALAMITY, 74796, 17, Some(40)),
        ])
        .await;
    }

    /// Makes `series_id` Re:Zero 2nd Season Part 2, the seasons beside it
    /// one relation away: 38 episodes come before it in the show and 13 in
    /// TVDB's season 2.
    pub(crate) async fn make_rezero_part_2(db: &SqlitePool, series_id: i64) {
        const ID: i64 = 119661;
        const ROMAJI: &str = "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2";
        const ENGLISH: &str = "Re:ZERO -Starting Life in Another World- Season 2 Part 2";
        sqlx::query(
            "UPDATE series SET anilist_id = ?, title_romaji = ?, title_english = ?, \
             format = 'TV', status = 'FINISHED', episodes = 12, cumulative_prior_episodes = 38, \
             cumulative_offset_source = 'rule' WHERE id = ?",
        )
        .bind(ID)
        .bind(ROMAJI)
        .bind(ENGLISH)
        .bind(series_id)
        .execute(db)
        .await
        .unwrap();
        let mut detail = detail(SEPARATION);
        detail.id = ID;
        detail.title_romaji = ROMAJI.to_string();
        detail.title_english = ENGLISH.to_string();
        detail.episodes = Some(12);
        let beside = [
            (
                108632,
                "Re:ZERO -Starting Life in Another World- Season 2",
                13,
            ),
            (
                163134,
                "Re:ZERO -Starting Life in Another World- Season 3",
                16,
            ),
        ];
        for (relation, (id, english, episodes)) in detail.relations.iter_mut().zip(beside) {
            relation.id = id;
            relation.title_romaji = english.to_string();
            relation.title_english = english.to_string();
            relation.episodes = Some(episodes);
        }
        metadata_cache::upsert(db, series_id, ID, None, &detail)
            .await
            .unwrap();
        crate::services::anibridge::seed_tvdb_placements_for_tests(&[(ID, 305089, 2, Some(13))])
            .await;
        assert_eq!(
            crate::services::metadata_sync::apply_tag_seasons(db).await,
            1
        );
    }

    /// One AniList entry that groups ship in season folders, numbered
    /// straight through them.
    pub(crate) struct LongShow {
        id: i64,
        title: &'static str,
        pub(crate) episodes: i32,
        /// Its TVDB seasons in the mappings, its own episodes first.
        placed: &'static str,
        /// The release's folders and the last episode in each.
        folders: [(&'static str, i32); 4],
        /// A file's name up to its number.
        file: &'static str,
    }

    pub(crate) const LONG_SHOWS: [LongShow; 2] = [
        // Four seasons on TVDB as well.
        LongShow {
            id: 392,
            title: "Yuu\u{2606}Yuu\u{2606}Hakusho",
            episodes: 112,
            placed: r#""tvdb_show:76665:s1": {"1-25": "1-25"},
                "tvdb_show:76665:s2": {"26-66": "1-41"},
                "tvdb_show:76665:s3": {"67-94": "1-28"},
                "tvdb_show:76665:s4": {"95-112": "1-18"}"#,
            folders: [
                ("Season 01 - Spirit Detective Saga", 25),
                ("Season 02 - Dark Tournament Saga", 66),
                ("Season 03 - Chapter Black Saga", 94),
                ("Season 04 - Three Kings Saga", 112),
            ],
            file: "[Anime Time] Yuu Yuu Hakusho - ",
        },
        // All of it in TVDB's season 1.
        LongShow {
            id: 97940,
            title: "Black Clover",
            episodes: 170,
            placed: r#""tvdb_show:331753:s1": {"1-170": "1-170"}"#,
            folders: [
                ("Season 1", 51),
                ("Season 2", 102),
                ("Season 3", 154),
                ("Season 4", 170),
            ],
            file: "Black Clover (TV) - ",
        },
    ];

    impl LongShow {
        /// Every episode's file, in order.
        pub(crate) fn files(&self) -> Vec<String> {
            (1..=self.episodes)
                .map(|n| {
                    let (folder, _) = self.folders.iter().find(|(_, last)| n <= *last).unwrap();
                    format!("{folder}/{}{n:03}.mkv", self.file)
                })
                .collect()
        }

        /// Makes `series_id` this show.
        pub(crate) async fn make(&self, db: &SqlitePool, series_id: i64) {
            sqlx::query(
                "UPDATE series SET anilist_id = ?, title_romaji = ?, title_english = ?, \
                 format = 'TV', status = 'FINISHED', episodes = ?, cumulative_offset_known = 1, \
                 cumulative_offset_source = 'walk' WHERE id = ?",
            )
            .bind(self.id)
            .bind(self.title)
            .bind(self.title)
            .bind(self.episodes)
            .bind(series_id)
            .execute(db)
            .await
            .unwrap();
            let mappings = format!(r#"{{"anilist:{}": {{{}}}}}"#, self.id, self.placed);
            crate::services::anibridge::seed_mappings_for_tests(&mappings).await;
        }
    }

    /// Makes `series_id` the cour `id` as a refresh stores it: its offset
    /// from the rule and TVDB's season 17, with its detail cached.
    pub(crate) async fn make_series(db: &SqlitePool, series_id: i64, id: i64) {
        let detail = detail(id);
        let offset = ENTRIES.iter().find(|entry| entry.0 == id).unwrap().5;
        sqlx::query(
            "UPDATE series SET anilist_id = ?, title_romaji = ?, title_english = ?, \
             format = 'TV', status = 'FINISHED', episodes = ?, cumulative_prior_episodes = ?, \
             cumulative_offset_source = 'rule', cumulative_offset_season = 17 WHERE id = ?",
        )
        .bind(id)
        .bind(&detail.title_romaji)
        .bind(&detail.title_english)
        .bind(detail.episodes)
        .bind(offset)
        .bind(series_id)
        .execute(db)
        .await
        .unwrap();
        metadata_cache::upsert(db, series_id, id, None, &detail)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{CALAMITY, CONFLICT, SEPARATION, make_series, seed_franchise};
    use super::*;
    use crate::models::{local_metadata, series};

    const VARYG: &str = "BLEACH Thousand Year Blood War S01E42 SON OF DARKNESS REPACK 1080p CR WEB-DL AAC2.0 H.264-VARYG";

    /// The entry's episode for `S{season}E{first}`, in a run to `last`.
    async fn own_episode(id: i64, season: i32, first: i32, last: i32) -> Option<i32> {
        let placements = anibridge::tvdb_placements(id).await;
        let tags = later_season(&placements, season, first, last)?;
        assert_eq!(tags.season, season);
        Some(first - tags.prior)
    }

    #[tokio::test]
    async fn a_later_season_of_one_entry_starts_where_the_mappings_say() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_mappings_for_tests(ONE_ENTRY_SHOWS).await;
        for (id, season, first, last, own) in [
            (ONE_PIECE, 23, 1, 1, 1156),
            (ONE_PIECE, 23, 25, 25, 1180),
            (ONE_PIECE, 22, 1, 70, 1086),
            (ONE_PIECE, 10, 1, 1, 196),
            (DRAGON_BALL, 3, 1, 1, 29),
            (NARUTO, 4, 1, 1, 132),
            (NARUTO, 4, 1, 48, 132),
            (SHIPPUDEN, 2, 5, 5, 37),
            (HUNTER_2011, 2, 18, 41, 76),
            (HUNTER_2011, 2, 1, 78, 59),
        ] {
            assert_eq!(
                own_episode(id, season, first, last).await,
                Some(own),
                "{id} S{season:02}E{first:02} to {last}"
            );
        }
    }

    #[tokio::test]
    async fn a_tag_that_can_mean_something_else_is_no_later_season() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_mappings_for_tests(ONE_ENTRY_SHOWS).await;
        for (id, season, first, last) in [
            // The entry's first season.
            (ONE_PIECE, 1, 5, 5),
            // The show's own number behind a season, TVDB's or not.
            (ONE_PIECE, 21, 1050, 1050),
            (ONE_PIECE, 23, 1156, 1156),
            (ONE_PIECE, 31, 1156, 1156),
            // Its own number and TVDB's both.
            (HUNTER_2011, 2, 63, 63),
            (ONE_PIECE, 2, 9, 22),
            // Past the season's end.
            (DRAGON_BALL, 3, 28, 41),
            // Where the mappings disagree with themselves.
            (ONE_PIECE, 9, 1, 1),
            (ONE_PIECE, 15, 1, 1),
            (ONE_PIECE, 0, 39, 39),
        ] {
            assert_eq!(
                own_episode(id, season, first, last).await,
                None,
                "{id} S{season:02}E{first:02} to {last}"
            );
        }
    }

    /// The numbering of a download for the show `id`, with its files
    /// tagged `S{season}`.
    async fn one_entry_tags(
        db: &SqlitePool,
        series_id: i64,
        title: &str,
        files: &[String],
        grab: Grab<'_>,
    ) -> Option<TagSeason> {
        let numbering = numbering_in(db, series_id, title, files, grab).await;
        let season = media::parse_file_path(&files[0]).unwrap().season.unwrap();
        let prior = numbering.expect("the files can be read").tag_prior(season);
        prior.map(|prior| TagSeason { season, prior })
    }

    #[tokio::test]
    async fn a_download_of_a_later_season_of_one_entry_is_read_as_the_entrys() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "ONE PIECE").await;
        make_one_entry_show(&db, series_id, ONE_PIECE, "ONE PIECE", None).await;
        let title = "[AnoZu] One Piece S23E01 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264";
        let tags = |files, grab| one_entry_tags(&db, series_id, title, files, grab);
        let elbaph = Some(TagSeason {
            season: 23,
            prior: -1155,
        });

        let file = one(title);
        assert_eq!(tags(&file, Grab::One(&[1156])).await, elbaph);
        // Picked by hand for another episode.
        assert_eq!(tags(&file, Grab::One(&[1])).await, None);

        let season = |season: i32, numbers: std::ops::RangeInclusive<i32>| {
            numbers.map(move |n| format!("[Group] One Piece - S{season:02}E{n:02} (1080p).mkv"))
        };
        let read = async |files: Vec<String>| {
            let numbering = numbering_in(&db, series_id, title, &files, Grab::Pack).await?;
            Some([21, 22, 23].map(|season| numbering.tag_prior(season)))
        };
        let wano = season(22, 1..=70);
        assert_eq!(
            read(wano.clone().collect()).await,
            Some([None, Some(-1085), None])
        );
        // A part of a season, and one still airing, could be any site's.
        assert_eq!(read(season(22, 9..=20).collect()).await, None);
        assert_eq!(read(season(23, 1..=10).collect()).await, None);
        let parts = season(22, 69..=70).chain(season(23, 1..=2));
        assert_eq!(read(parts.collect()).await, None);
        // Each of two seasons has its own start.
        let two = season(21, 1..=194).chain(wano);
        assert_eq!(
            read(two.collect()).await,
            Some([Some(-891), Some(-1085), None])
        );

        sqlx::query("UPDATE series SET episode_numbering = 'anilist' WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(tags(&file, Grab::One(&[1156])).await, None);
    }

    /// How a single release of the show `id` is read, by the entry's episode
    /// for the number in its tag: `None` when it can't be.
    async fn single_of(show: (i64, &str, i32), title: &str, posted: Option<&str>) -> Option<i32> {
        single_in(show, title, posted, &[]).await
    }

    /// [`single_of`] in a `folder` other downloads share.
    async fn single_in(
        (id, name, before): (i64, &str, i32),
        title: &str,
        posted: Option<&str>,
        folder: &[String],
    ) -> Option<i32> {
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, name).await;
        fixtures::make_one_entry_show(&db, series_id, id, name, None).await;
        fixtures::seed_episodes(&db, series_id, id).await;
        sqlx::query("UPDATE series SET cumulative_prior_episodes = ? WHERE id = ?")
            .bind(before)
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        let files = one(title);
        let release = Release {
            title,
            files: &files,
            whole_list: folder,
            listed: &[],
            claimed: &[],
            posted: posted.and_then(crate::services::datetime::parse_date),
            is_batch: false,
            left_over: false,
        };
        let numbering = numbering_for(&db, &row, None, &release).await?;
        let anchors = grab_commit::series_anchors(&row);
        let span = media::parse_file_path_for(&files[0], &anchors).unwrap();
        Some(span.first - numbering.file_offset(numbering.season_of(&span), span.first))
    }

    /// A season number is every site's own. Crunchyroll's `S14E16` is a
    /// recap of 2024, and TVDB's is episode 497.
    #[tokio::test]
    async fn a_later_seasons_tag_needs_the_title_or_the_day_to_agree() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let one_piece = (ONE_PIECE, "ONE PIECE", 0);
        let shippuden = (SHIPPUDEN, "Naruto: Shippuden", 220);
        let recap = "One Piece S14E16 Unwavering Justice The Navys Proud Log 1080p CR WEB-DL.AAC2.0 H 264-VARYG (Multi-Subs)";
        let dub = "[Yameii] ONE PIECE - S23E01 [English Dub] [CR WEB-DL 720p H264 AAC] [ACF8D8C0]";
        let sub = "One.Piece.S22E27.1080p.CR.WEB-DL.AAC2.0.H.264-NanDesuKa";
        for (show, title, posted, expected) in [
            (one_piece, recap, Some("2024-09-29"), None),
            (one_piece, recap, None, None),
            // The day alone would fit: the title names another episode.
            (one_piece, recap, Some("2011-05-08"), None),
            (
                one_piece,
                "[Group] One Piece S14E16 (1080p)",
                Some("2024-09-29"),
                None,
            ),
            (one_piece, sub, Some("2024-07-13"), Some(1112)),
            (one_piece, sub, Some("2024-10-20"), None),
            (one_piece, sub, Some("2024-07-01"), None),
            (one_piece, sub, None, None),
            // A dub comes long after.
            (one_piece, dub, Some("2026-10-20"), Some(1156)),
            (
                one_piece,
                "[AnoZu] One Piece S23E01 REPACK 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264",
                Some("2026-10-27"),
                Some(1156),
            ),
            (one_piece, dub, Some("2029-01-01"), None),
            (
                (DRAGON_BALL_SUPER, "Dragon Ball Super", 444),
                "DRAGON BALL SUPER S02 E03 - Pan is Born",
                None,
                Some(17),
            ),
            (
                (NARUTO, "Naruto", 0),
                "Naruto (2002) - S04E01 - For a Friend [DVD-480p][Opus 2.0][AV1]-BlackRabbit",
                None,
                Some(132),
            ),
            // Its number is no episode of a series that counts on from
            // others either.
            (
                shippuden,
                "[Group] Naruto Shippuden - S02E05 (480p)",
                None,
                None,
            ),
            // Past the season's end, and short of the entry's own numbers.
            (
                shippuden,
                "[Group] Naruto Shippuden - S02E25 (480p)",
                None,
                None,
            ),
            (
                one_piece,
                "[Group] One Piece S23E1156 (1080p)",
                None,
                Some(1156),
            ),
        ] {
            assert_eq!(
                single_of(show, title, posted).await,
                expected,
                "{title} posted {posted:?}"
            );
        }
    }

    /// Usenet jobs can share a folder. Other episodes of the season there
    /// are no part of this one's release.
    #[tokio::test]
    async fn other_downloads_beside_an_episode_do_not_make_it_a_pack() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let release =
            |n: i32| format!("One.Piece.S22E{n:02}.1080p.CR.WEB-DL.AAC2.0.H.264-NanDesuKa");
        let folder: Vec<String> = [27, 28, 30].map(|n| release(n) + ".mkv").into();
        let show = (ONE_PIECE, "ONE PIECE", 0);
        let read = single_in(show, &release(27), Some("2024-07-13"), &folder).await;
        assert_eq!(read, Some(1112));
    }

    /// The names the packs of one season have, by the numbers in their tags.
    fn season_files<'a>(
        numbers: std::ops::RangeInclusive<i32>,
        name: impl Fn(i32) -> String + 'a,
    ) -> Vec<String> {
        numbers.map(|n| format!("{}.mkv", name(n))).collect()
    }

    /// Some groups number their packs by another site's seasons, and say so
    /// with the show's own number or the episodes' titles.
    #[tokio::test]
    async fn a_packs_own_numbers_and_titles_say_which_season_it_is() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let sabaody = |n: i32| {
            format!(
                "[A&C] One Piece S11E{n:02} ({:04}) (WEB HEVC 1080p) [Multi-Audio-Subs]",
                n + 381
            )
        };
        let dark = |n: i32| {
            format!(
                "Yu Yu Hakusho (1992) - S02E{n:02} ({:03}) 1080p.Bluray.AV1.Opus.5.1.Dual Audio-B0NES",
                n + 25
            )
        };
        let bare = |n: i32| format!("[Group] Yu Yu Hakusho - S02E{n:02} (1080p)");
        let box_set = [
            "Kakashi Hatake, the Hokage",
            "Prophecy of the Great Lord Elder",
            "Storage",
            "The Five Kage's Decision",
            "The Young Man and the Ocean",
            "The Ninja of Benisu",
        ];
        let box_set: Vec<String> = (1..)
            .zip(box_set)
            .map(|(n, title)| format!("S11E{n:02} - {title}.mkv"))
            .collect();
        let one_piece = (ONE_PIECE, "ONE PIECE", None, 0, 11);
        let shippuden = (SHIPPUDEN, "Naruto: Shippuden", Some(500), 220, 11);
        let hakusho = (YU_YU_HAKUSHO, "Yu Yu Hakusho", Some(112), 0, 2);
        let mixed: Vec<String> = [sabaody(1), "[A&C] One Piece S11E02 (0390)".to_string()]
            .map(|name| format!("{name}.mkv"))
            .into();
        for (show, whole, ticked, expected) in [
            // TVDB's season 11 starts at 227, and the names say 382.
            (one_piece, season_files(1..=26, sabaody), 0..26, Some(-381)),
            (one_piece, mixed, 0..2, None),
            // One file ticked of a season, with its own number and without.
            (hakusho, season_files(1..=41, dark), 26..27, Some(-25)),
            (hakusho, season_files(1..=41, bare), 26..27, Some(-25)),
            (hakusho, season_files(1..=30, bare), 2..3, None),
            // The titles are those of 219 on. TVDB's season starts at 223.
            (shippuden, box_set, 0..6, None),
        ] {
            let (id, name, episodes, before, season) = show;
            let db = crate::test_support::in_memory_pool().await;
            let series_id = crate::test_support::seed_series(&db, 1, name).await;
            make_one_entry_show(&db, series_id, id, name, episodes).await;
            seed_episodes(&db, series_id, id).await;
            sqlx::query("UPDATE series SET cumulative_prior_episodes = ? WHERE id = ?")
                .bind(before)
                .bind(series_id)
                .execute(&db)
                .await
                .unwrap();
            let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
            let release = Release {
                title: "Show Title (1080p)",
                files: &whole[ticked],
                whole_list: &whole,
                listed: &whole,
                claimed: &[],
                posted: None,
                is_batch: true,
                left_over: false,
            };
            let numbering = numbering_for(&db, &row, None, &release).await;
            assert_eq!(
                numbering.and_then(|n| n.tag_prior(season)),
                expected,
                "{:?}",
                whole.first()
            );
        }
    }

    /// One show of [`fixtures::ONE_ENTRY_SHOWS`] with another entry of its
    /// franchise beside it, as a refresh caches them: `(id, name, episodes,
    /// year)`, then the other's names and its relation.
    async fn one_entry_show_beside(
        db: &SqlitePool,
        (id, name, episodes, year): (i64, &str, i32, i32),
        other: (i64, &str, &str, i32, i32),
        relation: &str,
    ) -> i64 {
        let series_id = crate::test_support::seed_series(db, 1, name).await;
        super::fixtures::make_one_entry_show(db, series_id, id, name, Some(episodes)).await;
        let mut show = super::fixtures::detail(SEPARATION);
        (show.id, show.episodes) = (id, Some(episodes));
        (show.title_romaji, show.title_english) = (name.to_string(), name.to_string());
        (show.season_year, show.end_year) = (Some(year), None);
        show.relations.truncate(1);
        let beside = &mut show.relations[0];
        (beside.id, beside.episodes, beside.season_year) = (other.0, Some(other.3), Some(other.4));
        (beside.title_romaji, beside.title_english) = (other.1.to_string(), other.2.to_string());
        beside.relation_type = relation.to_string();
        metadata_cache::upsert(db, series_id, id, None, &show)
            .await
            .unwrap();
        local_metadata::replace_relations_for_provider(db, id, &show)
            .await
            .unwrap();
        series_id
    }

    /// ADN's third season is AniList's 2012 and 2015 entries, which the
    /// release says. TVDB's third is a part of the first one. A bare `S03`
    /// is as likely the entry AniList titles "Season 3".
    #[tokio::test]
    async fn a_streaming_sites_season_named_for_another_entry_is_not_this_ones() {
        use super::fixtures::GINTAMA;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let first = (GINTAMA, "Gintama", 201, 2006);
        let third = (20996, "Gintama°", "Gintama Season 3", 51, 2015);
        let series_id = one_entry_show_beside(&db, first, third, "SEQUEL").await;
        let files: Vec<String> = (1..=51)
            .map(|n| {
                format!(
                    "Gintama S03E{n:02} SUBFRENCH 1080p ADN WEB-DL AAC2.0 x264-Tsundere-Raws.mkv"
                )
            })
            .collect();
        for (title, expected) in [
            (
                "Gintama S03 SUBFRENCH 1080p ADN WEB-DL AAC2.0 x264-Tsundere-Raws (VOSTFR, Kintama, Gintama Enchousen, Gintama' (2012), Gintama' Overdrive, Gintama Season 3)",
                None,
            ),
            ("[Group] Gintama S03 (1080p)", None),
            ("[Group] Gintama - S03E01-E51 (1080p)", Some(-99)),
        ] {
            let read = numbering_in(&db, series_id, title, &files, Grab::Pack).await;
            assert_eq!(
                read.and_then(|numbering| numbering.tag_prior(3)),
                expected,
                "{title}"
            );
            assert_eq!(read.is_some(), expected.is_some(), "{title}");
        }
    }

    /// The 2011 series, whose name but for the year is the 1999 one's.
    #[tokio::test]
    async fn a_remake_told_by_its_year_is_not_the_show_before_it() {
        use super::fixtures::HUNTER_2011;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let remake = (HUNTER_2011, "Hunter x Hunter (2011)", 148, 2011);
        let original = (136, "HUNTER×HUNTER", "Hunter x Hunter", 62, 1999);
        let series_id = one_entry_show_beside(&db, remake, original, "ALTERNATIVE").await;
        let files: Vec<String> = (1..=12)
            .map(|n| format!("[Group] Hunter x Hunter (2011) - S03E{n:02} (1080p).mkv"))
            .collect();
        for title in [
            "[ZigZag] Hunter X Hunter (2011) S03 [1080p NF WEB-DL] [Multi-Dub] [Multi-Sub]",
            "[BlackRabbit] Hunter x Hunter (2011) - S03 [Bluray-1080p][Opus 2.0][Dual Audio][AV1]",
        ] {
            assert_eq!(
                one_entry_tags(&db, series_id, title, &files, Grab::Pack).await,
                Some(TagSeason {
                    season: 3,
                    prior: -136,
                }),
                "{title}"
            );
        }
    }

    /// The TVDB season `release`'s tags count on in for the cour `id`, or
    /// `None` when its files can't be read.
    async fn season(id: i64, title: &str, files: &[String], grab: Grab<'_>) -> Option<i32> {
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        make_series(&db, series_id, id).await;
        seed_franchise(&db).await;
        season_in(&db, series_id, title, files, grab).await
    }

    async fn season_in(
        db: &SqlitePool,
        series_id: i64,
        title: &str,
        files: &[String],
        grab: Grab<'_>,
    ) -> Option<i32> {
        numbering_in(db, series_id, title, files, grab)
            .await
            .map(counting_season)
    }

    /// The first season whose tags count on.
    fn counting_season(numbering: Numbering) -> i32 {
        (1..=17)
            .find(|season| numbering.tag_counts_on(*season))
            .unwrap()
    }

    enum Grab<'a> {
        One(&'a [i32]),
        Pack,
    }

    async fn numbering_in(
        db: &SqlitePool,
        series_id: i64,
        title: &str,
        files: &[String],
        grab: Grab<'_>,
    ) -> Option<Numbering> {
        let row = series::get_by_id(db, series_id).await.unwrap().unwrap();
        let (claimed, is_batch) = match grab {
            Grab::One(claimed) => (claimed, false),
            Grab::Pack => (&[][..], true),
        };
        let release = Release {
            title,
            files,
            whole_list: &[],
            listed: files,
            claimed,
            posted: None,
            is_batch,
            left_over: false,
        };
        numbering_for(db, &row, None, &release).await
    }

    /// TVDB lists a show's films and OVAs together as season 0, wherever they
    /// start. Only a whole run says which episode each file is.
    #[tokio::test]
    async fn an_entrys_whole_run_of_specials_counts_from_its_first() {
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::clear_cache_for_tests().await;
        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        let named = |numbers: &[i32]| -> Vec<String> {
            let name = |n: &i32| format!("Show Title - S00E{n:02} [BD 1080p].mkv");
            numbers.iter().map(name).collect()
        };
        for (format, episodes, files, whole_list, expected) in [
            ("MOVIE", Some(1), &[8][..], &[][..], Some(7)),
            ("MOVIE", None, &[8], &[], Some(7)),
            ("ONA", Some(3), &[18, 19, 20], &[], Some(17)),
            // One ticked of the run, and one of two for a film.
            ("ONA", Some(3), &[19], &[18, 19, 20], Some(17)),
            ("MOVIE", Some(1), &[9], &[8, 9], Some(8)),
            // A gap, a part of the run, more than the run.
            ("OVA", Some(3), &[7, 12, 13], &[], None),
            ("ONA", Some(3), &[19], &[], None),
            ("MOVIE", Some(1), &[8, 9], &[8, 9], None),
            // It counts from 1 already, or its specials are no episodes.
            ("OVA", Some(3), &[1, 2, 3], &[], None),
            ("TV", Some(1), &[8], &[], None),
        ] {
            sqlx::query("UPDATE series SET format = ?, episodes = ? WHERE id = ?")
                .bind(format)
                .bind(episodes)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
            let row = series::get_by_id(&db, id).await.unwrap().unwrap();
            let mut detail = crate::test_support::finished_detail(1, "Show Title", "Show Title", 1);
            (detail.format, detail.episodes) = (format.to_string(), episodes);
            let (files, whole_list) = (named(files), named(whole_list));
            let release = Release {
                title: "Show Title S00 [BD 1080p]",
                files: &files,
                whole_list: &whole_list,
                listed: &[],
                claimed: &[],
                posted: None,
                is_batch: true,
                left_over: false,
            };
            let read = |release| numbering_for(&db, &row, Some(&detail), release);
            let numbering = read(&release).await.unwrap();
            assert_eq!(numbering.tag_prior(0), expected, "{format} {files:?}");
            // One file that others left could be anything's.
            let left = Release {
                left_over: true,
                ..release
            };
            let numbering = read(&left).await.unwrap();
            let expected = expected.filter(|_| format != "MOVIE");
            assert_eq!(numbering.tag_prior(0), expected, "{format} {files:?} left");
            // No detail cached: whose they are isn't known.
            let numbering = numbering_for(&db, &row, None, &release).await.unwrap();
            assert_eq!(numbering.tag_prior(0), None, "{format} {files:?} uncached");
        }
    }

    fn pack(show: &str, numbers: std::ops::RangeInclusive<i32>) -> Vec<String> {
        numbers
            .map(|n| format!("[Group] {show} - S01E{n:02} (BD 1080p).mkv"))
            .collect()
    }

    /// The numbering of the `ticked` files of a pack that holds `list`.
    async fn ticked(
        db: &SqlitePool,
        series_id: i64,
        title: &str,
        list: &[String],
        ticked: &[String],
    ) -> Option<Numbering> {
        let row = series::get_by_id(db, series_id).await.unwrap().unwrap();
        let release = Release {
            title,
            files: ticked,
            whole_list: list,
            listed: list,
            claimed: &[],
            posted: None,
            is_batch: true,
            left_over: false,
        };
        numbering_for(db, &row, None, &release).await
    }

    #[tokio::test]
    async fn a_later_season_ticked_in_part_starts_where_all_of_it_does() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        let files = |season: i32, numbers: std::ops::RangeInclusive<i32>| -> Vec<String> {
            numbers
                .map(|n| format!("[Group] Show Title - S{season:02}E{n:02} (BD 1080p).mkv"))
                .collect()
        };
        let title = "[Group] Show Title (BD 1080p)";
        make_one_entry_show(&db, series_id, HUNTER_2011, "Show Title", Some(148)).await;
        let three_seasons = [files(1, 1..=58), files(2, 1..=78), files(3, 1..=12)].concat();
        for (list, numbers) in [
            (files(2, 1..=78), 63..=78),
            (files(2, 1..=78), 70..=70),
            // The other seasons beside it say nothing of it.
            (three_seasons, 63..=78),
        ] {
            let read = ticked(&db, series_id, title, &list, &files(2, numbers.clone())).await;
            assert_eq!(read.unwrap().tag_prior(2), Some(-58), "{numbers:?}");
        }
        // Nothing beside them starts the season any lower.
        let tail = files(2, 63..=78);
        let read = ticked(&db, series_id, title, &tail, &tail).await;
        assert_eq!(read.unwrap().tag_prior(2), None);
        // The list itself is a part of the season, as any site can cut one.
        let list = files(2, 42..=65);
        let read = ticked(&db, series_id, title, &list, &files(2, 59..=65)).await;
        assert_eq!(read, None);
        // Netflix's season 2, by a grab that doesn't say it is a pack's.
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        let list = files(2, 1..=12);
        let release = Release {
            title: "[Group] Show Title (WEB 1080p)",
            files: &list[..1],
            whole_list: &list,
            listed: &list,
            claimed: &[],
            posted: None,
            is_batch: false,
            left_over: false,
        };
        assert_eq!(numbering_for(&db, &row, None, &release).await, None);

        // 60 files in a season TVDB gives 48: no part of them is TVDB's.
        make_one_entry_show(&db, series_id, NARUTO, "Show Title", Some(220)).await;
        for numbers in [1..=10, 1..=48, 20..=20] {
            let part = files(2, numbers.clone());
            let read = ticked(&db, series_id, title, &files(2, 1..=60), &part).await;
            assert_eq!(read, None, "{numbers:?}");
        }
    }

    #[tokio::test]
    async fn a_season_ticked_in_part_counts_on_as_all_of_it_does() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let title = "[Group] BLEACH Thousand-Year Blood War (BD 1080p)";
        for (id, list, part, expected) in [
            // The earlier cours' files, some of each, and the cour's own.
            (CONFLICT, 1..=40, 1..=14, Some(1)),
            (CONFLICT, 1..=40, 5..=5, Some(1)),
            (CONFLICT, 1..=40, 20..=30, Some(1)),
            (CONFLICT, 1..=40, 27..=30, Some(1)),
            (SEPARATION, 1..=40, 1..=13, Some(1)),
            // Nothing says what this list counts from, nor any part of it.
            (SEPARATION, 1..=20, 1..=13, None),
            (SEPARATION, 1..=20, 17..=20, None),
        ] {
            let db = crate::test_support::in_memory_pool().await;
            let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
            make_series(&db, series_id, id).await;
            seed_franchise(&db).await;
            let list = pack(TYBW_NAME, list);
            let read = ticked(&db, series_id, title, &list, &pack(TYBW_NAME, part.clone())).await;
            assert_eq!(
                read.map(counting_season),
                expected,
                "{part:?} of {}",
                list.len()
            );
        }
    }

    /// Each season of a pack is read by itself. One with more or fewer files
    /// than TVDB has is not, and neither is any after one that ends elsewhere.
    #[tokio::test]
    async fn each_season_of_a_pack_is_read_by_itself() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        make_one_entry_show(&db, series_id, HUNTER_2011, "Show Title", Some(148)).await;
        let title = "[Group] Show Title (BD 1080p)";
        for (lasts, expected) in [
            ([58, 78, 12], [Some(0), Some(-58), Some(-136)]),
            ([58, 78, 5], [Some(0), Some(-58), None]),
            ([58, 70, 12], [Some(0), None, None]),
            ([26, 12, 5], [Some(0), None, None]),
            ([58, 78, 13], [Some(0), Some(-58), None]),
            ([58, 79, 11], [Some(0), None, None]),
            ([59, 77, 12], [Some(0), None, None]),
        ] {
            let list: Vec<String> = (1..=3)
                .zip(lasts)
                .flat_map(|(season, last)| {
                    (1..=last).map(move |n| format!("Show Title - S{season:02}E{n:02}.mkv"))
                })
                .collect();
            for part in [&list[..], &list[..1], &list[list.len() - 1..]] {
                let numbering = ticked(&db, series_id, title, &list, part).await.unwrap();
                let read = [1, 2, 3].map(|season| {
                    let span = EpisodeSpan::single(Some(season), 1);
                    (!numbering.is_unread(&span)).then(|| numbering.tag_prior(season).unwrap_or(0))
                });
                assert_eq!(read, expected, "{lasts:?}");
            }
        }
    }

    /// AniList counts an episode 0 for both shows, so the season each starts
    /// with is one behind it. Its `E01` is no later episode for that.
    #[tokio::test]
    async fn the_season_an_entry_starts_with_does_not_start_inside_it() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        for (id, episodes, seasons, expected) in [
            (KIMI_NI_TODOKE_2, 13, &[(2, 12)][..], &[None][..]),
            (POKEMON_AG, 192, &[(6, 40)], &[None]),
            (POKEMON_AG, 192, &[(6, 40), (7, 52)], &[None, Some(-41)]),
        ] {
            make_one_entry_show(&db, series_id, id, "Show Title", Some(episodes)).await;
            let list: Vec<String> = seasons
                .iter()
                .flat_map(|(season, last)| {
                    (1..=*last).map(move |n| format!("Show Title - S{season:02}E{n:02}.mkv"))
                })
                .collect();
            let numbering = ticked(&db, series_id, "Show Title", &list, &list)
                .await
                .unwrap();
            for ((season, _), expected) in seasons.iter().zip(expected) {
                let span = EpisodeSpan::single(Some(*season), 1);
                assert!(!numbering.is_unread(&span), "{id} S{season:02}");
                assert_eq!(numbering.tag_prior(*season), *expected, "{id}");
            }
        }
    }

    /// Bleach's eleventh season has seven episodes and The Calamity ten.
    /// Beside a season that is known not to be the cour's, those seven are
    /// not either. TVDB's own season for the cour still is.
    #[tokio::test]
    async fn a_short_season_beside_one_of_another_entry_is_not_read_as_the_series() {
        use super::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let cour = crate::test_support::seed_series(&db, 1, "Show Title").await;
        make_series(&db, cour, CALAMITY).await;
        seed_franchise(&db).await;
        let run = |season: i32, numbers: std::ops::RangeInclusive<i32>| -> Vec<String> {
            numbers
                .map(|n| format!("Season {season:02}/Bleach - S{season:02}E{n:02}.mkv"))
                .collect()
        };
        let title = "[Group] Bleach (DVD 576p)";
        let earlier = [run(1, 1..=20), run(11, 1..=7)].concat();
        for part in [&earlier[..], &earlier[20..], &earlier[20..21]] {
            assert_eq!(ticked(&db, cour, title, &earlier, part).await, None);
        }
        let with_its_own = [earlier, run(17, 41..=50)].concat();
        let numbering = ticked(&db, cour, title, &with_its_own, &with_its_own)
            .await
            .unwrap();
        let unread = |season| {
            let span = EpisodeSpan::single(Some(season), 1);
            numbering.is_unread(&span) || numbering.leaves_out(season, &span)
        };
        assert_eq!([1, 11, 17].map(unread), [true, true, false]);
        assert_eq!(numbering.tag_prior(17), Some(40));

        // A season the mappings don't have, beside one they do.
        let show = crate::test_support::seed_series(&db, 2, "Show Title").await;
        make_one_entry_show(&db, show, HUNTER_2011, "Show Title", Some(148)).await;
        let list = [run(1, 1..=58), run(2, 1..=78), run(5, 1..=10)].concat();
        let numbering = ticked(&db, show, title, &list, &list).await.unwrap();
        let unread = |season| numbering.is_unread(&EpisodeSpan::single(Some(season), 1));
        assert_eq!([1, 2, 5].map(unread), [false, false, true]);
    }

    /// An airing cour's count only says what has aired, yet a list that runs
    /// well past it is the whole season's, whichever part of it is ticked.
    #[tokio::test]
    async fn an_airing_cours_list_counts_on_whichever_part_is_ticked() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        make_series(&db, series_id, SEPARATION).await;
        seed_franchise(&db).await;
        sqlx::query("UPDATE series SET episodes = NULL WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let mut airing = fixtures::detail(SEPARATION);
        (airing.episodes, airing.next_airing_episode) = (None, Some(9));
        metadata_cache::upsert(&db, series_id, SEPARATION, None, &airing)
            .await
            .unwrap();
        let title = "[Group] BLEACH Thousand-Year Blood War (1080p)";
        let list = pack(TYBW_NAME, 1..=22);
        for part in [&list[..], &list[..8], &list[13..]] {
            let read = ticked(&db, series_id, title, &list, part).await;
            assert_eq!(read.map(counting_season), Some(1), "{}", part.len());
        }
    }

    fn one(title: &str) -> Vec<String> {
        vec![format!("{title}.mkv")]
    }

    const TYBW_NAME: &str = "BLEACH Thousand-Year Blood War";

    #[tokio::test]
    async fn a_web_rip_that_numbers_the_cours_as_season_one_counts_on() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        assert_eq!(
            season(CALAMITY, VARYG, &one(VARYG), Grab::One(&[2])).await,
            Some(1)
        );
        // Recorded under the title's own number (a Search page grab).
        assert_eq!(
            season(CALAMITY, VARYG, &one(VARYG), Grab::One(&[42])).await,
            Some(1)
        );
        // TVDB's own season is read without any of this.
        let tvdb = "[Group] BLEACH Thousand-Year Blood War - S17E42 (1080p)";
        assert_eq!(
            season(CALAMITY, tvdb, &one(tvdb), Grab::One(&[2])).await,
            Some(17)
        );
    }

    /// One past a 13-episode cour's end may be a bundled extra: only the
    /// grab's own episode says it is the next cour's numbering.
    #[tokio::test]
    async fn a_number_just_past_the_end_needs_the_grab_to_say_so() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let title = "[Group] BLEACH Thousand-Year Blood War - S01E14 (1080p)";
        let files = one(title);
        assert_eq!(
            season(SEPARATION, title, &files, Grab::One(&[1])).await,
            Some(1)
        );
        for claimed in [&[14][..], &[], &[1, 14], &[5]] {
            assert_eq!(
                season(SEPARATION, title, &files, Grab::One(claimed)).await,
                Some(17),
                "{claimed:?}"
            );
        }
    }

    /// The first season's own `S01E14` is never the second cour's episode
    /// 1, whoever picked it and whatever the arithmetic says.
    #[tokio::test]
    async fn another_entrys_first_season_never_counts_on() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        for (id, title, claimed) in [
            (SEPARATION, "[Group] Bleach - S01E14 (DVD 480p)", 1),
            (SEPARATION, "[Group] Bleach - S01E20 (DVD 480p)", 7),
            (CALAMITY, "[Group] Bleach - S01E42 (DVD 480p)", 2),
        ] {
            assert_eq!(
                season(id, title, &one(title), Grab::One(&[claimed])).await,
                Some(17),
                "{title}"
            );
        }
        // The same as a pack: neither reading files it.
        assert_eq!(
            season(
                SEPARATION,
                "[Group] Bleach S01 (DVD 480p)",
                &pack("Bleach", 1..=20),
                Grab::Pack
            )
            .await,
            None
        );
    }

    /// "Show Title Season 2 Part 2": one name for every season, 12 episodes
    /// after 38 in the show and 13 in TVDB's season 2.
    async fn season_2_part_2(db: &SqlitePool) -> i64 {
        let series_id = crate::test_support::seed_series(db, 1, "Show Title").await;
        // (id, title, episodes, year), the target last.
        let entries = [
            (501, "Show Title", 25, 2016),
            (502, "Show Title Season 2", 13, 2020),
            (503, "Show Title Season 2 Part 2", 12, 2021),
        ];
        let related = |at: usize, relation: &str| {
            let mut entry = fixtures::detail(SEPARATION).relations.remove(0);
            (entry.id, entry.episodes) = (entries[at].0, Some(entries[at].2));
            entry.title_romaji = entries[at].1.to_string();
            entry.title_english = entries[at].1.to_string();
            entry.season_year = Some(entries[at].3);
            entry.relation_type = relation.to_string();
            entry
        };
        for (from, to, relation) in [
            (0, 1, "SEQUEL"),
            (1, 0, "PREQUEL"),
            (1, 2, "SEQUEL"),
            (2, 1, "PREQUEL"),
        ] {
            sqlx::query(
                "INSERT INTO provider_relations_cache \
                 (provider_id, related_provider_id, title_romaji, title_english, format, \
                  status, episodes, relation_type, season_year, media_type) \
                 VALUES (?, ?, ?, ?, 'TV', 'FINISHED', ?, ?, ?, 'ANIME')",
            )
            .bind(entries[from].0)
            .bind(entries[to].0)
            .bind(entries[to].1)
            .bind(entries[to].1)
            .bind(entries[to].2)
            .bind(relation)
            .bind(entries[to].3)
            .execute(db)
            .await
            .unwrap();
        }
        crate::services::anibridge::seed_tvdb_placements_for_tests(&[
            (501, 900, 1, Some(0)),
            (502, 900, 2, Some(0)),
            (503, 900, 2, Some(13)),
        ])
        .await;
        let mut target = fixtures::detail(SEPARATION);
        (target.id, target.episodes) = (503, Some(12));
        target.title_romaji = entries[2].1.to_string();
        target.title_english = entries[2].1.to_string();
        target.relations = vec![related(1, "PREQUEL")];
        sqlx::query(
            "UPDATE series SET anilist_id = 503, title_romaji = ?, title_english = ?, \
             format = 'TV', status = 'FINISHED', episodes = 12, cumulative_prior_episodes = 38, \
             cumulative_offset_source = 'rule', cumulative_offset_season = 2, \
             cumulative_offset_season_prior = 13 WHERE id = ?",
        )
        .bind(entries[2].1)
        .bind(entries[2].1)
        .bind(series_id)
        .execute(db)
        .await
        .unwrap();
        metadata_cache::upsert(db, series_id, 503, None, &target)
            .await
            .unwrap();
        series_id
    }

    /// Three entries that share one name and differ by season alone: the
    /// first season's own files are never the second season's second cour.
    #[tokio::test]
    async fn a_name_every_season_shares_never_counts_on() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let series_id = season_2_part_2(&db).await;

        for (number, claimed) in [(14, 1), (20, 7), (25, 12)] {
            let title = format!("[Group] Show Title - S01E{number} (1080p)");
            assert_eq!(
                season_in(&db, series_id, &title, &one(&title), Grab::One(&[claimed])).await,
                Some(2),
                "{title}"
            );
        }
        for numbers in [1..=25, 14..=25] {
            let title = "[Group] Show Title S01 (BD 1080p)";
            let files = pack("Show Title", numbers.clone());
            assert_eq!(
                season_in(&db, series_id, title, &files, Grab::Pack).await,
                None,
                "{numbers:?}"
            );
        }
    }

    /// Whether the markers of `numbers` (`S2 - 14`) count as tags for
    /// [`season_2_part_2`]; `None` when its files can't be read.
    async fn marks(
        db: &SqlitePool,
        series_id: i64,
        title: &str,
        numbers: impl IntoIterator<Item = i32>,
        grab: Grab<'_>,
    ) -> Option<bool> {
        let files: Vec<String> = numbers
            .into_iter()
            .map(|n| format!("[Group] Show Title S2 - {n:02} (1080p).mkv"))
            .collect();
        numbering_in(db, series_id, title, &files, grab)
            .await
            .map(|numbering| numbering.marks_are_tags)
    }

    /// `S2 - 15` is read as `S02E15` when the grab is for that episode, or
    /// when the number can't be the series' own.
    #[tokio::test]
    async fn a_marker_counts_on_when_the_grab_or_the_number_says_so() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let id = season_2_part_2(&db).await;
        let marked = "[Group] Show Title S2 - 15 (1080p)";
        for (title, number, claimed, expected) in [
            (marked, 15, &[2][..], true),
            // Recorded under the title's own number, and not at all.
            (marked, 15, &[15], true),
            (marked, 15, &[], true),
            ("[Group] Show Title S02E15 (1080p)", 15, &[], true),
            // The cour counted from 1, and Part 1's last.
            (marked, 5, &[5], false),
            (marked, 13, &[13], false),
            // Past the whole season, and counted through the show.
            (marked, 26, &[], false),
            (marked, 40, &[2], false),
        ] {
            assert_eq!(
                marks(&db, id, title, [number], Grab::One(claimed)).await,
                Some(expected),
                "{title}: {number} for {claimed:?}"
            );
        }
        for (numbers, expected) in [
            (1..=25, true),
            (14..=25, true),
            (14..=15, true),
            (1..=20, true),
            (1..=26, true),
            // The cour from 1 with bundled extras, and a run no season
            // of this length holds.
            (1..=12, false),
            (1..=15, false),
            (1..=40, false),
        ] {
            assert_eq!(
                marks(&db, id, "Show Title S2", numbers.clone(), Grab::Pack).await,
                Some(expected),
                "{numbers:?}"
            );
        }

        // With no count the grab's word still settles it, the number's not.
        sqlx::query("UPDATE series SET episodes = NULL WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("DELETE FROM series_metadata_cache")
            .execute(&db)
            .await
            .unwrap();
        for (claimed, expected) in [(&[2][..], true), (&[15], false)] {
            assert_eq!(
                marks(&db, id, marked, [15], Grab::One(claimed)).await,
                Some(expected),
                "{claimed:?}"
            );
        }
    }

    /// Only a bare number behind the season's own marker counts, and only
    /// when every file is named so.
    #[tokio::test]
    async fn another_marker_or_none_never_counts_on() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let id = season_2_part_2(&db).await;
        for names in [
            &["S1 - 15"][..],
            &["S3 - 15"],
            &["- 15"],
            &["S02E15"],
            &["Part 2 S2 - 15"],
            &["S2 - 15", "- 16"],
        ] {
            let files: Vec<String> = names
                .iter()
                .map(|name| format!("[Group] Show Title {name} (1080p).mkv"))
                .collect();
            let numbering = numbering_in(&db, id, "Show Title", &files, Grab::One(&[2, 3])).await;
            assert!(!numbering.unwrap().marks_are_tags, "{names:?}");
        }
    }

    /// A pack past the end whose franchise is not known can be another
    /// season's by the group's count, so none of it is filed, unless each of
    /// its numbers, read bare, counts on by as many anyway.
    #[tokio::test]
    async fn a_marked_pack_nothing_can_place_is_not_read() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let id = season_2_part_2(&db).await;
        sqlx::query("DELETE FROM provider_relations_cache")
            .execute(&db)
            .await
            .unwrap();
        for numbers in [1..=25, 14..=25] {
            assert_eq!(
                marks(&db, id, "Show Title S2", numbers.clone(), Grab::Pack).await,
                None,
                "{numbers:?}"
            );
        }
        sqlx::query("UPDATE series SET cumulative_prior_episodes = 13 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            marks(&db, id, "Show Title S2", 14..=25, Grab::Pack).await,
            Some(false)
        );
        // The whole season holds numbers that read as the cour's own too.
        assert_eq!(
            marks(&db, id, "Show Title S2", 1..=25, Grab::Pack).await,
            None
        );
    }

    #[tokio::test]
    async fn a_marked_season_ticked_in_part_is_read_by_all_of_it() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let id = season_2_part_2(&db).await;
        let files = |numbers: std::ops::RangeInclusive<i32>| -> Vec<String> {
            numbers
                .map(|n| format!("[Group] Show Title S2 - {n:02} (1080p).mkv"))
                .collect()
        };
        let whole = files(1..=25);
        let marks = async |numbers| {
            let read = ticked(&db, id, "Show Title S2", &whole, &files(numbers)).await;
            read.map(|numbering| numbering.marks_are_tags)
        };
        // Part 1's files, and Part 2's.
        assert_eq!(marks(1..=12).await, Some(true));
        assert_eq!(marks(14..=15).await, Some(true));

        // With the franchise unknown nothing places the season, or any part
        // of it.
        sqlx::query("DELETE FROM provider_relations_cache")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE series SET cumulative_prior_episodes = 13 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(marks(1..=12).await, None);
        assert_eq!(marks(14..=25).await, None);
    }

    /// `identify` presumes the target, so without the entries to compare
    /// it with its word is worth nothing.
    #[tokio::test]
    async fn nothing_counts_on_until_the_franchise_is_known() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        make_series(&db, series_id, CALAMITY).await;
        let grab = || Grab::One(&[2]);
        assert_eq!(
            season_in(&db, series_id, VARYG, &one(VARYG), grab()).await,
            Some(17)
        );
        seed_franchise(&db).await;
        assert_eq!(
            season_in(&db, series_id, VARYG, &one(VARYG), grab()).await,
            Some(1)
        );
        // AniList numbering chosen: every tag counts within its season.
        sqlx::query("UPDATE series SET episode_numbering = 'anilist' WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            numbering_in(&db, series_id, VARYG, &one(VARYG), grab()).await,
            Some(Numbering {
                offset: 40,
                own_count: Some(10),
                ..Numbering::relative()
            })
        );
    }

    /// An entry as its row and the mappings hold it.
    struct Entry {
        title: &'static str,
        /// 0 when it is not known.
        episodes: i32,
        offset: i32,
        /// The TVDB season it starts part-way into, and the episodes before
        /// it there.
        starts_into: Option<(i32, i32)>,
        /// Its TVDB seasons in the mappings, its own episodes first.
        placed: &'static str,
    }

    /// `entry` as a library series.
    async fn in_library(entry: &Entry) -> (SqlitePool, Series) {
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 77, entry.title).await;
        sqlx::query(
            "UPDATE series SET title_romaji = title, title_english = title, format = 'TV', \
             episodes = ?, cumulative_prior_episodes = ?, cumulative_offset_known = 1, \
             cumulative_offset_source = 'walk', cumulative_offset_season = ?, \
             cumulative_offset_season_prior = ? WHERE id = ?",
        )
        .bind(entry.episodes)
        .bind(entry.offset)
        .bind(entry.starts_into.map(|(season, _)| season))
        .bind(entry.starts_into.map(|(_, prior)| prior))
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
        let mappings = format!(r#"{{"anilist:77": {{{}}}}}"#, entry.placed);
        crate::services::anibridge::seed_mappings_for_tests(&mappings).await;
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        (db, row)
    }

    /// The episode each file of the pack `listed` is for `row`.
    async fn episodes_in_pack(
        (db, row): &(SqlitePool, Series),
        listed: &[String],
    ) -> Vec<Vec<i32>> {
        let release = Release {
            title: "[Group] Show (1080p)",
            files: listed,
            whole_list: &[],
            listed,
            claimed: &[],
            posted: None,
            is_batch: true,
            left_over: false,
        };
        let numbering = numbering_for(db, row, None, &release).await.unwrap();
        let anchors = grab_commit::series_anchors(row);
        listed
            .iter()
            .map(|file| crate::handlers::grab::file_episodes_for(file, numbering, &anchors))
            .collect()
    }

    /// The files of a download that are another season's than `entry`.
    async fn left_out(entry: &Entry, listed: &[String]) -> Vec<String> {
        let (db, row) = in_library(entry).await;
        let anchors = grab_commit::series_anchors(&row);
        let numbering = Numbering {
            other_seasons: other_seasons(&db, &row, listed, &anchors).await,
            ..row.numbering()
        };
        listed
            .iter()
            .filter(|path| {
                let span = media::parse_file_path_for(path, &anchors).unwrap();
                is_another_seasons(&numbering, path, &span)
            })
            .cloned()
            .collect()
    }

    fn tagged(season: i32, numbers: std::ops::RangeInclusive<i32>) -> Vec<String> {
        numbers
            .map(|n| format!("[Group] Show - S{season:02}E{n:02}.mkv"))
            .collect()
    }

    /// Files with nothing but their folder to say the season.
    fn in_a_folder(season: i32, numbers: std::ops::RangeInclusive<i32>) -> Vec<String> {
        numbers
            .map(|n| format!("Season {season}/Show - {n:02}.mkv"))
            .collect()
    }

    /// Beside another season's files a tag names the show's season. Only one
    /// that is certain not to be the entry's is told apart: where groups and
    /// TVDB may count another way, two files for one episode stop an import,
    /// and leaving one of them out would let the wrong one through.
    #[tokio::test]
    async fn a_download_of_several_seasons_says_which_are_not_the_entrys() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let re_zero_2_2 = PART_2;
        let re_zero = Entry {
            title: "Re:ZERO -Starting Life in Another World-",
            episodes: 25,
            offset: 0,
            starts_into: None,
            placed: r#""tvdb_show:900:s1": {"1-25": "1-25"}"#,
        };
        // No season in its name.
        let ultra_romantic = Entry {
            title: "Kaguya-sama: Love is War -Ultra Romantic-",
            episodes: 13,
            offset: 24,
            starts_into: None,
            placed: r#""tvdb_show:900:s3": {"1-13": "1-13"}"#,
        };
        let spy_part_2 = Entry {
            title: "SPY x FAMILY Part 2",
            episodes: 13,
            offset: 12,
            starts_into: Some((1, 12)),
            placed: r#""tvdb_show:900:s1": {"1-13": "13-25"}"#,
        };
        // TVDB's season 17, whose cours releases also call S01 to S04.
        let blood_war = Entry {
            title: "BLEACH: Thousand-Year Blood War",
            episodes: 13,
            offset: 0,
            starts_into: None,
            placed: r#""tvdb_show:900:s17": {"1-13": "1-13"}"#,
        };
        // Groups that count Stardust Crusaders' two halves apart call it S04.
        let unbreakable = Entry {
            title: "JoJo's Bizarre Adventure: Diamond is Unbreakable",
            episodes: 39,
            offset: 74,
            starts_into: None,
            placed: r#""tvdb_show:900:s3": {"1-39": "1-39"}"#,
        };
        // The later half of TVDB's season 3, which no name of it gives.
        let later_half = Entry {
            title: "Show: The Northern King",
            episodes: 8,
            offset: 0,
            starts_into: Some((3, 13)),
            placed: r#""tvdb_show:900:s3": {"1-8": "14-21"}"#,
        };
        let shippuden = Entry {
            title: "Naruto: Shippuden",
            episodes: 500,
            offset: 220,
            starts_into: None,
            placed: r#""tvdb_show:900:s1": {"1-32": "1-32"}, "tvdb_show:900:s2": {"33-53": "1-21"}"#,
        };
        for (entry, held, expected) in [
            (&re_zero_2_2, &[(1, 25), (2, 25)][..], &[1][..]),
            (&re_zero_2_2, &[(1, 25), (2, 25), (3, 16)], &[1, 3]),
            (&re_zero_2_2, &[(1, 12)], &[]),
            (&re_zero_2_2, &[(2, 25)], &[]),
            (&re_zero, &[(1, 25), (2, 25)], &[2]),
            (&ultra_romantic, &[(1, 12), (2, 12), (3, 13)], &[1]),
            (&spy_part_2, &[(1, 25), (2, 12)], &[2]),
            // Its own episodes are `S02` here.
            (&spy_part_2, &[(1, 12), (2, 13)], &[]),
            (&blood_war, &[(1, 13), (2, 13)], &[]),
            (&unbreakable, &[(1, 26), (2, 24), (3, 24), (4, 39)], &[1]),
            (&later_half, &[(1, 13), (2, 14), (3, 21)], &[1, 2]),
            (&later_half, &[(1, 13), (2, 14), (3, 17)], &[1]),
            // Without its own episodes, season 2's would pass for them.
            (&later_half, &[(1, 13), (2, 14), (3, 13)], &[]),
            (&later_half, &[(1, 13), (3, 13)], &[1]),
            (&shippuden, &[(1, 32), (2, 21)], &[]),
        ] {
            let files = |season: i32| {
                let last = held.iter().find(|(s, _)| *s == season).unwrap().1;
                tagged(season, 1..=last)
            };
            let listed: Vec<String> = held.iter().flat_map(|(s, _)| files(*s)).collect();
            assert_eq!(
                left_out(entry, &listed).await,
                expected.iter().flat_map(|s| files(*s)).collect::<Vec<_>>(),
                "{}: {held:?}",
                entry.title
            );
        }
    }

    const LONG: Entry = Entry {
        title: "Show",
        episodes: 170,
        offset: 0,
        starts_into: None,
        placed: r#""tvdb_show:900:s1": {"1-170": "1-170"}"#,
    };

    /// Groups put one long entry in season folders and number straight
    /// through them, wherever TVDB begins its seasons. The next entry's
    /// folder starts over, or runs past the series' last episode.
    #[tokio::test]
    async fn a_folder_that_only_numbers_on_is_the_first_seasons_own() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let of = |episodes: i32| Entry { episodes, ..LONG };
        for (episodes, held, expected) in [
            (
                170,
                &[(1, 1..=51), (2, 52..=102), (3, 103..=170)][..],
                &[][..],
            ),
            // Season 1 is not in the download.
            (170, &[(2, 52..=102), (3, 103..=170)], &[]),
            // No count known.
            (0, &[(1, 1..=51), (2, 52..=102)], &[]),
            (0, &[(1, 1..=12), (2, 1..=12)], &[2]),
            (25, &[(1, 1..=25), (2, 1..=25)], &[2]),
            (25, &[(1, 1..=25), (2, 26..=50)], &[2]),
            (25, &[(1, 1..=13), (2, 14..=25), (3, 26..=37)], &[3]),
            // Season 3 numbers on from season 2, which is another entry's.
            (25, &[(1, 1..=25), (2, 1..=12), (3, 13..=24)], &[2, 3]),
            // A bundled OVA numbered on, and too many for that.
            (25, &[(1, 1..=13), (2, 14..=26)], &[]),
            (25, &[(1, 1..=13), (2, 14..=29)], &[2]),
        ] {
            let listed: Vec<String> = held
                .iter()
                .flat_map(|(season, numbers)| in_a_folder(*season, numbers.clone()))
                .collect();
            let theirs: Vec<String> = held
                .iter()
                .filter(|(season, _)| expected.contains(season))
                .flat_map(|(season, numbers)| in_a_folder(*season, numbers.clone()))
                .collect();
            assert_eq!(
                left_out(&of(episodes), &listed).await,
                theirs,
                "{episodes}: {held:?}"
            );
        }
        // One tag does not speak for the files beside it.
        let mut listed: Vec<String> = in_a_folder(1, 1..=51);
        listed.extend(in_a_folder(2, 52..=102));
        listed.push("Season 2/Show - S02E01.mkv".to_string());
        assert_eq!(left_out(&LONG, &listed).await, listed[102..]);
    }

    const PART_2: Entry = Entry {
        title: "Re:ZERO -Starting Life in Another World- Season 2 Part 2",
        episodes: 12,
        offset: 38,
        starts_into: Some((2, 13)),
        placed: r#""tvdb_show:900:s2": {"1-12": "14-25"}"#,
    };

    /// No episode for the first `before` files, then 1 to `count`.
    fn own_after(before: usize, count: i32) -> Vec<Vec<i32>> {
        let own = (1..=count).map(|n| vec![n]);
        std::iter::repeat_n(Vec::new(), before).chain(own).collect()
    }

    /// A whole season in a folder starts with an earlier part's episodes. Its
    /// `05` is not the later part's, and with the first season's files left
    /// out nothing else would stop an import of it.
    #[tokio::test]
    async fn a_season_folder_that_starts_with_an_earlier_part_is_not_the_later_ones() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let part_2 = in_library(&PART_2).await;
        let folders = [in_a_folder(1, 1..=25), in_a_folder(2, 1..=25)].concat();
        assert_eq!(episodes_in_pack(&part_2, &folders).await, own_after(50, 0));
        let tags_beside_it = [tagged(1, 1..=25), in_a_folder(2, 1..=25)].concat();
        assert_eq!(
            episodes_in_pack(&part_2, &tags_beside_it).await,
            own_after(50, 0)
        );
        // Numbered straight through the show, its own are `- 39` to `- 50`.
        let through = [in_a_folder(1, 1..=25), in_a_folder(2, 26..=50)].concat();
        assert_eq!(left_out(&PART_2, &through).await, through[..25]);

        // An extra in the folder says nothing of the tagged files.
        let mut with_an_extra = [tagged(1, 1..=25), tagged(2, 1..=25)].concat();
        with_an_extra.push("Season 2/Show Memory Snow - 01.mkv".to_string());
        let mut expected = own_after(38, 12);
        expected.push(Vec::new());
        assert_eq!(episodes_in_pack(&part_2, &with_an_extra).await, expected);

        // TVDB's season 1, whose numbers past the first part count on by as
        // many as the show's do.
        let spy_part_2 = Entry {
            title: "SPY x FAMILY Part 2",
            episodes: 13,
            offset: 12,
            starts_into: Some((1, 12)),
            placed: r#""tvdb_show:900:s1": {"1-13": "13-25"}"#,
        };
        let mut expected = own_after(12, 13);
        expected.resize(37, Vec::new());
        let folders = [in_a_folder(1, 1..=25), in_a_folder(2, 1..=12)].concat();
        let spy_part_2 = in_library(&spy_part_2).await;
        assert_eq!(episodes_in_pack(&spy_part_2, &folders).await, expected);
    }

    /// A split part's releases number it on from the part before, so its
    /// season's folder is read right by itself.
    #[tokio::test]
    async fn a_split_parts_own_folder_stays_its_own() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let steel_ball_run = Entry {
            title: "Steel Ball Run: JoJo's Bizarre Adventure 2nd - 3rd STAGE",
            episodes: 11,
            offset: 1,
            starts_into: Some((6, 1)),
            placed: r#""tvdb_show:900:s6": {"1-11": "2-12"}"#,
        };
        let (db, row) = in_library(&steel_ball_run).await;
        sqlx::query("UPDATE series SET cumulative_offset_source = 'split' WHERE id = ?")
            .bind(row.id)
            .execute(&db)
            .await
            .unwrap();
        let row = series::get_by_id(&db, row.id).await.unwrap().unwrap();
        let folders = [in_a_folder(5, 1..=39), in_a_folder(6, 1..=12)].concat();
        assert_eq!(
            episodes_in_pack(&(db, row), &folders).await,
            own_after(40, 11)
        );
    }

    /// Where a file could be an earlier part's or another season's and
    /// nothing says so, no season is left out: two files for one episode
    /// still stop the import.
    #[tokio::test]
    async fn no_season_is_left_out_where_the_own_one_is_not_certain() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let marked = |season: i32, last: i32| -> Vec<String> {
            (1..=last)
                .map(|n| format!("[Group] Show S{season} - {n:02}.mkv"))
                .collect()
        };
        // "Season 2" by its name and season 3 on TVDB.
        let tenjiku = Entry {
            title: "Tokyo Revengers Season 2 Part 2",
            episodes: 13,
            offset: 37,
            starts_into: None,
            placed: r#""tvdb_show:900:s3": {"1-13": "1-13"}"#,
        };
        let unplaced = Entry {
            starts_into: None,
            placed: r#""mal:77": {"1-12": "1-12"}"#,
            ..PART_2
        };
        // No name of it says that it is a later part.
        let not_on_record = Entry {
            title: "Show: The Northern King",
            episodes: 8,
            offset: 0,
            starts_into: None,
            placed: r#""tvdb_show:900:s3": {"1-8": "14-21"}"#,
        };
        for (entry, listed) in [
            // The season's first part alone, or the later one's own folder.
            (
                &PART_2,
                [in_a_folder(1, 1..=25), in_a_folder(2, 1..=13)].concat(),
            ),
            (&PART_2, [marked(1, 25), marked(2, 13)].concat()),
            (
                &tenjiku,
                [in_a_folder(1, 1..=24), in_a_folder(2, 1..=13)].concat(),
            ),
            (&unplaced, [tagged(1, 1..=25), tagged(2, 1..=25)].concat()),
            (
                &not_on_record,
                [tagged(1, 1..=13), tagged(3, 1..=21)].concat(),
            ),
        ] {
            assert_eq!(
                left_out(entry, &listed).await,
                Vec::<String>::new(),
                "{}: {}",
                entry.title,
                listed[listed.len() - 1]
            );
        }
        // Its own season is there too.
        let first = in_a_folder(1, 1..=24);
        let listed = [
            first.clone(),
            in_a_folder(2, 1..=13),
            in_a_folder(3, 1..=13),
        ]
        .concat();
        assert_eq!(left_out(&tenjiku, &listed).await, first);

        // The user has its releases count from 1.
        let (db, row) = in_library(&PART_2).await;
        let row = Series {
            episode_numbering: "anilist".to_string(),
            ..row
        };
        let listed = [tagged(1, 1..=25), tagged(2, 1..=25)].concat();
        let anchors = grab_commit::series_anchors(&row);
        assert_eq!(
            other_seasons(&db, &row, &listed, &anchors).await,
            OtherSeasons::default()
        );
    }

    /// `Season 2` of a series' name can be TVDB's season 3. Until the mappings
    /// are in, nothing says whether it is, so no season is left out by it.
    #[tokio::test]
    async fn no_season_is_left_out_before_the_mappings_are_in() {
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let listed = [in_a_folder(1, 1..=24), in_a_folder(2, 1..=13)].concat();
        for (placed, expected) in [
            (
                r#""tvdb_show:900:s2": {"1-13": "1-13"}"#,
                OtherSeasons::all([1]),
            ),
            (
                r#""tvdb_show:900:s3": {"1-13": "1-13"}"#,
                OtherSeasons::default(),
            ),
        ] {
            let second = Entry {
                title: "Show Season 2",
                episodes: 13,
                offset: 24,
                starts_into: None,
                placed,
            };
            let (db, row) = in_library(&second).await;
            let anchors = grab_commit::series_anchors(&row);
            let others = || other_seasons(&db, &row, &listed, &anchors);
            assert_eq!(others().await, expected, "{placed}");
            anibridge::clear_cache_for_tests().await;
            anibridge::expect_mappings();
            let not_loaded = others().await;
            anibridge::clear_cache_for_tests().await;
            assert_eq!(not_loaded, OtherSeasons::default(), "{placed}");
        }
    }

    /// A marker's number is read by the whole pack, also for the one file
    /// ticked of it.
    #[tokio::test]
    async fn one_marked_file_of_a_whole_season_is_read_as_in_the_pack() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let (db, row) = in_library(&PART_2).await;
        let listed: Vec<String> = [1, 2]
            .into_iter()
            .flat_map(|season| {
                (1..=25).map(move |n| format!("[Group] Show S{season} - {n:02}.mkv"))
            })
            .collect();
        let anchors = grab_commit::series_anchors(&row);
        for (at, expected) in [(4, vec![]), (25 + 4, vec![]), (25 + 17, vec![5])] {
            let ticked = [listed[at].clone()];
            let release = Release {
                title: "[Group] Show S1+S2 (1080p)",
                files: &ticked,
                whole_list: &[],
                listed: &listed,
                claimed: &[],
                posted: None,
                is_batch: true,
                left_over: false,
            };
            let numbering = numbering_for(&db, &row, None, &release).await.unwrap();
            assert_eq!(
                crate::handlers::grab::file_episodes_for(&ticked[0], numbering, &anchors),
                expected,
                "{}",
                ticked[0]
            );
        }
    }

    /// A complete pack of a show in one entry: the first season's rule leaves
    /// the later tags out, but not the season the mappings place.
    #[tokio::test]
    async fn a_later_season_the_mappings_place_is_not_another_entrys() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let dragon_ball = Entry {
            title: "Show",
            episodes: 153,
            offset: 0,
            starts_into: None,
            placed: r#""tvdb_show:900:s1": {"1-13": "1-13"}, "tvdb_show:900:s2": {"14-28": "1-15"},
                "tvdb_show:900:s3": {"29-68": "1-40"}"#,
        };
        let (db, row) = in_library(&dragon_ball).await;
        let season_3 = tagged(3, 1..=40);
        let listed = [tagged(1, 1..=13), tagged(2, 1..=15), season_3.clone()].concat();
        let anchors = grab_commit::series_anchors(&row);
        for (files, expected) in [
            (
                &season_3[..],
                (29..=68).map(|n| vec![n]).collect::<Vec<_>>(),
            ),
            (&season_3[4..5], vec![vec![33]]),
            // One download has one reading, and no `S03E05` is episode 5.
            (&listed[..], (1..=68).map(|n| vec![n]).collect()),
        ] {
            let release = Release {
                title: "[Group] Show S1-S3 (1080p)",
                files,
                whole_list: &listed,
                listed: &listed,
                claimed: &[],
                posted: None,
                is_batch: true,
                left_over: false,
            };
            let numbering = numbering_for(&db, &row, None, &release).await.unwrap();
            let read: Vec<Vec<i32>> = files
                .iter()
                .map(|file| crate::handlers::grab::file_episodes_for(file, numbering, &anchors))
                .collect();
            assert_eq!(read, expected, "{}", files[0]);
        }
    }

    /// `Season 1/` and `Season 2/` that both start from `S01E01`: the folder
    /// says which is whose.
    #[tokio::test]
    async fn a_later_seasons_folder_has_the_word_over_a_tag_of_season_one() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let second = Entry {
            title: "Show Season 2",
            episodes: 13,
            offset: 14,
            starts_into: None,
            placed: r#""tvdb_show:900:s2": {"1-13": "1-13"}"#,
        };
        let first = Entry {
            episodes: 14,
            ..LONG
        };
        let listed: Vec<String> = [(1, 1..=14), (2, 1..=13)]
            .into_iter()
            .flat_map(|(season, numbers)| {
                numbers.map(move |n| format!("Season {season}/Show - S01E{n:02}.mkv"))
            })
            .collect();
        assert_eq!(left_out(&second, &listed).await, listed[..14]);
        assert_eq!(left_out(&first, &listed).await, listed[14..]);
    }

    /// Season 1's files beside them don't hide that a later part's markers
    /// count as tags.
    #[tokio::test]
    async fn markers_count_on_beside_another_seasons() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let id = season_2_part_2(&db).await;
        let files: Vec<String> = [1, 2]
            .into_iter()
            .flat_map(|season| {
                (1..=25).map(move |n| format!("[Group] Show Title S{season} - {n:02} (1080p).mkv"))
            })
            .collect();
        let title = "[Group] Show Title S1+S2 (1080p)";
        let numbering = numbering_in(&db, id, title, &files, Grab::Pack)
            .await
            .unwrap();
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let anchors = grab_commit::series_anchors(&row);
        let episodes: Vec<Vec<i32>> = files
            .iter()
            .map(|file| crate::handlers::grab::file_episodes_for(file, numbering, &anchors))
            .collect();
        let expected = (1..=50).map(|at| if at > 38 { vec![at - 38] } else { Vec::new() });
        assert_eq!(episodes, expected.collect::<Vec<_>>());
    }

    /// A file says its season by its tag, its name or its folder.
    #[test]
    fn a_files_season_is_its_tags_its_names_or_its_folders() {
        for (path, expected) in [
            ("Show S1+S2/Season 1/Show - S01E05.mkv", Some(1)),
            ("Show S1+S2/Season 1/Show - 05.mkv", Some(1)),
            ("Show S1+S2/Show S1 - 05.mkv", Some(1)),
            ("Show S1+S2/Season 2/Show - 05.mkv", Some(2)),
            ("Show S1+S2/Season 1/Show - S02E05.mkv", Some(2)),
            ("Show S1+S2/Season 2/Show - S01E05.mkv", Some(2)),
            ("Show S1+S2/Season 2/Show S2 Part 2 - 05.mkv", Some(2)),
            ("Show S1+S2/Show II - 05.mkv", Some(2)),
            ("Show S1+S2/Season 1/Show II - 05.mkv", None),
            (
                "Season 1/Steins;Gate - 02 - Beta World Line II [720P].mkv",
                Some(1),
            ),
            ("Steins;Gate - 02 - Beta World Line II [720P].mkv", None),
            ("Show S1+S2/Show - 05.mkv", None),
            ("Show Part 2/Show - 05.mkv", None),
        ] {
            let span = media::parse_file_path(path).unwrap();
            assert_eq!(season_of_file(path, &span), expected, "{path}");
        }
    }

    #[tokio::test]
    async fn packs_count_on_whole_and_a_cour_numbered_from_one_does_not() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // The cour's own run, and the whole season.
        for (id, numbers) in [
            (SEPARATION, 14..=26),
            (SEPARATION, 1..=40),
            (CONFLICT, 1..=40),
            (CONFLICT, 27..=40),
        ] {
            assert_eq!(
                season(
                    id,
                    "[Group] BLEACH Thousand-Year Blood War (BD 1080p)",
                    &pack(TYBW_NAME, numbers.clone()),
                    Grab::Pack
                )
                .await,
                Some(1),
                "{numbers:?}"
            );
        }
        // Numbered from 1 for the cour, with a bundled extra numbered on.
        for last in [13, 14, 16] {
            assert_eq!(
                season(
                    SEPARATION,
                    "[Group] BLEACH Thousand-Year Blood War - The Separation (BD 1080p)",
                    &pack("BLEACH Thousand-Year Blood War - The Separation", 1..=last),
                    Grab::Pack
                )
                .await,
                Some(17),
                "{last}"
            );
        }
        // Past the end by more than extras, and not to the cour's own end.
        assert_eq!(
            season(
                SEPARATION,
                "[Group] BLEACH Thousand-Year Blood War (BD 1080p)",
                &pack(TYBW_NAME, 1..=20),
                Grab::Pack
            )
            .await,
            None
        );
    }

    /// While the cour airs AniList may give no count, only the next
    /// episode. A pack is then never refused for running past what has
    /// aired, and a number has to be well past it.
    #[tokio::test]
    async fn a_count_that_only_says_what_aired_proves_less() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = crate::test_support::in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        make_series(&db, series_id, SEPARATION).await;
        seed_franchise(&db).await;
        sqlx::query("UPDATE series SET episodes = NULL WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let mut airing = fixtures::detail(SEPARATION);
        airing.episodes = None;
        airing.next_airing_episode = Some(9);
        metadata_cache::upsert(&db, series_id, SEPARATION, None, &airing)
            .await
            .unwrap();
        let tag = |n: i32| format!("[Group] BLEACH Thousand-Year Blood War - S01E{n:02} (1080p)");
        for (n, claimed, expected) in [(22, 9, 1), (15, 2, 1), (9, 9, 17), (11, 11, 17)] {
            assert_eq!(
                season_in(
                    &db,
                    series_id,
                    &tag(n),
                    &one(&tag(n)),
                    Grab::One(&[claimed])
                )
                .await,
                Some(expected),
                "S01E{n}"
            );
        }
        assert_eq!(
            season_in(
                &db,
                series_id,
                "[Group] BLEACH Thousand-Year Blood War (1080p)",
                &pack(TYBW_NAME, 1..=13),
                Grab::Pack
            )
            .await,
            Some(17)
        );
    }
}
