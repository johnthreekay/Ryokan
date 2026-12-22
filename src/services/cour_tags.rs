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
//! ([`later_season`]). Read within its season, that tag is episode 1.
//!
//! Season 0 is numbered the same way: TVDB lists all of a show's films and
//! OVAs together in it, so the file of a film grabbed for itself can be
//! `S00E08` ([`specials_before`]).

use std::sync::Arc;

use sqlx::SqlitePool;

use crate::models::metadata_cache;
use crate::models::series::Series;
use crate::services::anibridge::{self, TvdbPlacement};
use crate::services::anilist::{AnimeDetail, plausible_episode_count};
use crate::services::identify::{self, Franchise, Specials, Verdict};
use crate::services::media::{self, EpisodeSpan};
use crate::services::numbering::{Numbering, NumberingSetting, TagSeason};
use crate::services::post_processing::{name_is_an_extra, single_entry};
use crate::services::{auto_search, grab_commit, release_title};

/// How far past a series' last known episode a number may be and still be
/// its own: a bundled OVA numbered on, or a count that lags what has aired.
const NEAR_THE_END: i32 = 3;

/// A download, as it was grabbed for a series.
pub struct Release<'a> {
    pub title: &'a str,
    /// Its files' names. One that is no video is passed over.
    pub files: &'a [String],
    /// Every file the client lists, the ones left out of the download too.
    /// Empty where that is `files`.
    pub whole_list: &'a [String],
    /// The episodes the grab is for. Read for a single release only.
    pub claimed: &'a [i32],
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

/// The TVDB seasons `row`'s entry sits in, for [`later_season`]. None where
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
pub(crate) fn later_season(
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
/// or the one where the release's season tags or markers count on from the
/// earlier cours, or are a [`later_season`] of the entry, or season 0's that
/// count on from the show's other specials ([`own_specials`]). `None` for a
/// pack whose run goes past the series' last episode under a season nothing
/// explains: its first files are an earlier entry's as likely as the series'
/// own, so none may be filed.
///
/// `detail` is the series' cached detail when the caller has it.
pub async fn numbering_for(
    db: &SqlitePool,
    row: &Series,
    detail: Option<&AnimeDetail>,
    release: &Release<'_>,
) -> Option<Numbering> {
    let numbering = row.numbering();
    if let Some(specials) = own_specials(db, row, detail, release).await {
        return Some(numbering.with_tag_season(Some(specials)));
    }
    let anchors = grab_commit::series_anchors(row);
    let files: Vec<(&String, EpisodeSpan)> = release
        .files
        .iter()
        .filter(|name| auto_search::is_media_filename(name) && !media::path_names_extras(name))
        .filter_map(|name| Some((name, media::parse_file_path_for(name, &anchors)?)))
        .filter(|(_, span)| !span.special || anchors.specials_are_episodes())
        .collect();
    let spans: Vec<EpisodeSpan> = files.iter().map(|(_, span)| *span).collect();
    let marked = marked_season(numbering, &spans);
    let earlier = marked.or_else(|| earlier_season(numbering, &spans));
    let later = season_of_one_entry(row, &spans, release).await;
    if later.or(earlier).is_none() {
        return Some(numbering);
    }
    // The season, the number and the grab all say the same episode.
    if let Some(tags) = marked
        && grab_counts_on(tags.prior, &spans, row, release)
    {
        return Some(numbering.with_marks_as_tags());
    }

    let cached = cached_detail(db, row, detail).await;
    let detail = detail.or(cached.as_ref());
    if later.is_some() {
        let names = files.iter().map(|(name, _)| *name);
        if let Some(detail) = detail
            && names_another_entry(db, row, detail, release.title, names).await
        {
            return Some(numbering);
        }
        return Some(numbering.with_tag_season(later));
    }
    let Some(tags) = earlier else {
        return Some(numbering);
    };
    let Some(count) = Count::of(row, detail) else {
        return Some(numbering);
    };
    let runs_past = match marked {
        Some(_) => marks_run_past_the_end(tags.prior, &spans, count, release),
        None => {
            runs_past_the_end(tags.prior, &spans, count, release)
                || grab_and_name_count_on(db, row, tags.prior, &files, release).await
        }
    };
    if !runs_past {
        return Some(numbering);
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
            return Some(match marked {
                Some(_) => numbering.with_marks_as_tags(),
                None => numbering.with_tag_season(Some(tags)),
            });
        }
    }
    // A bare number past the offset already counts on by as many. One at or
    // below it reads as the cour's own, and may as well be an earlier cour's.
    let reads_alike = marked.is_some()
        && numbering.absolute_offset() == tags.prior
        && spans.iter().all(|span| span.first > tags.prior);
    (reads_alike || !(release.is_batch && count.is_final)).then_some(numbering)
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

/// The [`later_season`] every file is tagged with. Not for a single release
/// whose grab is for other episodes than that makes them: a file picked for
/// episode 5 is not filed as another.
async fn season_of_one_entry(
    row: &Series,
    spans: &[EpisodeSpan],
    release: &Release<'_>,
) -> Option<TagSeason> {
    let season = spans.first()?.season.filter(|season| *season > 1)?;
    if spans.iter().any(|span| span.season != Some(season)) {
        return None;
    }
    let first = spans.iter().map(|span| span.first).min()?;
    let last = spans.iter().map(|span| span.last).max()?;
    let tags = later_season(&placements_of(row).await, season, first, last)?;
    let is_claimed = |span: &EpisodeSpan| release.claimed.contains(&(span.first - tags.prior));
    (release.is_batch || release.claimed.is_empty() || spans.iter().all(is_claimed)).then_some(tags)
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
    if release.is_batch && count.is_final {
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

    /// Shows AniList keeps as one entry over several TVDB seasons, as the
    /// mappings hold them: some of the seasons, and AniDB's word on
    /// Shippuden's first, which disagrees with the others.
    pub(crate) const ONE_ENTRY_SHOWS: &str = r#"{
        "anilist:21": {
            "tvdb_show:81797:s0": {"542": "39"},
            "tvdb_show:81797:s1": {"1-8": "1-8"},
            "tvdb_show:81797:s2": {"9-30": "1-22"},
            "tvdb_show:81797:s8": {"131-143": "1-13"},
            "tvdb_show:81797:s9": {"143-195": "1-52"},
            "tvdb_show:81797:s10": {"196-226": "1-31"},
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
            "tvdb_show:79824:s2": {"33-53": "1-21"}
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
        "anilist:20996": {"tvdb_show:79895:s7": {"1-51": "1-51"}}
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
        numbering.expect("the files can be read").tag_season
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
        assert_eq!(tags(&file, Grab::One(&[])).await, elbaph);
        // Picked by hand for another episode.
        assert_eq!(tags(&file, Grab::One(&[1])).await, None);

        let season = |season: i32, numbers: std::ops::RangeInclusive<i32>| {
            numbers.map(move |n| format!("[Group] One Piece - S{season:02}E{n:02} (1080p).mkv"))
        };
        let pack: Vec<String> = season(23, 1..=10).collect();
        assert_eq!(tags(&pack, Grab::Pack).await, elbaph);
        // Two seasons have no one start.
        let two: Vec<String> = season(22, 69..=70).chain(season(23, 1..=2)).collect();
        assert_eq!(tags(&two, Grab::Pack).await, None);

        sqlx::query("UPDATE series SET episode_numbering = 'anilist' WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(tags(&file, Grab::One(&[1156])).await, None);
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
            (
                "[Group] Gintama - S03E01-E51 (1080p)",
                Some(TagSeason {
                    season: 3,
                    prior: -99,
                }),
            ),
        ] {
            assert_eq!(
                one_entry_tags(&db, series_id, title, &files, Grab::Pack).await,
                expected,
                "{title}"
            );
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
        let numbering = numbering_in(db, series_id, title, files, grab).await?;
        Some(numbering.tag_season.unwrap().season)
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
            claimed,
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
                claimed: &[],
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
