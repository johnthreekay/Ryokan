//! Commit for the interactive file picker. Two paths end with a live,
//! resumed torrent Ryokan should attribute to the library: the user's
//! confirm (`handlers::grab::grab_confirm`, the kept files) and the walkaway
//! auto-commit (`services::grab_sweep`, every file). Both write the
//! `grabbed_torrents` row, tag the episodes, and start sibling auto-expand
//! so a pack's other series get their own rows and routes.

use std::collections::HashSet;
use std::sync::Arc;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::grabbed_torrents;
use crate::models::indexers;
use crate::models::log::LogCategory;
use crate::models::pending_grabs::PendingGrab;
use crate::models::series::Series;
use crate::services::anilist;
use crate::services::auto_expand::{self, AutoExpandGrabContext};
use crate::services::auto_search;
use crate::services::cour_tags::{self, OneEntry, Single, TagReading, Tagged};
use crate::services::identify::{self, Franchise};
use crate::services::library_add::{self, HeldGrab};
use crate::services::logger;
use crate::services::notifications;
use crate::services::numbering::{self, Numbering, Reading};
use crate::services::post_processing::single_entry::{self, PackFile};
use crate::services::release_title::{self, SeriesAnchors};
use crate::services::source::ClassificationResult;
use crate::services::{media, post_processing};

/// Writes the `grabbed_torrents` row and starts sibling auto-expand for a
/// pending grab now live on the client. `None` when nothing was attributed
/// (no series, empty title, or a live row for the hash that this series
/// can't join).
///
/// `Err` when the database did not take the grab, or the series it is for,
/// but may later. The torrent runs, and without a row nothing imports it, so
/// the caller keeps the pending grab for another try.
///
/// `filenames` comes from [`selected_file_names`]: the client's whole list in
/// its order, an empty name for each file left out. Auto-expand routes only
/// named files, and its routes hold the client's file indices, which is how
/// the import reads them.
///
/// Auto-expand is spawned and not awaited; post-processing runs it again at
/// import, so a failure here is not final.
pub async fn commit_grab_and_expand(
    state: &AppState,
    row: &PendingGrab,
    filenames: Vec<String>,
    release_title: &str,
    is_batch: bool,
) -> Result<Option<i64>, String> {
    // A Search-page grab carries no series: link it the way the same grab
    // without the picker is (`handlers::search::grab_release`), or it never
    // imports. `grab_confirm` resolves it first to report the outcome; the
    // walkaway auto-commit arrives here with none.
    let series_id = match row.series_id {
        Some(id) => id,
        // For a release with no title the callers pass the info hash.
        None if release_title == row.info_hash => {
            logger::debug(
                &state.db,
                LogCategory::Grab,
                "skipping grab-row write — no series_id on pending grab and no title",
                &row.info_hash,
            )
            .await;
            return Ok(None);
        }
        None => match link_series(state, row, &filenames, release_title, is_batch)
            .await?
            .0
        {
            Some(id) => id,
            None => {
                // Nothing to link: the torrent still downloads, but nothing imports it.
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    "Grab not linked to a series: no grab row written",
                    &format!("{} ({})", release_title, row.info_hash),
                )
                .await;
                return Ok(None);
            }
        },
    };

    if release_title.trim().is_empty() {
        logger::warn(
            &state.db,
            LogCategory::Grab,
            "skipping grab-row write — release title empty",
            &row.info_hash,
        )
        .await;
        return Ok(None);
    }

    let being_added = library_add::awaits_metadata(&state.db, series_id);
    let picked = PickedFiles {
        whole_list: serde_json::from_str::<Vec<crate::handlers::grab::PreviewFile>>(
            &row.file_list_json,
        )
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.name)
        .collect(),
        kept: filenames,
    };
    let series = crate::models::series::get_by_id(&state.db, series_id)
        .await
        .ok()
        .flatten();
    let (mut ep_nums, numbering) =
        read_pick(&state.db, series.as_ref(), release_title, &picked, is_batch).await;
    let read_later = being_added
        && !series
            .as_ref()
            .is_some_and(|series| is_its_one_episode(series, &ep_nums));
    if read_later {
        ep_nums.clear();
    }

    // Set when the pick joined this series' existing grab of the release.
    let mut joined = false;
    let grab_id = match grabbed_torrents::record_grab(
        &state.db,
        &row.info_hash,
        release_title,
        series_id,
        &ep_nums,
        is_batch,
    )
    .await
    {
        Ok(Some(id)) => {
            // The client the preview added the torrent to, so the import and delete
            // go back through it even when it isn't the protocol default.
            if let Err(e) =
                grabbed_torrents::set_download_client(&state.db, id, row.download_client_id).await
            {
                logger::warn(
                    &state.db,
                    LogCategory::Grab,
                    "set_download_client failed after record_grab",
                    &format!("{} ({})", e, row.info_hash),
                )
                .await;
            }
            // The preview kept the indexer on its row.
            if let Some(client) = state
                .resolve_grab_client(row.download_client_id, &row.info_hash)
                .await
            {
                crate::services::download_client::stamp_seed_rules(
                    &state.db,
                    &*client,
                    id,
                    &row.info_hash,
                    row.indexer_id,
                )
                .await;
            }
            id
        }
        Ok(None) => {
            // The release is a `pending` grab already. For this series the picked
            // episodes join it by hand (`join_pending_grab`), and a grab Ryokan began
            // by itself becomes the person's. The grab's own flow drives auto-expand.
            // For another series nothing is recorded (the callers refuse that before
            // the client is asked).
            let held = grabbed_torrents::join_pending_grab(
                &state.db,
                &row.info_hash,
                series_id,
                &ep_nums,
                grabbed_torrents::ChosenBy::Person,
            )
            .await;
            let held = match held {
                Ok(held) => held,
                Err(e) => {
                    logger::error(
                        &state.db,
                        LogCategory::Grab,
                        "The pick could not be added to the grab that is downloading",
                        &format!("{} ({})", e, row.info_hash),
                    )
                    .await;
                    return Err(e.to_string());
                }
            };
            let Some(id) = held else {
                logger::debug(
                    &state.db,
                    LogCategory::Grab,
                    "grab dedup hit — skipping auto-expand",
                    &row.info_hash,
                )
                .await;
                return Ok(None);
            };
            joined = true;
            id
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::Grab,
                "record_grab failed",
                &format!("{} ({})", e, row.info_hash),
            )
            .await;
            return if may_pass_later(&e) {
                Err(e.to_string())
            } else {
                Ok(None)
            };
        }
    };

    // A joined pick skips nothing, but adds to what a narrowed grab keeps.
    if joined || picked.kept.iter().any(|name| name.is_empty()) {
        let _ = grabbed_torrents::mark_files_picked(&state.db, grab_id, joined).await;
    }
    let ticked: Vec<usize> = (0..picked.kept.len())
        .filter(|&id| !picked.kept[id].is_empty())
        .collect();
    let (downloaded, _) = files_to_download(&state.db, row, &ticked, picked.kept.len()).await;
    let _ = grabbed_torrents::set_picked_files(&state.db, grab_id, &downloaded, joined).await;
    if !joined && downloaded.len() > ticked.len() {
        let _ = grabbed_torrents::set_own_files(&state.db, grab_id, Some(&ticked)).await;
    }

    // The grab's own episodes read as downloading from here on, so the Wanted
    // page stops listing them. Auto-expand only fills what the grab didn't
    // claim, so nothing is written twice.
    let tags = AutoExpandGrabContext {
        classification: crate::services::source::classify_release_sync(release_title, None),
        release_group: release_group_from_metadata(&row.release_metadata_json),
        size_bytes: 0,
    };
    if read_later {
        let grab = HeldGrab {
            grab_id,
            picked: Some(picked.clone()),
            joined,
            tags,
        };
        library_add::read_episodes_when_known(&state.db, series_id, grab).await;
    } else {
        tag_as_downloading(
            &state.db,
            series_id,
            release_title,
            is_batch,
            &ep_nums,
            &tags,
            joined,
        )
        .await;
    }

    // The picker path has no indexer name or score. The episode is the lowest
    // of the list.
    if joined {
        // The joined grab already announced and expanded it.
        return Ok(Some(grab_id));
    }
    notifications::emit_grabbed(
        state,
        series_id,
        ep_nums.first().copied().unwrap_or(0),
        release_title,
        None,
        None,
        Some(row.client_kind.clone()),
    )
    .await;

    // Not awaited: the relation walk can take seconds on a cold cache. The
    // import-time auto-expand catches whatever this misses, a series whose
    // place in its franchise is not known yet included.
    let PickedFiles {
        kept: filenames,
        mut whole_list,
    } = picked;
    if !being_added && filenames.iter().any(|name| !name.is_empty()) {
        // Read beside the ticked files by position.
        if whole_list.len() != filenames.len() {
            whole_list = filenames.clone();
        }
        let db_task = state.db.clone();
        let title_task = release_title.to_string();
        let ep_nums_task = ep_nums.clone();
        let info_hash_task = row.info_hash.clone();
        tokio::spawn(async move {
            run_auto_expand(
                db_task,
                info_hash_task,
                series_id,
                ep_nums_task,
                grab_id,
                title_task,
                filenames,
                whole_list,
                numbering,
            )
            .await;
        });
    }

    Ok(Some(grab_id))
}

/// Which of a torrent's `total` files the client downloads for a pick, and
/// which it skips. From an indexer whose torrents come whole it skips none,
/// and the ticked ones are what the import reads.
pub(crate) async fn files_to_download(
    db: &SqlitePool,
    row: &PendingGrab,
    ticked: &[usize],
    total: usize,
) -> (Vec<usize>, Vec<usize>) {
    if indexers::sends_whole_torrents(db, row.indexer_id).await {
        return ((0..total).collect(), Vec::new());
    }
    let skipped = (0..total).filter(|i| !ticked.contains(i)).collect();
    (ticked.to_vec(), skipped)
}

/// Whether a refused write may go through when it is sent again: the
/// database was busy or the disk full. A broken constraint stays broken (the
/// series is gone), and trying forever would hold the release's pending
/// grab open.
pub(crate) fn may_pass_later(error: &sqlx::Error) -> bool {
    !matches!(error, sqlx::Error::Database(e) if e.kind() != sqlx::error::ErrorKind::Other)
}

/// What a person chose in the picker.
#[derive(Debug, Clone)]
pub(crate) struct PickedFiles {
    /// [`selected_file_names`].
    pub(crate) kept: Vec<String>,
    /// Every file the client lists, the ones left out too.
    pub(crate) whole_list: Vec<String>,
}

/// The episodes of `series` a pick is for, and how its release numbers them.
///
/// Carries the absolute-numbering offset, so a second season's pack numbered
/// `25..48` records episodes 1..24, as the Wanted page and the import number
/// them. Season tags first (`cour_tags`), the bare numbers after, both by the
/// whole pack and not the ticked files alone, as the picker showed them.
pub(crate) async fn read_pick(
    db: &SqlitePool,
    series: Option<&Series>,
    release_title: &str,
    picked: &PickedFiles,
    is_batch: bool,
) -> (Vec<i32>, Numbering) {
    let PickedFiles { kept, whole_list } = picked;
    // Each file once: a number that comes twice says the parts of a pack are
    // numbered apart. The ticked files are all there is when no list was kept.
    let every_file = if whole_list.is_empty() {
        kept
    } else {
        whole_list
    };
    let every_name = every_file.iter().map(String::as_str);
    let Some(row) = series else {
        let mut series = GrabSeries::default();
        series.numbering = series.numbering_of(release_title, every_name);
        let episodes = episode_numbers_for_commit(release_title, kept, &series);
        return (episodes, series.numbering);
    };
    // The ticked files but those the picker shows as another entry's.
    let own_list = auto_expand::without_other_entries(db, row, whole_list, release_title).await;
    let mut own_files = kept.clone();
    for ((file, listed), own) in own_files.iter_mut().zip(whole_list).zip(&own_list) {
        if own != listed {
            file.clear();
        }
    }
    let release = cour_tags::Release {
        title: release_title,
        files: &own_files,
        whole_list: &own_list,
        listed: whole_list,
        claimed: &[],
        posted: None,
        is_batch,
        left_over: own_files != *kept,
    };
    let numbering = cour_tags::numbering_for(db, row, None, &release).await;
    let mut series = GrabSeries::of(db, row).await;
    let tags_are_read = numbering.is_some();
    if let Some(numbering) = numbering {
        series = series.with_numbering(numbering);
    }
    series.numbering = series.numbering_of(release_title, every_name);
    let episodes = if tags_are_read {
        // The title's episodes are the whole pack's, another entry's too.
        let title = if own_files == *kept {
            release_title
        } else {
            ""
        };
        committed_episodes(db, row.id, title, &own_files, &series).await
    } else {
        // The import leaves these files, so nothing is on its way.
        Vec::new()
    };
    (episodes, series.numbering)
}

/// Whether `episodes` is the one a film or a one-episode entry has. That
/// number is known before the series' metadata is.
pub(crate) fn is_its_one_episode(series: &Series, episodes: &[i32]) -> bool {
    episodes == [1] && single_entry::has_one_slot(series)
}

/// Write the tag and history rows of a grab's `episodes`. `joined`: they were
/// added to a grab that was there already.
pub(crate) async fn tag_as_downloading(
    db: &SqlitePool,
    series_id: i64,
    release_title: &str,
    is_batch: bool,
    episodes: &[i32],
    with: &AutoExpandGrabContext,
    joined: bool,
) {
    let tags = crate::models::episode_tags::get_for_series(db, series_id)
        .await
        .unwrap_or_default();
    for ep in episodes {
        // Joined: the grab's own rows are there already, some of them imported.
        if joined
            && tags.get(ep).is_some_and(|t| {
                matches!(t.state.as_str(), "grabbed" | "completed")
                    && t.release_title == release_title
            })
        {
            continue;
        }
        if let Err(e) = crate::models::episode_tags::record_grab(
            db,
            series_id,
            *ep,
            &with.classification,
            release_title,
            &with.release_group,
            with.size_bytes,
            is_batch,
        )
        .await
        {
            logger::warn(
                db,
                LogCategory::Grab,
                &format!("failed to record grabbed tag for episode {ep}"),
                &format!("{e} ({release_title})"),
            )
            .await;
        }
    }
}

/// The picker's selection as the file list [`commit_grab_and_expand`] takes:
/// every file in its place, unticked ones as empty names (which every
/// name-reading pass skips).
///
/// Keep the positions. Auto-expand's routes are indices into this list and
/// the import reads them as the client's file indices: dropping an unticked
/// README ahead of a sibling's files shifted every route, and the sibling's
/// last file overwrote an episode of the pack's own series.
pub(crate) fn selected_file_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
    wanted: &[usize],
) -> Vec<String> {
    let wanted: std::collections::HashSet<usize> = wanted.iter().copied().collect();
    names
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            if wanted.contains(&index) {
                name.to_string()
            } else {
                String::new()
            }
        })
        .collect()
}

/// The library series a release grabbed with no series belongs to
/// (`library_link::resolve_or_add_series_for_grab`: the library match,
/// else the AniList match, added when the Search page's auto-add is
/// on), with the outcome for the caller's report. `None` when it names
/// no series Ryokan may link it to, or has no title to go by. `row` is the
/// preview, whose file list shows what the release holds, and `filenames`
/// its selection ([`selected_file_names`]).
///
/// `Err` when the database did not take the series but may later.
pub async fn link_series(
    state: &AppState,
    row: &PendingGrab,
    filenames: &[String],
    release_title: &str,
    is_batch: bool,
) -> Result<
    (
        Option<i64>,
        Option<crate::services::library_link::LibraryLinkOutcome>,
    ),
    String,
> {
    use crate::services::library_link::{LibraryLinkOutcome, ReleaseFiles};
    if release_title.trim().is_empty() {
        return Ok((None, None));
    }
    crate::services::library_link::wait_for_named_adds(&state.db, release_title).await;
    let files =
        serde_json::from_str::<Vec<crate::handlers::grab::PreviewFile>>(&row.file_list_json)
            .unwrap_or_default();
    let outcome = crate::services::library_link::resolve_or_add_series_for_grab(
        state,
        release_title,
        is_batch,
        ReleaseFiles::Listed(
            files
                .into_iter()
                .enumerate()
                .map(|(i, f)| (f.name, filenames.get(i).is_none_or(|name| !name.is_empty())))
                .collect(),
        ),
    )
    .await;
    let series_id = match &outcome {
        LibraryLinkOutcome::LinkedExisting { series, .. }
        | LibraryLinkOutcome::LinkedByAnilist { series, .. }
        | LibraryLinkOutcome::AutoAdded { series, .. } => Some(series.id),
        LibraryLinkOutcome::AmbiguousMatch { .. }
        | LibraryLinkOutcome::HoldsMore { .. }
        | LibraryLinkOutcome::AutoAddDisabled { .. }
        | LibraryLinkOutcome::DetailFetchFailed { .. }
        | LibraryLinkOutcome::SearchFailed { .. }
        | LibraryLinkOutcome::NoMatch { .. } => None,
        LibraryLinkOutcome::SeriesNotSaved { error } => return Err(error.clone()),
    };
    Ok((series_id, Some(outcome)))
}

/// [`episode_numbers_for_commit`] for a library series. A pack that holds a
/// film (or a one-episode entry) and its series numbers the series, and
/// the grab is for the film.
pub(crate) async fn committed_episodes(
    db: &SqlitePool,
    series_id: i64,
    release_title: &str,
    filenames: &[String],
    series: &GrabSeries,
) -> Vec<i32> {
    let row = crate::models::series::get_by_id(db, series_id)
        .await
        .ok()
        .flatten();
    if let Some(row) = &row {
        let kept = PackFile::all_of(filenames.iter().map(String::as_str));
        let single = single_entry::read_for_series(db, row, kept).await;
        if single.is_some_and(|single| single.decided()) {
            return vec![1];
        }
    }
    episode_numbers_for_commit(release_title, filenames, series)
}

/// The episodes a confirmed grab is for: the kept files' own numbers when
/// any parse (two files kept from a twelve-episode batch is a grab for those
/// two), else what the title names ([`relative_title_episodes`]). An
/// unparseable title gives an empty list, which post-processing tolerates.
///
/// A special is no episode slot, so a pick of specials only is a grab for no
/// episode: the title's range must not stand in for it, or one OVA would tag a
/// whole pack. Numbers are series-relative, the offset taken off the way the
/// import does (`fallback_ep_offset`).
/// page asked for and the tag on the imported slot is the one promoted.
pub(crate) fn episode_numbers_for_commit(
    release_title: &str,
    filenames: &[String],
    series: &GrabSeries,
) -> Vec<i32> {
    let numbering = series.numbering;
    let mut any_parsed = false;
    let mut eps: Vec<i32> = Vec::new();
    for name in filenames
        .iter()
        .filter(|n| auto_search::is_media_filename(n))
    {
        // A file whose number the series' name holds (`Mob Psycho 100
        // (BD).mkv`) read as no episode, which is still a reading: the
        // title's range must not stand in for it.
        if media::parse_file_path(name).is_some() {
            any_parsed = true;
        }
        let Some(span) = media::parse_file_path_for(name, &series.anchors) else {
            continue;
        };
        if span.special || cour_tags::is_another_seasons(&numbering, name, &span) {
            continue;
        }
        eps.extend(file_slot_episodes(span, numbering));
    }
    if eps.is_empty() && !any_parsed {
        eps = relative_title_episodes(release_title, series, None);
    }
    eps.sort_unstable();
    eps.dedup();
    eps
}

/// The series a grab records its episode list for: its names (a bare
/// number right after one is read, one inside it never is), format,
/// numbering, and episode count.
#[derive(Debug, Clone, Default)]
pub(crate) struct GrabSeries {
    anchors: SeriesAnchors,
    numbering: Numbering,
    episode_count: Option<i32>,
    /// The words of each of the series' own names. One that is no earlier
    /// entry's (`Shippuden`) names the series itself.
    own_names: Vec<HashSet<String>>,
    /// The series' own names as written ([`as_written`]), those that name a
    /// season or a part left out: punctuation alone tells `K-ON!!` from
    /// `K-ON!`.
    own_titles: HashSet<String>,
    /// Every word of the names the entries before the series go by, which
    /// releases counting on from them carry (`Ranma 1/2 - 041`). Empty
    /// until those entries are cached.
    earlier_words: HashSet<String>,
    /// Those entries' names as written.
    earlier_titles: HashSet<String>,
    /// The season the series' names give (`My Hero Academia Season 2`), or
    /// the part when they give no season. `None` for a part of a season
    /// (`Fire Force Season 3 Part 2`), which it shares with the part before.
    own_season: Option<i32>,
    /// The bare number a name ends in when they give no season or part: 2 for
    /// "Boku no Hero Academia 2". Only a release that calls it the season
    /// says that it is one (`says_its_season`).
    own_number: Option<i32>,
    /// The part the series' names give (`Stone Ocean Part 2`).
    own_part: Option<i32>,
    /// For a show in one entry over several TVDB seasons, what their tags
    /// are read with.
    one_entry: Option<Arc<OneEntry>>,
    /// The day the release was posted, where the grab knows it.
    posted: Option<time::Date>,
    /// For an entry that is no TV series, to tell its number among the
    /// show's specials from another's (`cour_tags::are_the_targets`).
    franchise: Option<Arc<Franchise>>,
}

/// `1989`, `(1989)`.
fn is_year(word: &str) -> bool {
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    word.len() == 4
        && (word.starts_with("19") || word.starts_with("20"))
        && word.bytes().all(|b| b.is_ascii_digit())
}

/// `name` without its years ([`is_year`]).
fn without_years(name: &str) -> String {
    name.split_whitespace()
        .filter(|word| !is_year(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A name for comparing with its punctuation: lowercase, without years.
fn as_written(name: &str) -> String {
    without_years(name).to_lowercase()
}

/// Whether a word of a series' name can tell the series from the entries
/// before it: not `the` or `Part`, which any name can hold.
fn is_name_word(word: &str) -> bool {
    !auto_search::is_generic_title_token(word) && word != "cour"
}

/// Whether a word says which season or part a name means (`Chapter`, `II`,
/// `2nd`, `S3`, `2`), and nothing else of the show.
fn is_sequence_word(word: &str) -> bool {
    auto_search::is_season_marker_token(word) || word.bytes().any(|b| b.is_ascii_digit())
}

/// A library series' own names: its titles and its alternate titles.
pub(crate) fn series_names(row: &Series) -> Vec<String> {
    let mut names = vec![
        row.title.clone(),
        row.title_romaji.clone(),
        row.title_english.clone(),
        row.title_native.clone(),
    ];
    names.extend(row.alternate_title_list());
    names.retain(|n| !n.trim().is_empty());
    names
}

/// A library series' names and format as `release_title` reads them, for
/// reading its releases and its files.
pub(crate) fn series_anchors(row: &Series) -> SeriesAnchors {
    SeriesAnchors::new(&series_names(row))
        .with_specials_as_episodes(!media::is_tv_format(&row.format))
}

impl GrabSeries {
    /// The row alone, without the names of the entries before it.
    pub(crate) fn from_row(row: &Series) -> Self {
        // Asked for only where a number can be read both ways, which few
        // rows of a library are.
        let names = match row.numbering().reading {
            Reading::Either => series_names(row),
            _ => Vec::new(),
        };
        Self::with_names(row, &names)
    }

    /// The row and the names of all entries before it, for
    /// [`Self::is_named_in`] of a library file: whatever numbers its
    /// releases have, the series' files can have either.
    pub(crate) async fn for_file_names(db: &SqlitePool, row: &Series) -> Self {
        let earlier =
            crate::models::local_metadata::resolve_franchise_aliases(db, row.anilist_id).await;
        Self::with_names(row, &series_names(row)).with_earlier_names(&earlier)
    }

    fn with_names(row: &Series, names: &[String]) -> Self {
        let own_names: Vec<HashSet<String>> = names
            .iter()
            .map(|name| auto_search::name_words(name).collect())
            .collect();
        let seasons: Vec<release_title::Seasons> = names
            .iter()
            .map(|name| release_title::parse(name).seasons)
            .collect();
        let part = |s: &release_title::Seasons| s.part.filter(|part| *part > 1);
        let part_of_a_season = seasons
            .iter()
            .any(|s| !s.hint_only && !s.numbers.is_empty() && part(s).is_some());
        let own_season = names
            .iter()
            .filter(|_| !part_of_a_season)
            .find_map(|name| release_title::season_marker(name));
        let own_part = seasons.iter().find_map(part);
        let own_number = names
            .iter()
            .filter(|_| own_season.is_none() && own_part.is_none())
            .find_map(|name| identify::cut_at_number(name));
        Self {
            anchors: series_anchors(row),
            numbering: row.numbering(),
            episode_count: row.episodes,
            own_season,
            own_number: own_number.map(|(_, number)| number),
            own_part,
            own_titles: names
                .iter()
                .zip(&own_names)
                .filter(|(_, words)| !words.iter().any(|word| is_sequence_word(word)))
                .map(|(name, _)| as_written(name))
                .collect(),
            own_names,
            earlier_words: HashSet::new(),
            earlier_titles: HashSet::new(),
            one_entry: None,
            posted: None,
            franchise: None,
        }
    }

    /// The row, the names of the entries before it, its TVDB seasons and
    /// what tells the show's specials apart.
    pub(crate) async fn of(db: &SqlitePool, row: &Series) -> Self {
        Self {
            one_entry: OneEntry::of(db, row).await.map(Arc::new),
            franchise: cour_tags::franchise_for_specials(db, row).await,
            ..Self::from_row(row)
                .with_earlier_names(&auto_search::franchise_aliases_for_row(db, row).await)
        }
    }

    pub(crate) fn with_earlier_names(mut self, names: &[String]) -> Self {
        self.earlier_words
            .extend(names.iter().flat_map(|name| auto_search::name_words(name)));
        self.earlier_titles
            .extend(names.iter().map(|name| as_written(name)));
        self
    }

    /// How many of the show's specials come before `numbers`, those a title
    /// gives in season 0, when they are the series' whole run: TVDB's number
    /// for a film (`S00E08`), or an OVA's `S00E18-E20`. The import asks the
    /// same of the files (`cour_tags::own_specials`).
    fn own_specials_before(&self, title: &str, numbers: &[i32]) -> Option<i32> {
        if !self.anchors.specials_are_episodes() {
            return None;
        }
        let specials: Vec<_> = numbers
            .iter()
            .map(|n| Some(media::EpisodeSpan::single(Some(0), *n)))
            .collect();
        let before = cour_tags::specials_before(&specials, self.episode_count)?;
        let names = [title.to_string()];
        let are_own = |franchise: &Arc<Franchise>| {
            cour_tags::are_the_targets(franchise, &names, before, numbers.len() as i32, false)
        };
        (before == 0 || self.franchise.as_ref().is_some_and(are_own)).then_some(before)
    }

    /// For reading a release posted on `day`.
    pub(crate) fn posted(mut self, day: Option<time::Date>) -> Self {
        self.posted = day;
        self
    }

    /// Read with `numbering` instead of the row's own: how one release
    /// numbers the series (`cour_tags::numbering_for`).
    pub(crate) fn with_numbering(mut self, numbering: Numbering) -> Self {
        self.numbering = numbering;
        self
    }

    /// A search hit that is no library series yet. For an entry of one
    /// episode: the names that tell a longer series' own numbers from the
    /// earlier entries' are left out.
    pub(crate) fn from_entry(entry: &anilist::AnimeEntry, numbering: Numbering) -> Self {
        let names = [
            entry.title_romaji.as_str(),
            entry.title_english.as_str(),
            entry.title_native.as_str(),
        ];
        Self {
            anchors: SeriesAnchors::new(&names)
                .with_specials_as_episodes(!media::is_tv_format(&entry.format)),
            numbering,
            episode_count: entry.episodes,
            ..Self::default()
        }
    }

    /// The AniList detail's episode count, when it has one: the row's
    /// count can lag a metadata refresh.
    pub(crate) fn with_episode_count(mut self, count: Option<i32>) -> Self {
        if count.is_some_and(|n| n > 0) {
            self.episode_count = count;
        }
        self
    }

    /// The library row's reading, or none of it (no names, no offset,
    /// no count) when the row cannot be read.
    pub(crate) async fn load(db: &SqlitePool, series_id: i64) -> Self {
        match crate::models::series::get_by_id(db, series_id).await {
            Ok(Some(row)) => Self::of(db, &row).await,
            _ => Self::default(),
        }
    }

    pub(crate) fn anchors(&self) -> &SeriesAnchors {
        &self.anchors
    }

    /// How the series reads the release `title`, judged whole. `pack` is
    /// every file of it the client lists, the ones left out of the
    /// download too: the first files of a `14-38` pack fit a 25-episode
    /// sequel both ways, and only the rest say which it is.
    ///
    /// The series' own reading, [`Reading::Relative`] for a release in the
    /// series' own numbers ([`Self::numbers_are_own`]), or
    /// [`Reading::Absolute`] for one that counts on from the entries before
    /// it ([`Self::counts_on`]) or numbers the parts before the series and
    /// the series itself in one run ([`Self::is_numbered_through`]).
    pub(crate) fn numbering_of<'a>(
        &self,
        title: &str,
        pack: impl IntoIterator<Item = &'a str>,
    ) -> Numbering {
        if self.numbering.reading != Reading::Either {
            return self.numbering;
        }
        let release = release_title::parse(title);
        let mut numbers: HashSet<i32> = match numbering::season_tag(&release) {
            Some(_) => HashSet::new(),
            None => release.for_series(&self.anchors).episodes,
        };
        let mut in_files: Vec<i32> = Vec::new();
        for name in pack {
            if !auto_search::is_media_filename(name) || media::path_names_extras(name) {
                continue;
            }
            // A tag counts within its season and says nothing of the bare
            // numbers beside it.
            if let Some(span) = media::parse_file_path_for(name, &self.anchors)
                && span.season.is_none()
                && (!span.special || self.anchors.specials_are_episodes())
            {
                in_files.extend(span.episodes());
            }
        }
        let numbered_through = self.is_numbered_through(&release, &in_files);
        numbers.extend(in_files);
        let reading = if numbered_through || self.counts_on(&numbers) {
            Reading::Absolute
        } else if self.numbers_are_own(&release, numbers) {
            Reading::Relative
        } else {
            self.numbering.reading
        };
        Numbering {
            reading,
            ..self.numbering
        }
    }

    /// Whether the bare `numbers` of one release can only count on from the
    /// entries before the series ([`Numbering::counts_on_past_the_end`], and
    /// for a later part of a season [`Numbering::runs_into_the_series`]), by
    /// the episode count the grab knows.
    fn counts_on(&self, numbers: &HashSet<i32>) -> bool {
        let numbering = self.numbering.with_own_count(self.episode_count);
        let is_later_part = self.own_part.is_some() || numbering.tag_season.is_some();
        numbering.counts_on_past_the_end(numbers)
            || (is_later_part && numbering.runs_into_the_series(numbers))
    }

    /// Whether a pack holds the parts before the series and the series
    /// itself, its files numbered on from one part to the next: `Stone Ocean
    /// (Part 1+2+3)` with `01` to `38`, for a second part of 26 episodes after
    /// a first of 12.
    ///
    /// Its `01` to `12` are the first part's. Read file by file they are the
    /// series' own, and the numbers past its count a later series'. The
    /// numbers alone do not say so (`01` to `24` for a twelve-episode second
    /// season can be its two cours), so the title has to list the parts. The
    /// files have to agree: no number twice, as parts numbered apart have
    /// them, and a run as long as everything up to the series' last episode.
    /// A part of a season is left out, because a pack of that season can
    /// count from the season's start, and the offset counts from the show's.
    fn is_numbered_through(&self, release: &release_title::ParsedTitle, files: &[i32]) -> bool {
        let Some(own_part) = self.own_part.filter(|_| self.own_season == self.own_part) else {
            return false;
        };
        let Some(count) = self.episode_count.filter(|count| *count > 0) else {
            return false;
        };
        let offset = self.numbering.offset;
        let unique: HashSet<i32> = files.iter().copied().collect();
        self.numbering.reading == Reading::Either
            && release.seasons.parts.contains(&own_part)
            && release.seasons.parts.contains(&1)
            && unique.len() == files.len()
            && unique.iter().min().is_some_and(|first| *first <= offset)
            && unique
                .iter()
                .max()
                .is_some_and(|last| *last >= offset.saturating_add(count))
    }

    /// Whether a release holding the bare `numbers` counts in the series'
    /// own episodes, for a series that reads either way.
    ///
    /// A number past the offset can be an episode counted on from the
    /// entries before the series or one of its own: Naruto Shippuden has
    /// 220 episodes before it and 500 itself, so `311` is its episode 311
    /// or its 91. The number alone does not say, and the wrong reading
    /// replaces another episode's file. When the series has every number,
    /// they are its own, unless the release goes by the earlier entries'
    /// name alone (`Ranma 1/2 - 041` for the sequel AniList splits off),
    /// as releases that count on do, or is the next part of a show numbered
    /// through ([`Self::is_a_part_counted_on`]). With no episode count, or a
    /// number past it, nothing is decided here.
    pub(crate) fn numbers_are_own(
        &self,
        release: &release_title::ParsedTitle,
        numbers: impl IntoIterator<Item = i32>,
    ) -> bool {
        let numbers: HashSet<i32> = numbers.into_iter().collect();
        self.numbering.reading == Reading::Either
            && numbers
                .iter()
                .max()
                .is_some_and(|last| self.episode_count.is_some_and(|count| *last <= count))
            && !self.goes_by_an_earlier_name(release)
            && !self.is_a_part_counted_on(release, &numbers)
    }

    /// Whether a release is a pack that goes on where the entries before
    /// the series end, and nothing but a part marker says it is the series:
    /// `Stone Ocean (Part 2)` holding `13` to `24`, after a first part of 12.
    ///
    /// Groups number the parts of one show through, and call the pack by its
    /// part all the same. A pack in the series' own numbers would start
    /// there by chance only.
    pub(crate) fn is_a_part_counted_on(
        &self,
        release: &release_title::ParsedTitle,
        numbers: &HashSet<i32>,
    ) -> bool {
        self.numbering.reading == Reading::Either
            && numbers.len() > 1
            && numbers.iter().min() == Some(&(self.numbering.offset + 1))
            && !self.is_named_apart(release)
    }

    /// Whether a release gives the series' season (`S2 - 14` for "My Hero
    /// Academia Season 2", or for "Boku no Hero Academia 2").
    fn says_its_season(&self, release: &release_title::ParsedTitle) -> bool {
        let own = self.own_season.or(self.own_number);
        own.is_some() && release.season_hint() == own
    }

    /// Whether a release's name tells the series from the entries before it
    /// by more than a part: its season (`S2 - 14-25`), a word only its names
    /// have (`Naruto Shippuden 221-250`), or its name as written.
    fn is_named_apart(&self, release: &release_title::ParsedTitle) -> bool {
        if self.own_part.is_none() && !release.seasons.hint_only && self.says_its_season(release) {
            return true;
        }
        let words: HashSet<String> = release
            .series_title
            .as_deref()
            .map(|name| auto_search::name_words(name).collect())
            .unwrap_or_default();
        if self.earlier_words.is_empty() {
            return self.own_part.is_none()
                && self.own_season.is_none()
                && self.holds_an_own_name(&words);
        }
        self.goes_by_its_own_title(release)
            || self
                .words_of_its_own(&words)
                .any(|word| word != "s" && !is_sequence_word(word))
    }

    /// The release's words that the series' names have and the earlier
    /// entries' lack.
    fn words_of_its_own<'a>(
        &'a self,
        words: &'a HashSet<String>,
    ) -> impl Iterator<Item = &'a String> {
        words.iter().filter(|word| {
            is_name_word(word)
                && !self.earlier_words.contains(*word)
                && self.own_names.iter().any(|own| own.contains(*word))
        })
    }

    /// Whether one of the series' names is in `words` whole.
    fn holds_an_own_name(&self, words: &HashSet<String>) -> bool {
        self.own_names
            .iter()
            .any(|own| !own.is_empty() && own.is_subset(words))
    }

    /// Whether the release is called what the series is, down to the
    /// punctuation, and not what an earlier entry is.
    fn goes_by_its_own_title(&self, release: &release_title::ParsedTitle) -> bool {
        let names: Vec<String> = release
            .name_zones()
            .names
            .iter()
            .map(|name| as_written(name))
            .collect();
        !self.earlier_titles.is_empty()
            && names.iter().any(|name| self.own_titles.contains(name))
            && !names.iter().any(|name| self.earlier_titles.contains(name))
    }

    /// Whether the release's show name is the earlier entries' and says
    /// nothing of this one: no word of its own names, not its season or
    /// part.
    ///
    /// While the earlier names are not cached, a release goes by one unless
    /// it holds a name of the series whole. A year is no word of a name
    /// here: `Ranma 1/2 (1989)` is AniList's title of the sequel and what
    /// the whole show is called.
    pub(crate) fn goes_by_an_earlier_name(&self, release: &release_title::ParsedTitle) -> bool {
        let Some(name) = release.series_title.as_deref() else {
            return false;
        };
        !self.is_named_in(release)
            && (self.earlier_words.is_empty()
                || !auto_search::series_title_names_more(&without_years(name), &self.earlier_words))
    }

    /// Whether the release's show name says that it is this entry: by its
    /// season or part, or by a name or word of its own. A name that is
    /// nobody's (`SPYxFAMILY`) is not [`Self::goes_by_an_earlier_name`]
    /// either: it says nothing.
    pub(crate) fn is_named_in(&self, release: &release_title::ParsedTitle) -> bool {
        let Some(name) = release.series_title.as_deref() else {
            return false;
        };
        let says_its_part = self.own_part.is_some() && release.seasons.part == self.own_part;
        if self.says_its_season(release) || says_its_part || self.goes_by_its_own_title(release) {
            return true;
        }
        let words: HashSet<String> = auto_search::name_words(&without_years(name)).collect();
        if self.earlier_words.is_empty() {
            return self.holds_an_own_name(&words);
        }
        self.words_of_its_own(&words).next().is_some()
    }

    /// Whether `title` numbers the series' own episodes and `episode` is
    /// none of them. The search gate reads a number both ways, so a
    /// `311-352` pack turns up for episode 91.
    pub(crate) fn names_other_episodes(&self, title: &str, episode: i32) -> bool {
        let release = release_title::parse(title);
        let numbers = release.for_series(&self.anchors).episodes;
        numbering::season_tag(&release).is_none()
            && !numbers.contains(&episode)
            && self.numbers_are_own(&release, numbers)
    }
}

/// What a grab is for, in [`grab_episode_list`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrabFor {
    /// One episode was searched for or clicked.
    Episode(i32),
    /// A search for the series as one release (`SearchTarget::Single`: a
    /// movie, an OVA entry). A non-batch release that names nothing is
    /// its episode 1, the slot the import gives a lone unnumbered file.
    Single,
    /// A batch picked from a list, or a release linked to the series
    /// after the fact.
    Whole,
}

/// Most episodes a pack that names none records from the series'
/// count: a garbage AniList count must not write a million tag rows.
const WHOLE_SERIES_CAP: i32 = 1000;

/// The series-relative episodes `title` names for `series`. A tag
/// (`S02E05`) is relative already. Otherwise a run past
/// `cumulative_prior_episodes` is absolute, judged on its first number
/// the way the import judges a file (`fallback_ep_offset`), unless the
/// episode that was searched for (`searched`) shows which numbering
/// the release used.
pub(crate) fn relative_title_episodes(
    title: &str,
    series: &GrabSeries,
    searched: Option<i32>,
) -> Vec<i32> {
    relative_episodes(title, &release_title::parse(title), series, searched, true)
        .unwrap_or_default()
}

/// [`relative_title_episodes`] over an already parsed title. A real tag
/// (`S02E05`) is relative, as the import reads it, unless it names the
/// TVDB season the entry sits in (`Numbering::tag_season`); so, for a single
/// release, is a season-bound run (`S2 - 05`) that fits the series'
/// episode count (the import's `claimed_ep_offset`). A pack's files are
/// read with no claim, so for a pack only the tag counts. Otherwise a run
/// past `cumulative_prior_episodes` is absolute, judged on its first
/// number (`fallback_ep_offset`), unless `searched` shows the numbering or
/// the release counts in the series' own episodes
/// ([`GrabSeries::numbers_are_own`]). A range that can only count on says its
/// numbering itself, whatever was searched ([`GrabSeries::counts_on`]).
///
/// That is `Reading::Either`. A series with one reading reads every bare run
/// that way, tags aside: a split part's `- 07` is its episode 6 whatever was
/// searched, and `01-12` is `1-11` with 1st STAGE's `01` dropped.
///
/// `None` for a tag that can't be read ([`TagReading::Unsure`]).
fn relative_episodes(
    title: &str,
    parsed: &release_title::ParsedTitle,
    series: &GrabSeries,
    searched: Option<i32>,
    pack: bool,
) -> Option<Vec<i32>> {
    let numbers = parsed.for_series(&series.anchors).episodes;
    let mut raw: Vec<i32> = numbers.iter().copied().collect();
    raw.sort_unstable();
    let (Some(&first), Some(&last)) = (raw.first(), raw.last()) else {
        return Some(raw);
    };
    let cumulative = series.numbering.offset;
    let claim = parsed.episodes.as_ref();
    let tag = numbering::season_tag(parsed);
    // `S23E01` of a show in one entry is its episode 1156. Not a run over
    // two seasons, which has no one count.
    let later = tag
        .filter(|_| parsed.seasons.numbers.len() == 1)
        .zip(series.one_entry.as_ref())
        .map(|(season, entry)| {
            let tagged = Tagged {
                name: title,
                first,
                last,
            };
            let single = Single {
                title,
                claimed: searched.as_slice(),
                posted: series.posted,
            };
            entry.read(season, &[tagged], (!pack).then_some(single))
        });
    let numbering = match later {
        Some(TagReading::Unsure) => return None,
        Some(TagReading::CountsOn(tags)) => series.numbering.with_tag_season(Some(tags)),
        Some(TagReading::AsEver) | None => series.numbering,
    };
    let bound_and_fits = !pack
        && claim.is_some_and(|c| c.season.is_some())
        && series.episode_count.is_some_and(|n| last <= n);
    let specials_before = (tag == Some(0))
        .then(|| series.own_specials_before(title, &raw))
        .flatten();
    let offset = match series.numbering.reading {
        _ if specials_before.is_some() => specials_before.unwrap_or(0),
        // A tag counts within its season, unless it names the TVDB season
        // the entry starts part-way into (`S06E07`), or a later one of its
        // own.
        _ if tag.is_some() => numbering.file_offset(tag, first),
        Reading::Relative => 0,
        Reading::Absolute => series.numbering.file_offset(None, first),
        Reading::Either if series.counts_on(&numbers) => cumulative,
        Reading::Either => match searched {
            _ if bound_and_fits => 0,
            Some(ep) if raw.contains(&ep) => 0,
            Some(ep) if cumulative > 0 && raw.contains(&ep.saturating_add(cumulative)) => {
                cumulative
            }
            _ if series.numbers_are_own(parsed, raw.iter().copied()) => 0,
            _ => post_processing::fallback_ep_offset(first, cumulative),
        },
    };
    // A single release whose run reaches back past the offset (`- 01-02`
    // for a split part) is one file the import refuses
    // (`resolve_episode`: its first episode is no slot), so it records
    // nothing; a pack only loses the earlier part's numbers.
    let counts_on = series.numbering.reading == Reading::Absolute
        || tag.is_some_and(|season| numbering.tag_counts_on(season));
    if counts_on && !pack && first - offset <= 0 {
        return Some(Vec::new());
    }
    Some(
        raw.into_iter()
            .map(|n| n - offset)
            .filter(|n| *n > 0)
            .collect(),
    )
}

/// The episodes a grab records (the row's list and its `grabbed` tags),
/// series-relative, so a sequel's pack `25-48` is its episodes 1-24. One
/// episode searched for or clicked: the run a single release's title names
/// around it (`- 05-06`, one file holding both), else that episode alone. A
/// pack: the episodes its title names, else every episode of the series (up to
/// [`WHOLE_SERIES_CAP`]), unless the title is a special, an extra or a half
/// episode. A [`GrabFor::Single`] release that names nothing is episode 1. A
/// release whose tag can't be read records only the episode it was picked for.
///
/// For a batch the searched episode does not pick the numbering: the
/// import's pack preflight reads every file without it.
pub(crate) fn grab_episode_list(
    title: &str,
    series: &GrabSeries,
    target: GrabFor,
    is_batch: bool,
) -> Vec<i32> {
    let parsed = release_title::parse(title);
    // The flag may come from a reader that knew no series.
    let is_batch = is_batch && !parsed.is_one_episode_of(&series.anchors);
    let searched = match target {
        GrabFor::Episode(ep) if !is_batch => Some(ep),
        _ => None,
    };
    let Some(relative) = relative_episodes(title, &parsed, series, searched, is_batch) else {
        return searched.into_iter().collect();
    };
    let names_no_slot = parsed.extra
        || parsed.half_episode
        || (parsed.is_special_for(&series.anchors) && !series.anchors.specials_are_episodes());
    match target {
        GrabFor::Episode(ep) if !is_batch => {
            // Another of the show's specials picked for a film is filed under
            // its own number, which the import has to find on the list.
            let another_special = series.episode_count == Some(1)
                && series.anchors.specials_are_episodes()
                && parsed.is_season_zero()
                && !relative.is_empty();
            if (relative.contains(&ep) || another_special)
                && relative.len() <= media::MAX_FILE_SPAN as usize
            {
                relative
            } else {
                vec![ep]
            }
        }
        _ if !relative.is_empty() => relative,
        _ if names_no_slot => Vec::new(),
        _ if is_batch && series.episode_count.is_some_and(|n| n > 0) => {
            (1..=series.episode_count.unwrap_or(0).min(WHOLE_SERIES_CAP)).collect()
        }
        GrabFor::Episode(ep) => vec![ep],
        // A movie or a one-episode entry's release is its episode 1; a
        // longer OVA / ONA entry's release naming nothing is the entry.
        GrabFor::Single if !is_batch => match series.episode_count {
            Some(n) if n > 1 => (1..=n.min(WHOLE_SERIES_CAP)).collect(),
            _ => vec![1],
        },
        GrabFor::Whole if series.episode_count == Some(1) => vec![1],
        GrabFor::Single | GrabFor::Whole => Vec::new(),
    }
}

/// The episodes of `row` that a release holds whose tag only the day it was
/// `posted` explains. None for one that is read without it, or not at all.
pub(crate) async fn episodes_by_day(
    db: &SqlitePool,
    row: &Series,
    title: &str,
    posted: Option<time::Date>,
) -> Vec<i32> {
    if posted.is_none() {
        return Vec::new();
    }
    let series = GrabSeries::of(db, row).await;
    let parsed = release_title::parse(title);
    if relative_episodes(title, &parsed, &series, None, false).is_some() {
        return Vec::new();
    }
    grab_episode_list(title, &series.posted(posted), GrabFor::Whole, false)
}

/// Which numbering a grab's recorded episode list is in, against the
/// series' current reading ([`grab_list_numbering`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListNumbering {
    /// The series' reading: the list was recorded with it, or the series
    /// has no single absolute reading to tell numberings apart by.
    Series,
    /// The title's own numbers, recorded before the split was stored: a
    /// Search-page grab that auto-adds a split part records `- 07` as
    /// `[7]` before the detached refresh stores the offset.
    TitlesOwn,
    /// The title names no episode, so it cannot say: a click on an
    /// episode, or the picker's files, before or after the split was
    /// stored.
    Undecided,
}

/// How a grab's recorded `list` reads for `series`. Only the single absolute
/// reading has two numberings to tell apart; under [`Reading::Either`] the
/// import's claim rule reads both. The title decides: a list it reproduces
/// under the series' reading is [`ListNumbering::Series`], one it reproduces
/// with no offset is [`ListNumbering::TitlesOwn`], and a title naming no
/// episode either way is [`ListNumbering::Undecided`].
pub(crate) fn grab_list_numbering(
    title: &str,
    list: &[i32],
    series: &GrabSeries,
    is_batch: bool,
) -> ListNumbering {
    if series.numbering.reading != Reading::Absolute || list.is_empty() {
        return ListNumbering::Series;
    }
    let mut recorded = list.to_vec();
    recorded.sort_unstable();
    recorded.dedup();
    let read = |series: &GrabSeries| {
        let mut eps = grab_episode_list(title, series, GrabFor::Whole, is_batch);
        eps.sort_unstable();
        eps.dedup();
        eps
    };
    let now = read(series);
    if now == recorded {
        return ListNumbering::Series;
    }
    let before = read(&GrabSeries {
        numbering: Numbering::relative(),
        ..series.clone()
    });
    if before == recorded {
        ListNumbering::TitlesOwn
    } else if now.is_empty() && before.is_empty() {
        ListNumbering::Undecided
    } else {
        ListNumbering::Series
    }
}

/// The library slots a file's parsed span lands in, by the import's rule
/// (`resolve_episode`): a `SxxExx` name is already relative, and a bare number
/// is read as the numbering says. None for a file it can't place.
pub(crate) fn file_slot_episodes(
    span: crate::services::media::EpisodeSpan,
    numbering: impl Into<Numbering>,
) -> impl Iterator<Item = i32> {
    let numbering = numbering.into();
    let offset = numbering.file_offset(numbering.season_of(&span), span.first);
    // The import gives a span whose first episode is no slot nothing at
    // all (`resolve_episode`), a split part's `01-02` included.
    let first = span.first - offset;
    let read = first > 0 && !numbering.is_unread(&span);
    let last = if read { span.last - offset } else { 0 };
    first.max(1)..=last
}

/// The `group` the picker stored in the pending row's release
/// metadata, empty when absent.
fn release_group_from_metadata(release_metadata_json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(release_metadata_json)
        .ok()
        .and_then(|v| v.get("group").and_then(|g| g.as_str()).map(str::to_string))
        .unwrap_or_default()
}

/// Resolves the parent's detail and runs `expand_from_picked_files`.
#[allow(clippy::too_many_arguments)]
async fn run_auto_expand(
    db: SqlitePool,
    info_hash: String,
    series_id: i64,
    ep_nums: Vec<i32>,
    grab_id: i64,
    title: String,
    filenames: Vec<String>,
    whole_list: Vec<String>,
    numbering: Numbering,
) {
    // A MAL-fallback series (negative id) gets a Jikan-shaped detail;
    // `expand_from_picked_files` skips it.
    let anilist_id =
        match sqlx::query_scalar::<_, i64>("SELECT anilist_id FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_optional(&db)
            .await
        {
            Ok(Some(id)) => id,
            Ok(None) => {
                logger::warn(
                    &db,
                    LogCategory::Grab,
                    "auto-expand: series row vanished between grab-row write and detail fetch",
                    &format!("series_id={} hash={}", series_id, info_hash),
                )
                .await;
                return;
            }
            Err(e) => {
                logger::warn(
                    &db,
                    LogCategory::Grab,
                    "auto-expand: DB error resolving series_id",
                    &format!("{} ({})", e, info_hash),
                )
                .await;
                return;
            }
        };

    let detail = match anilist::get_anime_detail_with_options(anilist_id, None, false).await {
        Ok(d) => d,
        Err(e) => {
            logger::info(
                &db,
                LogCategory::Grab,
                "auto-expand: AL detail fetch failed; post-processing will retry at import time",
                &format!("{} ({})", e, info_hash),
            )
            .await;
            return;
        }
    };

    let ctx = AutoExpandGrabContext {
        classification: ClassificationResult::unknown(),
        release_group: String::new(),
        size_bytes: 0,
    };
    let newly_added = auto_expand::expand_from_picked_files(
        &db,
        &filenames,
        &whole_list,
        &detail,
        series_id,
        &ep_nums,
        grab_id,
        &title,
        &ctx,
        numbering,
    )
    .await;
    if newly_added > 0 {
        logger::info(
            &db,
            LogCategory::Grab,
            &format!("grab auto-expand added {newly_added} sibling series from '{title}'"),
            &info_hash,
        )
        .await;
    } else {
        // Logged at debug, so "did auto-expand run?" has an answer.
        logger::debug(
            &db,
            LogCategory::Grab,
            &format!("grab auto-expand detected no siblings in '{title}'"),
            &info_hash,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::numbering::TagSeason;

    /// A series known only by its absolute-numbering offset.
    fn offset(cumulative_prior_episodes: i32) -> GrabSeries {
        GrabSeries {
            numbering: Numbering::either(cumulative_prior_episodes),
            ..GrabSeries::default()
        }
    }
    use crate::test_support::{
        NARUTO_SHIPPUDEN, STONE_OCEAN_2, Sequel, THE_OUTCAST_2, TITAN_3_PART_2,
        build_test_app_state, in_memory_pool, seed_sequel, seed_series,
    };

    /// The list handed to auto-expand keeps every file in its place, so a
    /// route written from it holds the client's own file indices.
    #[test]
    fn a_selection_keeps_every_file_in_its_place() {
        let files = [
            "README.txt",
            "[G] Show - 01.mkv",
            "[G] Show - 02.mkv",
            "[G] Show II - 01.mkv",
        ];
        let names = selected_file_names(files, &[1, 3]);
        assert_eq!(
            names,
            vec!["", "[G] Show - 01.mkv", "", "[G] Show II - 01.mkv"]
        );
        assert_eq!(names.len(), files.len());
        // An index past the list is nobody's file.
        assert_eq!(selected_file_names(["a.mkv"], &[0, 7]), vec!["a.mkv"]);
        // The episodes a commit records are still the ticked files'.
        assert_eq!(
            episode_numbers_for_commit("[G] Show (Batch)", &names, &GrabSeries::default()),
            vec![1]
        );
    }

    fn pending_grab_for(series_id: Option<i64>, info_hash: &str) -> PendingGrab {
        PendingGrab {
            preview_id: "pv-1".to_string(),
            wanted_indices_json: String::new(),
            info_hash: info_hash.to_string(),
            client_kind: "qbittorrent".to_string(),
            indexer_id: None,
            series_id,
            created_at: 0,
            heartbeat_at: 0,
            file_list_json: String::new(),
            release_metadata_json: String::new(),
            error_message: String::new(),
            we_added_torrent: true,
            download_client_id: None,
        }
    }

    #[tokio::test]
    async fn commit_returns_none_when_pending_grab_has_no_series_id_and_no_title() {
        // No series and no title (the callers pass the info hash): nothing to
        // look up, so no row.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(None, "deadbeef");
        let result = commit_grab_and_expand(&state, &row, vec![], "deadbeef", false)
            .await
            .unwrap();
        assert!(result.is_none());
        // Nothing was written.
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn commit_links_a_grab_with_no_series_to_the_series_its_title_names() {
        // The Search page's picker (and its walkaway commit) carries no series.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 4242, "Linked Show").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(None, "deadbeef");
        let filenames = vec![
            "[Group] Linked Show - 01 [1080p].mkv".to_string(),
            "[Group] Linked Show - 02 [1080p].mkv".to_string(),
        ];
        let grab_id = commit_grab_and_expand(
            &state,
            &row,
            filenames,
            "[Group] Linked Show - 01-02 [1080p]",
            true,
        )
        .await
        .unwrap()
        .expect("a grab row");
        let recorded: (i64, String) =
            sqlx::query_as("SELECT series_id, episode_numbers FROM grabbed_torrents WHERE id = ?")
                .bind(grab_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(recorded, (series_id, "[1,2]".to_string()));
    }

    #[tokio::test]
    async fn commit_returns_none_when_release_title_is_empty() {
        // An empty title writes no row: post-processing names files from it.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "deadbeef");
        let result = commit_grab_and_expand(&state, &row, vec!["a.mkv".into()], "  ", false)
            .await
            .unwrap();
        assert!(result.is_none());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn commit_writes_grab_row_with_parsed_episode_numbers() {
        // Empty `filenames` keeps the auto-expand spawn from running (it needs a
        // non-empty name), so the test is deterministic.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 100, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "abcdef0001");
        let id = commit_grab_and_expand(
            &state,
            &row,
            vec![], // empty so auto_expand spawn doesn't fire
            "[GroupX] Show - 01 [1080p].mkv",
            false,
        )
        .await
        .unwrap()
        .expect("commit should succeed and return a grab id");

        let (got_hash, got_series, got_eps): (String, i64, String) = sqlx::query_as(
            "SELECT hash, series_id, episode_numbers FROM grabbed_torrents WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(got_hash, "abcdef0001");
        assert_eq!(got_series, series_id);
        assert_eq!(got_eps, "[1]", "parsed episode numbers should round-trip");

        // The grab's episode reads as downloading from now on.
        let state_row: Option<String> = sqlx::query_scalar(
            "SELECT state FROM episode_quality_tags WHERE series_id = ? AND episode_number = 1",
        )
        .bind(series_id)
        .fetch_optional(&db)
        .await
        .unwrap();
        assert_eq!(state_row.as_deref(), Some("grabbed"));
    }

    #[test]
    fn commit_episodes_come_from_the_selected_files_when_they_parse() {
        let title = "[Group] Show - 01-12 (BD 1080p) [Batch]";
        let picked = vec![
            "Show/[Group] Show - 02 (BD 1080p).mkv".to_string(),
            "Show/[Group] Show - 03 (BD 1080p).mkv".to_string(),
            "Show/Extras/[Group] Show - NCOP1.mkv".to_string(),
            "Show/readme.txt".to_string(),
        ];
        assert_eq!(
            episode_numbers_for_commit(title, &picked, &offset(0)),
            vec![2, 3]
        );
        // No selected file parses: the title's range stands.
        let unnumbered = vec!["Show/movie.mkv".to_string()];
        assert_eq!(
            episode_numbers_for_commit(title, &unnumbered, &offset(0)),
            (1..=12).collect::<Vec<i32>>()
        );
        // A single-file release: file and title agree.
        assert_eq!(
            episode_numbers_for_commit(
                "[Group] Show - 05 (1080p).mkv",
                &["[Group] Show - 05 (1080p).mkv".to_string()],
                &offset(0)
            ),
            vec![5]
        );
    }

    #[test]
    fn a_pick_of_specials_only_is_a_grab_for_no_episode() {
        // One OVA from a twelve-episode pack tags none of the twelve.
        let title = "[Group] Show - 01-12 (BD 1080p) [Batch]";
        let ova = vec!["Show/[Group] Show - OVA 01 (BD 1080p).mkv".to_string()];
        assert!(episode_numbers_for_commit(title, &ova, &offset(0)).is_empty());
        // A special beside an episode: only the episode counts.
        let mixed = vec![
            "Show/[Group] Show - OVA 01 (BD 1080p).mkv".to_string(),
            "Show/[Group] Show - 04 (BD 1080p).mkv".to_string(),
        ];
        assert_eq!(
            episode_numbers_for_commit(title, &mixed, &offset(0)),
            vec![4]
        );
        // A pack of specials whose marker ends the show's name.
        let show = GrabSeries {
            anchors: SeriesAnchors::new(&["Show Title"]),
            ..GrabSeries::default()
        };
        let oads = vec!["[Group] Show Title OAD - 08 [1080p].mkv".to_string()];
        assert!(
            episode_numbers_for_commit(
                "[Group] Show Title OAD - 01 ~ 08 [1080p][BATCH]",
                &oads,
                &show
            )
            .is_empty()
        );
    }

    #[test]
    fn commit_episodes_are_series_relative_for_absolute_numbered_files() {
        // Season 2 (24 prior episodes) shipped as `25..48`: the row
        // records what the Wanted page asked for and the import files.
        let title = "[Group] Show - 25-48 (BD 1080p) [Batch]";
        let picked = vec![
            "Show/[Group] Show - 25 (BD 1080p).mkv".to_string(),
            "Show/[Group] Show - 27 (BD 1080p).mkv".to_string(),
        ];
        assert_eq!(
            episode_numbers_for_commit(title, &picked, &offset(24)),
            vec![1, 3]
        );
        // The title fallback takes the same offset.
        let unnumbered = vec!["Show/movie.mkv".to_string()];
        assert_eq!(
            episode_numbers_for_commit(title, &unnumbered, &offset(24)),
            (1..=24).collect::<Vec<i32>>()
        );
        // A `SxxExx` name is already relative; a number under the
        // offset is a first-season file and stays as it is.
        let relative = vec![
            "Show/Show - S02E02.mkv".to_string(),
            "Show/[Group] Show - 03 (BD 1080p).mkv".to_string(),
        ];
        assert_eq!(
            episode_numbers_for_commit(title, &relative, &offset(24)),
            vec![2, 3]
        );
    }

    #[tokio::test]
    async fn commit_handles_unparseable_title_with_empty_episode_list() {
        // A title with no number tokens records an empty list.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 200, "Movie").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "unparseable01");
        let id = commit_grab_and_expand(&state, &row, vec![], "Some Movie [1080p]", false)
            .await
            .unwrap()
            .expect("commit should succeed even with unparseable title");
        let eps: String =
            sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(eps, "[]");
    }

    /// A release that is a `pending` grab already gets no second row.
    /// For its own series the commit joins that grab, by hand: the
    /// picked episodes go onto its list and are tagged, and a grab Ryokan
    /// began by itself is the person's from then on. For another series
    /// nothing is recorded.
    #[tokio::test]
    async fn commit_joins_the_pending_grab_of_its_own_series_and_no_other() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 300, "Show").await;
        let other = seed_series(&db, 301, "Other Show").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "dup-hash-1");

        let first = commit_grab_and_expand(&state, &row, vec![], "[G] Show - 01.mkv", false)
            .await
            .unwrap()
            .expect("first commit");
        // As an automatic path leaves the grab it began.
        sqlx::query("UPDATE grabbed_torrents SET automatic = 1 WHERE id = ?")
            .bind(first)
            .execute(&db)
            .await
            .unwrap();

        let second = commit_grab_and_expand(&state, &row, vec![], "[G] Show - 01-02.mkv", false)
            .await
            .unwrap();
        assert_eq!(second, Some(first), "the same grab, joined");
        let (count, episodes): (i64, String) = sqlx::query_as(
            "SELECT COUNT(*), MAX(episode_numbers) FROM grabbed_torrents \
             WHERE hash = 'dup-hash-1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!((count, episodes.as_str()), (1, "[1,2]"));
        assert!(!grabbed_torrents::is_automatic(&db, first).await);
        let tagged: Vec<i32> = sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags \
             WHERE series_id = ? AND state = 'grabbed' ORDER BY episode_number",
        )
        .bind(series_id)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(tagged, vec![1, 2]);

        let elsewhere = pending_grab_for(Some(other), "dup-hash-1");
        let third = commit_grab_and_expand(&state, &elsewhere, vec![], "[G] Show - 01.mkv", false)
            .await
            .unwrap();
        assert!(third.is_none(), "another series' download is not joined");
        let tagged_elsewhere: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
                .bind(other)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(tagged_elsewhere, 0);
    }

    /// The grab says whether there was a choice, and which files were
    /// ticked: a client can forget them. A pick that joins a grab under way
    /// skips nothing: only where that one was narrowed is there a choice.
    #[tokio::test]
    async fn commit_says_whether_a_person_chose_among_the_files() {
        const TITLE: &str = "[G] Show 01-02 [1080p]";
        let one = ["", "[G] Show - 02.mkv"];
        let both = ["[G] Show - 01.mkv", "[G] Show - 02.mkv"];
        // (files, what the grab it joins says of its narrowing, chosen,
        // the ticked files)
        for (files, joins, chosen, ticked) in [
            (one, None, true, Some(vec![1])),
            (both, None, false, Some(vec![0, 1])),
            (one, Some(0), false, None),
            (both, Some(2), true, None),
        ] {
            let db = in_memory_pool().await;
            let series_id = seed_series(&db, 300, "Show").await;
            let state = build_test_app_state(db.clone(), None);
            let row = pending_grab_for(Some(series_id), "chosen-hash");
            if let Some(narrowing) = joins {
                grabbed_torrents::record_grab(&db, "chosen-hash", TITLE, series_id, &[1], true)
                    .await
                    .unwrap()
                    .unwrap();
                sqlx::query("UPDATE grabbed_torrents SET narrowing_owed = ?")
                    .bind(narrowing)
                    .execute(&db)
                    .await
                    .unwrap();
            }
            let files = files.map(String::from).to_vec();
            let id = commit_grab_and_expand(&state, &row, files, TITLE, true)
                .await
                .unwrap()
                .expect("commit");
            assert_eq!(
                grabbed_torrents::files_were_picked(&db, id).await.unwrap(),
                chosen,
                "{joins:?} {chosen}"
            );
            let on_the_row = || async {
                let pick = grabbed_torrents::pick_of(&db, id).await.unwrap();
                pick.and_then(|pick| pick.files)
            };
            assert_eq!(on_the_row().await, ticked, "{joins:?} {chosen}");
            // Picked once more while it downloads.
            let more = vec!["[G] Show - 01.mkv".to_string(), String::new()];
            commit_grab_and_expand(&state, &row, more, TITLE, true)
                .await
                .unwrap()
                .expect("join");
            let with_more = ticked.map(|_| vec![0, 1]);
            assert_eq!(on_the_row().await, with_more, "{joins:?} {chosen}");

            // Grabbed afresh after its import, it starts with no choice.
            sqlx::query("UPDATE grabbed_torrents SET state = 'imported'")
                .execute(&db)
                .await
                .unwrap();
            grabbed_torrents::record_grab(&db, "chosen-hash", TITLE, series_id, &[1], true)
                .await
                .unwrap()
                .unwrap();
            assert!(!grabbed_torrents::files_were_picked(&db, id).await.unwrap());
            assert_eq!(on_the_row().await, None);
        }
    }

    /// A pack picked by hand over episodes the library has is in each one's
    /// history. The rows go on describing the files once it is cancelled.
    #[tokio::test]
    async fn commit_records_a_pack_over_episodes_with_a_file() {
        const PACK: &str = "[G] Show 01-02 [1080p]";
        const SINGLE: &str = "[H] Show - 01 [720p]";
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 300, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        crate::models::episode_tags::record_grab(
            &db,
            series_id,
            1,
            &crate::services::source::classify_release_sync(SINGLE, None),
            SINGLE,
            "H",
            1,
            false,
        )
        .await
        .unwrap();
        for table in ["episode_quality_tags", "episode_grab_history"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET state = 'completed'"
            )))
            .execute(&db)
            .await
            .unwrap();
        }
        let of_episode_1 = || async {
            let tags = crate::models::episode_tags::get_for_series(&db, series_id)
                .await
                .unwrap();
            let history: Vec<(String, String)> = sqlx::query_as(
                "SELECT release_title, state FROM episode_grab_history \
                 WHERE series_id = ? AND episode_number = 1 ORDER BY id",
            )
            .bind(series_id)
            .fetch_all(&db)
            .await
            .unwrap();
            let tag = &tags[&1];
            (tag.release_title.clone(), tag.state.clone(), history)
        };
        let line = |title: &str, state: &str| (title.to_string(), state.to_string());
        let row = pending_grab_for(Some(series_id), "pack-hash");
        let files = || vec!["[G] Show - 01.mkv".into(), "[G] Show - 02.mkv".into()];

        let grab_id = commit_grab_and_expand(&state, &row, files(), PACK, true)
            .await
            .unwrap()
            .expect("commit");
        let downloading = (
            PACK.to_string(),
            "grabbed".to_string(),
            vec![line(SINGLE, "completed"), line(PACK, "grabbed")],
        );
        assert_eq!(of_episode_1().await, downloading);

        // Picked once more while it downloads, it is not listed twice.
        commit_grab_and_expand(&state, &row, files(), PACK, true)
            .await
            .unwrap()
            .expect("join");
        assert_eq!(of_episode_1().await, downloading);

        crate::models::episode_tags::end_rows_of_grab(
            &db,
            grab_id,
            series_id,
            PACK,
            crate::models::episode_tags::GrabEnd::Removed,
        )
        .await
        .unwrap();
        assert_eq!(
            of_episode_1().await,
            (
                SINGLE.to_string(),
                "completed".to_string(),
                vec![line(SINGLE, "completed"), line(PACK, "removed")],
            )
        );
    }

    #[tokio::test]
    async fn commit_stamps_download_client_id_from_pending_grab() {
        // Without the stamp, an import from a non-default client would go
        // through the torrent default.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 500, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let mut row = pending_grab_for(Some(series_id), "stamp-hash");
        row.download_client_id = Some(7);
        let id = commit_grab_and_expand(&state, &row, vec![], "[G] Show - 01.mkv", false)
            .await
            .unwrap()
            .expect("commit");
        let stamped: Option<i64> =
            sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(stamped, Some(7));
    }

    #[tokio::test]
    async fn commit_leaves_download_client_id_null_when_pending_row_has_none() {
        // A pending row with no client captured stamps NULL.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 501, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "null-stamp-hash");
        let id = commit_grab_and_expand(&state, &row, vec![], "[G] Show - 02.mkv", false)
            .await
            .unwrap()
            .expect("commit");
        let stamped: Option<i64> =
            sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(stamped, None);
    }

    #[tokio::test]
    async fn commit_writes_is_batch_flag_into_grab_row() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 400, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "batch-hash");
        let id = commit_grab_and_expand(&state, &row, vec![], "[G] Show 01-12 Batch [1080p]", true)
            .await
            .unwrap()
            .expect("commit");
        let is_batch: i64 =
            sqlx::query_scalar("SELECT is_batch FROM grabbed_torrents WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(is_batch, 1);
    }
    /// A series known by one name, its offset and its episode count.
    fn series(
        name: &str,
        cumulative_prior_episodes: i32,
        episode_count: Option<i32>,
    ) -> GrabSeries {
        GrabSeries {
            anchors: SeriesAnchors::new(&[name]),
            numbering: Numbering::either(cumulative_prior_episodes),
            episode_count,
            ..GrabSeries::default()
        }
    }

    /// Steel Ball Run 2nd - 3rd STAGE, offset 1 from its split, reads every
    /// bare number absolute only.
    fn split_part() -> GrabSeries {
        GrabSeries {
            anchors: SeriesAnchors::new(&["Steel Ball Run"]),
            numbering: Numbering::resolve(
                1,
                numbering::OffsetSource::Split,
                numbering::NumberingSetting::Automatic,
            )
            .with_tag_season(Some(TagSeason {
                season: 6,
                prior: 1,
            })),
            episode_count: Some(11),
            ..GrabSeries::default()
        }
    }

    #[test]
    fn a_split_part_records_the_absolute_reading_only() {
        let sbr = split_part();
        let weekly = "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 06 [1080p NF WEBRip HEVC AAC][MultiSub][01519664]";
        // Searched for episode 5, `- 06` is episode 5.
        assert_eq!(
            grab_episode_list(weekly, &sbr, GrabFor::Episode(5), false),
            vec![5]
        );
        // Linked after the fact (Search page, RSS), the same.
        assert_eq!(
            grab_episode_list(weekly, &sbr, GrabFor::Whole, false),
            vec![5]
        );
        // A pack is 1-11; 1st STAGE's `01` is no episode of this series.
        assert_eq!(
            grab_episode_list(
                "[Group] JoJo no Kimyou na Bouken: Steel Ball Run - 01-12 [1080p]",
                &sbr,
                GrabFor::Whole,
                true
            ),
            (1..=11).collect::<Vec<_>>()
        );
        // A season tag stays the tag's own number.
        assert_eq!(
            grab_episode_list(
                "[Group] Steel Ball Run S01E06 [1080p]",
                &sbr,
                GrabFor::Whole,
                false
            ),
            vec![6]
        );
        // The picker's file reading agrees with the import's.
        let span = |n: i32| crate::services::media::EpisodeSpan::single(None, n);
        assert_eq!(
            file_slot_episodes(span(7), sbr.numbering).collect::<Vec<_>>(),
            vec![6]
        );
        assert!(file_slot_episodes(span(1), sbr.numbering).next().is_none());
        assert_eq!(
            file_slot_episodes(
                crate::services::media::EpisodeSpan::single(Some(1), 6),
                sbr.numbering
            )
            .collect::<Vec<_>>(),
            vec![6]
        );
    }

    /// A later cour with a rule's offset that TVDB keeps in the earlier
    /// cour's season (12 before it, TVDB season 1) records a tag of that
    /// season counting on, as the import files it.
    #[test]
    fn a_later_cour_records_its_tvdb_season_tags_counting_on() {
        let cour = GrabSeries {
            anchors: SeriesAnchors::new(&["Show Title"]),
            numbering: Numbering::resolve(
                12,
                numbering::OffsetSource::Rule,
                numbering::NumberingSetting::Automatic,
            )
            .with_tag_season(Some(TagSeason {
                season: 1,
                prior: 12,
            })),
            episode_count: Some(13),
            ..GrabSeries::default()
        };
        let list = |title: &str, grab_for, pack| grab_episode_list(title, &cour, grab_for, pack);
        assert_eq!(
            list(
                "[Group] Show Title - S01E14 [1080p]",
                GrabFor::Episode(2),
                false
            ),
            vec![2]
        );
        assert_eq!(
            list("[Group] Show Title - S01E13 [1080p]", GrabFor::Whole, false),
            vec![1]
        );
        assert!(list("[Group] Show Title - S01E05 [1080p]", GrabFor::Whole, false).is_empty());
        assert_eq!(
            list(
                "[Group] Show Title - S01E13-E25 [BD 1080p]",
                GrabFor::Whole,
                true
            ),
            (1..=13).collect::<Vec<_>>()
        );
        assert_eq!(
            list("[Group] Show Title - S02E05 [1080p]", GrabFor::Whole, false),
            vec![5],
            "another season's tag counts within it"
        );
        let span = |season, n| crate::services::media::EpisodeSpan::single(season, n);
        assert_eq!(
            file_slot_episodes(span(Some(1), 25), cour.numbering).collect::<Vec<_>>(),
            vec![13]
        );
        // The picker's files, for a release whose markers count as tags.
        let marked = |series: &GrabSeries, n: i32| {
            episode_numbers_for_commit("", &[format!("[Group] Show Title S1 - {n}.mkv")], series)
        };
        let as_tags = cour
            .clone()
            .with_numbering(cour.numbering.with_marks_as_tags());
        assert_eq!(marked(&as_tags, 25), vec![13]);
        assert!(marked(&as_tags, 12).is_empty(), "the first cour's");
        assert_eq!(marked(&cour, 12), vec![12]);
        assert!(
            file_slot_episodes(span(Some(1), 12), cour.numbering)
                .next()
                .is_none()
        );
    }

    /// Tags of the TVDB season the split was confirmed in count on from 1st
    /// STAGE (`S06E07` is episode 6); a season-bound bare number is a bare
    /// number under the absolute reading, as the import reads it.
    #[test]
    fn a_split_part_reads_its_tvdb_season_tags_and_season_bound_numbers_absolute() {
        let sbr = split_part();
        for (title, eps) in [
            (
                "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E06 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]",
                vec![5],
            ),
            (
                "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E01 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]",
                vec![],
            ),
            ("[Group] Steel Ball Run S1 - 07 [1080p]", vec![6]),
        ] {
            assert_eq!(
                grab_episode_list(title, &sbr, GrabFor::Whole, false),
                eps,
                "{title}"
            );
        }
        let span = |season, n| crate::services::media::EpisodeSpan::single(season, n);
        assert_eq!(
            file_slot_episodes(span(Some(6), 7), sbr.numbering).collect::<Vec<_>>(),
            vec![6]
        );
        assert!(
            file_slot_episodes(span(Some(6), 1), sbr.numbering)
                .next()
                .is_none()
        );
    }

    /// A single file reaching back into 1st STAGE (`01-02`) is one the import
    /// refuses, so the picker, the commit and the title list record nothing
    /// for it; a pack only loses 1st STAGE's number.
    #[test]
    fn a_split_part_records_nothing_for_a_straddling_file() {
        let sbr = split_part();
        let multi = crate::services::media::EpisodeSpan {
            season: None,
            first: 1,
            last: 2,
            special: false,
            marked_season: None,
        };
        assert!(file_slot_episodes(multi, sbr.numbering).next().is_none());
        assert_eq!(
            file_slot_episodes(
                crate::services::media::EpisodeSpan {
                    first: 2,
                    last: 3,
                    ..multi
                },
                sbr.numbering
            )
            .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            grab_episode_list(
                "[Group] Steel Ball Run - 01-02 [1080p].mkv",
                &sbr,
                GrabFor::Whole,
                false
            ),
            Vec::<i32>::new()
        );
        assert_eq!(
            grab_episode_list(
                "[Group] Steel Ball Run 01-12 [BD 1080p]",
                &sbr,
                GrabFor::Whole,
                true
            ),
            (1..=11).collect::<Vec<_>>()
        );
        // `Either`: past the offset is absolute.
        let either = GrabSeries {
            numbering: Numbering::either(1),
            ..sbr.clone()
        };
        assert_eq!(
            file_slot_episodes(multi, either.numbering).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    /// The episode searched for comes from the request's address, so it can
    /// be any number.
    #[test]
    fn an_episode_searched_past_every_count_is_recorded_as_asked() {
        assert_eq!(
            grab_episode_list(
                "[Group] Show - 30 [1080p].mkv",
                &offset(25),
                GrabFor::Episode(i32::MAX),
                false
            ),
            vec![i32::MAX]
        );
    }

    /// A list recorded before a split part's offset was stored holds its
    /// title's own numbers; one recorded since, the series' reading; a title
    /// that names no episode cannot say which.
    #[test]
    fn a_raw_list_is_told_apart_from_the_series_reading() {
        let sbr = split_part();
        let title = "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 06 [1080p NF WEBRip HEVC AAC][MultiSub][01519664]";
        let reads = |title: &str, list: &[i32], series: &GrabSeries| {
            grab_list_numbering(title, list, series, false)
        };
        assert_eq!(reads(title, &[6], &sbr), ListNumbering::TitlesOwn);
        assert_eq!(reads(title, &[5], &sbr), ListNumbering::Series);
        // An unnumbered release grabbed for an episode, or through the
        // picker, records a list the title cannot place either way.
        assert_eq!(
            reads("[Group] Steel Ball Run [1080p]", &[6], &sbr),
            ListNumbering::Undecided
        );
        // A numbered title whose list is neither reading is the series'
        // own (an episode click on a `- 06` release for episode 3).
        assert_eq!(reads(title, &[3], &sbr), ListNumbering::Series);
        // Only the single absolute reading can tell them apart.
        let either = GrabSeries {
            numbering: Numbering::either(1),
            ..sbr.clone()
        };
        assert_eq!(reads(title, &[6], &either), ListNumbering::Series);
        assert_eq!(reads(title, &[], &sbr), ListNumbering::Series);
    }

    #[test]
    fn anilist_numbering_never_subtracts_the_offset() {
        let jjk = GrabSeries {
            anchors: SeriesAnchors::new(&["Jujutsu Kaisen"]),
            numbering: Numbering::resolve(
                47,
                numbering::OffsetSource::Walk,
                numbering::NumberingSetting::AniList,
            ),
            episode_count: Some(12),
            ..GrabSeries::default()
        };
        assert_eq!(
            grab_episode_list(
                "[Group] Jujutsu Kaisen - 05 (1080p)",
                &jjk,
                GrabFor::Whole,
                false
            ),
            vec![5]
        );
        assert!(
            file_slot_episodes(
                crate::services::media::EpisodeSpan::single(None, 52),
                jjk.numbering
            )
            .eq([52])
        );
    }

    #[test]
    fn a_single_release_holds_the_run_around_the_requested_episode() {
        let show = series("Show", 0, Some(12));
        let one =
            |title: &str, ep: i32| grab_episode_list(title, &show, GrabFor::Episode(ep), false);
        assert_eq!(
            one("[Group] Saimin Seishidou - 05-06 (DVD 720x480)", 5),
            vec![5, 6]
        );
        assert_eq!(
            one(
                "[SubsPlease] RWBY - Hyousetsu Teikoku - 01-03 (720p) [CCDDC9CB].mkv",
                2
            ),
            vec![1, 2, 3]
        );
        assert_eq!(
            one(
                "[Group] RWBY - Hyousetsu Teikoku - 02 (720p) [4A0FE134].mkv",
                2
            ),
            vec![2]
        );
        // A run wider than one file, or one without the requested
        // episode, is not this grab's.
        assert_eq!(
            one("[Group] RWBY - Hyousetsu Teikoku (01-12) (720p) [Batch]", 4),
            vec![4]
        );
        assert_eq!(one("Show - 01-12 [BD]", 4), vec![4]);
        assert_eq!(one("Show - 05-06 [1080p]", 9), vec![9]);
        // Season and part markers before the dash are not a run.
        assert_eq!(one("[Group] Show Season 2 - 03", 3), vec![3]);
        assert_eq!(one("[Group] Show Part 2 - 05", 5), vec![5]);
        assert_eq!(one("[Group] Show 3 - 05", 5), vec![5]);
    }

    #[test]
    fn a_pack_records_its_episodes_series_relative() {
        // A sequel's absolute-numbered pack records the episodes the
        // series and the import use, not 25-48.
        let sequel = series("Show", 24, Some(24));
        assert_eq!(
            grab_episode_list(
                "[Group] Show - 25-48 (BD 1080p) [Batch]",
                &sequel,
                GrabFor::Whole,
                true
            ),
            (1..=24).collect::<Vec<i32>>()
        );
        // An absolute weekly found for a relative target records it
        // (SubsPlease numbers Jujutsu Kaisen on from its first season).
        let jjk = series("Jujutsu Kaisen", 47, Some(23));
        assert_eq!(
            grab_episode_list(
                "[SubsPlease] Jujutsu Kaisen - 56 (1080p) [0F106B43].mkv",
                &jjk,
                GrabFor::Episode(9),
                false
            ),
            vec![9]
        );
        // EternalAnimes' dashless pack.
        let dark = series("Dark Gathering", 0, Some(25));
        assert_eq!(
            grab_episode_list(
                "[EA]Dark_Gathering_01-25_End_[1920x1080][BDRIP][HEVC][Flac]",
                &dark,
                GrabFor::Whole,
                true
            ),
            (1..=25).collect::<Vec<i32>>()
        );
    }

    #[test]
    fn a_pack_that_names_no_episodes_takes_the_series_count() {
        let show = series("Show", 0, Some(26));
        assert_eq!(
            grab_episode_list("[Group] Show Complete BD", &show, GrabFor::Whole, true),
            (1..=26).collect::<Vec<i32>>()
        );
        // No count, no guess.
        assert!(
            grab_episode_list(
                "[Group] Show Complete BD",
                &series("Show", 0, None),
                GrabFor::Whole,
                true
            )
            .is_empty()
        );
        assert!(
            grab_episode_list(
                "[Group] Show Complete BD",
                &series("Show", 0, Some(0)),
                GrabFor::Whole,
                true
            )
            .is_empty()
        );
        // A garbage count is cut to the cap rather than dropped.
        assert_eq!(
            grab_episode_list(
                "[Group] Some Series (BDRip)",
                &series("Some Series", 0, Some(100_000)),
                GrabFor::Whole,
                true
            ),
            (1..=WHOLE_SERIES_CAP).collect::<Vec<i32>>()
        );
        // The fallback is for packs only; a movie's lone release is its
        // episode 1.
        assert!(
            grab_episode_list(
                "[Group] Some Movie (BDRip)",
                &series("Some Movie", 0, Some(12)),
                GrabFor::Whole,
                false
            )
            .is_empty()
        );
        assert_eq!(
            grab_episode_list(
                "[Group] Some Movie (BDRip)",
                &series("Some Movie", 0, Some(1)),
                GrabFor::Whole,
                false
            ),
            vec![1]
        );
    }

    /// The batch flag comes from a reader that knew no series.
    #[test]
    fn a_padded_number_of_the_name_opens_no_pack() {
        let digimon = series("Digimon Adventure 02", 0, Some(50));
        let title = "[Group] Digimon Adventure 02 - 25 [1080p]";
        for grab_for in [GrabFor::Episode(25), GrabFor::Whole] {
            assert_eq!(grab_episode_list(title, &digimon, grab_for, true), [25]);
        }
        // As for any single, the episode searched for says which numbering
        // the release used.
        let sequel = series("Show Title 02", 13, Some(50));
        let title = "[Group] Show Title 02 - 25 [1080p]";
        assert_eq!(
            grab_episode_list(title, &sequel, GrabFor::Episode(25), true),
            [25]
        );
        let naruto = series("Naruto", 0, Some(220));
        assert_eq!(
            grab_episode_list(
                "[Shippuden.co.il] Naruto 051 - 100",
                &naruto,
                GrabFor::Episode(100),
                true
            ),
            (51..=100).collect::<Vec<i32>>()
        );
    }

    #[test]
    fn a_title_number_of_the_series_is_never_recorded() {
        // `Kaiju No. 8 - 09` holds episode 9 alone; a pack of `Mob
        // Psycho 100` that names no episodes takes the series' count.
        let kaiju = series("Kaiju No. 8", 0, Some(12));
        assert_eq!(
            grab_episode_list(
                "[Group] Kaiju No. 8 - 09 (1080p)",
                &kaiju,
                GrabFor::Episode(9),
                false
            ),
            vec![9]
        );
        let mob = series("Mob Psycho 100", 0, Some(12));
        assert_eq!(
            grab_episode_list(
                "[Group] Mob Psycho 100 (BD 1080p)",
                &mob,
                GrabFor::Whole,
                true
            ),
            (1..=12).collect::<Vec<i32>>()
        );
    }

    #[test]
    fn an_ova_pack_of_a_tv_series_records_no_regular_episode() {
        // The count fallback would tag every regular episode as grabbed,
        // and the specials cleanup would then delete their rows.
        let show = series("Show", 0, Some(12));
        assert!(
            grab_episode_list(
                "[Group] Show - OVA 01-02 (BD 1080p)",
                &show,
                GrabFor::Whole,
                true
            )
            .is_empty()
        );
        // An OVA entry's own pack is its episodes.
        let ova = GrabSeries {
            anchors: SeriesAnchors::new(&["Hellsing Ultimate"]).with_specials_as_episodes(true),
            numbering: Numbering::relative(),
            episode_count: Some(10),
            ..GrabSeries::default()
        };
        assert_eq!(
            grab_episode_list(
                "[Group] Hellsing Ultimate OVA (BD 1080p) [Batch]",
                &ova,
                GrabFor::Whole,
                true
            ),
            (1..=10).collect::<Vec<i32>>()
        );
    }

    /// An entry of a show's specials, as it is read from the library.
    async fn special_entry(id: i64, name: &str, format: &str, episodes: i32) -> GrabSeries {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, id, name).await;
        sqlx::query("UPDATE series SET format = ?, episodes = ? WHERE id = ?")
            .bind(format)
            .bind(episodes)
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let mut detail = crate::test_support::finished_detail(id, name, name, episodes);
        detail.format = format.to_string();
        crate::models::metadata_cache::upsert(&db, series_id, id, None, &detail)
            .await
            .unwrap();
        GrabSeries::load(&db, series_id).await
    }

    /// TVDB's numbers for a film and an OVA (AnimeTosho 685194), as titles
    /// write them.
    #[tokio::test]
    async fn a_title_with_an_entrys_whole_run_of_specials_records_its_own_episodes() {
        use crate::services::anibridge;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::clear_cache_for_tests().await;
        anibridge::add_tvdb_episode_spans_for_tests(&[
            (278329, 0, 8, 8, 21684, 1),
            (278329, 0, 9, 9, 130389, 1),
        ])
        .await;
        let name = "The Irregular at Magic High School The Movie";
        let film = special_entry(21684, name, "MOVIE", 1).await;
        let title = "The Irregular at Magic High School (2014) - S00E08 [Bluray-1080p]";
        let targets = [GrabFor::Single, GrabFor::Whole, GrabFor::Episode(1)];
        for target in targets {
            assert_eq!(grab_episode_list(title, &film, target, false), [1]);
        }
        // Another's keeps its number, as its file does in the import, also
        // for a click on the film's episode. So does one nothing is known of.
        let arc = "The Irregular at Magic High School (2014) - S00E09 [Bluray-1080p]";
        let unread = GrabSeries {
            franchise: None,
            ..film.clone()
        };
        for target in targets {
            assert_eq!(grab_episode_list(arc, &film, target, false), [9]);
            assert_eq!(grab_episode_list(title, &unread, target, false), [8]);
        }
        let ona = special_entry(199448, "Lord of Mysteries Specials", "ONA", 3).await;
        let run = "[MoodiSubs] Lord of Mysteries S00E18-E20 [CR WEB-DL 1440p H.264 E-AC-3]";
        assert_eq!(
            grab_episode_list(run, &ona, GrabFor::Whole, true),
            [1, 2, 3]
        );
        // A part of the run doesn't say which it is.
        let one = "[MoodiSubs] Lord of Mysteries S00E19 [CR WEB-DL 1440p H.264 E-AC-3]";
        assert_eq!(grab_episode_list(one, &ona, GrabFor::Whole, false), [19]);
    }

    #[test]
    fn a_single_target_release_that_names_nothing_is_episode_one() {
        // The import gives a lone unnumbered file its slot only from the
        // grab list.
        let movie = series("Some Movie", 0, None);
        assert_eq!(
            grab_episode_list(
                "[Group] Some Movie (BD 1080p)",
                &movie,
                GrabFor::Single,
                false
            ),
            vec![1]
        );
        assert!(
            grab_episode_list(
                "[Group] Some Movie (BD 1080p)",
                &movie,
                GrabFor::Whole,
                false
            )
            .is_empty()
        );
    }

    #[test]
    fn a_season_marker_keeps_a_run_relative_only_when_it_fits() {
        // `S2 - 13-24` for a 12-episode sequel after 12: absolute (a pack's
        // files are read with no claim, so the marker never counts).
        let short = series("Show", 12, Some(12));
        assert_eq!(
            grab_episode_list(
                "[Group] Show S2 - 13-24 (BD) [Batch]",
                &short,
                GrabFor::Whole,
                true
            ),
            (1..=12).collect::<Vec<i32>>()
        );
        // A 24-episode sequel's pack `S2 - 13-24`: its files read `S2 - 13`
        // with no season, past the offset, so the import files them E1-E12.
        let long_pack = series("Show", 12, Some(24));
        assert_eq!(
            grab_episode_list(
                "[Group] Show S2 - 13-24 (BD) [Batch]",
                &long_pack,
                GrabFor::Whole,
                true
            ),
            (1..=12).collect::<Vec<i32>>()
        );
        // A ten-episode OVA entry's release is the entry.
        let ova = series("Hellsing Ultimate", 0, Some(10));
        assert_eq!(
            grab_episode_list(
                "[G] Hellsing Ultimate (BD 1080p)",
                &ova,
                GrabFor::Single,
                false
            ),
            (1..=10).collect::<Vec<i32>>()
        );
        // `S2 - 13` of a 24-episode sequel after 12: relative.
        let long = series("Show", 12, Some(24));
        assert_eq!(
            grab_episode_list("[Group] Show S2 - 13 (1080p)", &long, GrabFor::Whole, false),
            vec![13]
        );
    }

    const NETTOU_HEN: Sequel = Sequel {
        anilist_id: 149939,
        romaji: "Ranma 1/2: Nettou-hen",
        english: "Ranma \u{bd} (1989)",
        episodes: 143,
        prequel_id: 210,
        prequel_romaji: "Ranma 1/2",
        prequel_english: "Ranma \u{bd}",
        prequel_episodes: 18,
    };

    const HERO_ACADEMIA_2: Sequel = Sequel {
        anilist_id: 21856,
        romaji: "Boku no Hero Academia 2",
        english: "My Hero Academia Season 2",
        episodes: 25,
        prequel_id: 21459,
        prequel_romaji: "Boku no Hero Academia",
        prequel_english: "My Hero Academia",
        prequel_episodes: 13,
    };

    const MOB_2: Sequel = Sequel {
        anilist_id: 101338,
        romaji: "Mob Psycho 100 II",
        english: "Mob Psycho 100 II",
        episodes: 13,
        prequel_id: 21507,
        prequel_romaji: "Mob Psycho 100",
        prequel_english: "Mob Psycho 100",
        prequel_episodes: 12,
    };

    const K_ON_2: Sequel = Sequel {
        anilist_id: 7791,
        romaji: "K-ON!!",
        english: "K-ON! Season 2",
        episodes: 26,
        prequel_id: 5680,
        prequel_romaji: "K-ON!",
        prequel_english: "K-ON!",
        prequel_episodes: 13,
    };

    const FIRE_FORCE_3_2: Sequel = Sequel {
        anilist_id: 179062,
        romaji: "Enen no Shouboutai: San no Shou Part 2",
        english: "Fire Force Season 3 Part 2",
        episodes: 13,
        prequel_id: 149118,
        prequel_romaji: "Enen no Shouboutai: San no Shou",
        prequel_english: "Fire Force Season 3",
        prequel_episodes: 12,
    };

    async fn load_sequel(sequel: &Sequel) -> GrabSeries {
        let db = in_memory_pool().await;
        let id = seed_sequel(&db, sequel).await;
        GrabSeries::load(&db, id).await
    }

    /// Every number past the 220 episodes before Shippuden, and every one
    /// an episode of its own.
    #[tokio::test]
    async fn a_pack_in_the_series_own_numbers_records_them_past_the_offset() {
        let show = load_sequel(&NARUTO_SHIPPUDEN).await;
        for (title, episodes) in [
            ("[Taka]_Naruto_Shippuuden_311-352_[720p][BATCH]", 311..=352),
            (
                "[HorribleSubs] Naruto Shippuuden (427-500) [1080p] (Unofficial Batch)",
                427..=500,
            ),
        ] {
            assert_eq!(
                grab_episode_list(title, &show, GrabFor::Whole, true),
                episodes.collect::<Vec<i32>>(),
                "{title}"
            );
        }
        // A title in brackets alone, read by its files.
        assert_eq!(
            show.numbering_of(
                "[DBD-Raws][\u{706b}\u{5f71}\u{5fcd}\u{8005} \u{75be}\u{98ce}\u{4f20}/Naruto Shippuuden][303-330TV][BOX4]",
                ["Naruto Shippuuden - 303.mkv", "Naruto Shippuuden - 330.mkv"]
            )
            .reading,
            Reading::Relative
        );
        // A single linked after the fact, the same.
        assert_eq!(
            grab_episode_list(
                "[HorribleSubs] Naruto Shippuuden - 311 [1080p].mkv",
                &show,
                GrabFor::Whole,
                false
            ),
            vec![311]
        );
    }

    #[tokio::test]
    async fn a_pack_under_the_earlier_entries_name_still_counts_on() {
        let nettou = load_sequel(&NETTOU_HEN).await;
        let hero = load_sequel(&HERO_ACADEMIA_2).await;
        for (show, title, episodes) in [
            (&nettou, "[Group] Ranma 1/2 - 041-064 [Batch]", 23..=46),
            (
                &hero,
                "[Group] Boku no Hero Academia - 14-20 [Batch]",
                1..=7,
            ),
            (
                &hero,
                "[Group] Boku no Hero Academia - 14-38 [Batch]",
                1..=25,
            ),
            (&hero, "[Group] My Hero Academia - 14-20 [Batch]", 1..=7),
            (
                &nettou,
                "[Group] Ranma 1/2 (1989) - 041-064 [Batch]",
                23..=46,
            ),
            // The sequel's own name: its own episodes.
            (
                &nettou,
                "[Group] Ranma 1/2 Nettou-hen - 041-064 [Batch]",
                41..=64,
            ),
            // And past its count it counts on, whatever it is called.
            (
                &nettou,
                "[Group] Ranma 1/2 Nettou-hen - 101-161 [Batch]",
                83..=143,
            ),
        ] {
            assert_eq!(
                grab_episode_list(title, show, GrabFor::Whole, true),
                episodes.collect::<Vec<i32>>(),
                "{title}"
            );
        }
    }

    /// The season says it is the sequel, and the sequel has the episodes.
    /// The import reads the files as the list does.
    #[tokio::test]
    async fn a_pack_under_the_series_own_season_holds_its_own_episodes() {
        let hero = load_sequel(&HERO_ACADEMIA_2).await;
        let title = "[Group] Boku no Hero Academia S2 - 14-25 [Batch]";
        assert_eq!(
            grab_episode_list(title, &hero, GrabFor::Whole, true),
            (14..=25).collect::<Vec<i32>>()
        );
        let files = [
            "[Group] Boku no Hero Academia S2 - 14.mkv",
            "[Group] Boku no Hero Academia S2 - 25.mkv",
        ];
        assert_eq!(hero.numbering_of(title, files).reading, Reading::Relative);
    }

    /// The same for a series whose names only number the season.
    #[tokio::test]
    async fn a_pack_of_the_season_the_names_only_number_holds_its_own_episodes() {
        let outcast = load_sequel(&THE_OUTCAST_2).await;
        let list = |title: &str| grab_episode_list(title, &outcast, GrabFor::Whole, true);
        let files = [
            "[Group] Hitori no Shita - The Outcast S2 - 13.mkv",
            "[Group] Hitori no Shita - The Outcast S2 - 24.mkv",
        ];
        for (title, episodes) in [
            ("[Group] Hitori no Shita - The Outcast S2 (13-24)", 13..=24),
            ("[Group] Hitori no Shita - The Outcast S2 (01-24)", 1..=24),
        ] {
            assert_eq!(list(title), episodes.collect::<Vec<i32>>(), "{title}");
            let read = outcast.numbering_of(title, files);
            assert_eq!(read.reading, Reading::Relative, "{title}");
        }
        // The show's own count.
        let counted_on = "[Group] Hitori no Shita - The Outcast (13-24)";
        assert_eq!(list(counted_on), (1..=12).collect::<Vec<i32>>());
    }

    /// A part marker says nothing of the numbering: packs of a second part
    /// go on from the first part's last episode under it.
    #[tokio::test]
    async fn a_pack_going_on_from_the_part_before_it_counts_on() {
        let stone = load_sequel(&STONE_OCEAN_2).await;
        let first_twelve: Vec<i32> = (1..=12).collect();
        for title in [
            "[DBD-Raws][JOJO的奇妙冒险 石之海/JoJo's Bizarre Adventure Stone Ocean/ジョジョの奇妙な冒険 ストーンオーシャン][Part.2/第2クール][13-24TV][1080P][BDRip][HEVC-10bit][FLAC][MKV]",
            "JoJo's Bizarre Adventure Stone Ocean Chapter 2 (Episodes 13-24) [Blu-Ray MKV 1080p]",
            "[Some-Stuffs] Jojo's Bizarre Adventure Stone Ocean 13-24 (1920x1080 Blu-Ray Opus)",
        ] {
            assert_eq!(
                grab_episode_list(title, &stone, GrabFor::Whole, true),
                first_twelve,
                "{title}"
            );
        }
        // Read by its files, a title naming no episode.
        let numbered = |files: std::ops::RangeInclusive<i32>, title: &str| -> Vec<i32> {
            let names: Vec<String> = files
                .map(|n| format!("JoJo's Bizarre Adventure Part 6 - Stone Ocean - {n}.mkv"))
                .collect();
            let numbering = stone.numbering_of(title, names.iter().map(String::as_str));
            names
                .iter()
                .flat_map(|name| {
                    let span = media::parse_file_path_for(name, stone.anchors()).unwrap();
                    file_slot_episodes(span, numbering)
                })
                .collect()
        };
        assert_eq!(
            numbered(
                13..=24,
                "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 2) [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub] [Batch]"
            ),
            first_twelve
        );
        assert_eq!(
            numbered(
                13..=24,
                "JoJo no Kimyou na Bouken Part 6: Stone Ocean [Dual Audio][1080p] | JoJo's Bizarre Adventure Part 6: Stone Ocean Part 2"
            ),
            first_twelve
        );
        // The pack after it, past the count.
        assert_eq!(
            numbered(
                25..=38,
                "[Group] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 3) [Batch]"
            ),
            (13..=26).collect::<Vec<i32>>()
        );
        // The whole show is `Part 6`, which is not this entry's part.
        assert_eq!(
            grab_episode_list(
                "[Group] JoJo's Bizarre Adventure Part 6 - Stone Ocean - 19-24 [Batch]",
                &stone,
                GrabFor::Whole,
                true
            ),
            (7..=12).collect::<Vec<i32>>()
        );
    }

    /// `Part 1+2+3` as one run: the first twelve are the first part's, and
    /// the series has the 26 after them.
    #[tokio::test]
    async fn a_pack_of_every_part_numbered_through_counts_on() {
        let stone = load_sequel(&STONE_OCEAN_2).await;
        let all = "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 1+2+3) [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub] [Batch]";
        let read = |title: &str, numbers: Vec<i32>| {
            let names: Vec<String> = numbers
                .iter()
                .map(|n| format!("JoJo's Bizarre Adventure Part 6 - Stone Ocean - {n:02}.mkv"))
                .collect();
            stone
                .numbering_of(title, names.iter().map(String::as_str))
                .reading
        };
        let run = |last: i32| (1..=last).collect::<Vec<i32>>();
        assert_eq!(read(all, run(38)), Reading::Absolute);
        // The parts numbered apart: every number of the first is there
        // twice.
        let apart: Vec<i32> = run(12).into_iter().chain(run(26)).collect();
        assert_eq!(read(all, apart), Reading::Either);
        // Files that end before the series does say nothing of the run.
        assert_eq!(read(all, run(26)), Reading::Either);
        assert_eq!(read(all, run(30)), Reading::Either);
        // Nor do the numbers without a title that lists the parts.
        for title in [
            "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 2) [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub] [Batch]",
            "[Group] JoJo's Bizarre Adventure Part 6 - Stone Ocean [Batch]",
            "[Group] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 2+3) [Batch]",
        ] {
            assert_eq!(read(title, run(38)), Reading::Either, "{title}");
        }
    }

    /// `38` to `59` for ten episodes after 49: the title says the season and
    /// no part, and `38` to `49` are past the series' own last number.
    #[tokio::test]
    async fn a_pack_that_runs_from_the_first_part_into_the_second_counts_on() {
        let titan = load_sequel(&TITAN_3_PART_2).await;
        let read = |numbers: std::ops::RangeInclusive<i32>| {
            let names: Vec<String> = numbers
                .map(|n| format!("[MiniMTBB] Shingeki no Kyojin - {n:02} (BD 1080p).mkv"))
                .collect();
            titan
                .numbering_of(
                    "[MiniMTBB] Shingeki no Kyojin S3 (BD 1080p) | Attack on Titan S3",
                    names.iter().map(String::as_str),
                )
                .reading
        };
        assert_eq!(read(38..=59), Reading::Absolute);
        assert_eq!(read(38..=49), Reading::Either);
        assert_eq!(read(1..=59), Reading::Either);
        assert_eq!(read(38..=58), Reading::Either);
        // A title with the range records the series' episodes alone.
        assert_eq!(
            grab_episode_list(
                "[Group] Shingeki no Kyojin S3 (38-59) [BD 1080p]",
                &titan,
                GrabFor::Whole,
                true
            ),
            (1..=10).collect::<Vec<i32>>()
        );
    }

    /// The same shape for a series that is no later part: `13` to `36` are
    /// the 24 episodes of the season after it, counted on from its own 12.
    #[tokio::test]
    async fn a_pack_that_can_be_the_next_season_does_not_count_on() {
        let second = load_sequel(&Sequel {
            anilist_id: 9402,
            romaji: "Show Title Season 2",
            english: "Show Title Season 2",
            episodes: 12,
            prequel_id: 9401,
            prequel_romaji: "Show Title",
            prequel_english: "Show Title",
            prequel_episodes: 24,
        })
        .await;
        let names: Vec<String> = (13..=36)
            .map(|n| format!("[Group] Show Title - {n} [BD 1080p].mkv"))
            .collect();
        let read = second.numbering_of(
            "[Group] Show Title [BD 1080p]",
            names.iter().map(String::as_str),
        );
        assert_eq!(read.reading, Reading::Either);
    }

    /// A pack of one season's parts can count from the season's start, and
    /// the offset holds the seasons before it as well.
    #[tokio::test]
    async fn a_pack_of_one_seasons_parts_is_not_read_as_the_shows_run() {
        let part = load_sequel(&Sequel {
            anilist_id: 1002,
            romaji: "Show Title Season 2 Part 2",
            english: "Show Title Season 2 Part 2",
            episodes: 12,
            prequel_id: 1001,
            prequel_romaji: "Show Title Season 2",
            prequel_english: "Show Title Season 2",
            prequel_episodes: 24,
        })
        .await;
        let names: Vec<String> = (1..=36)
            .map(|n| format!("[Group] Show Title Season 2 - {n:02}.mkv"))
            .collect();
        assert_eq!(
            part.numbering_of(
                "[Group] Show Title (Season 2) [Part 1+2+3] [Batch]",
                names.iter().map(String::as_str)
            )
            .reading,
            Reading::Either
        );
    }

    /// Where the pack starts says nothing against the series' own name or
    /// season.
    #[tokio::test]
    async fn a_pack_starting_past_the_offset_under_the_series_own_name_is_its_own() {
        let naruto = load_sequel(&NARUTO_SHIPPUDEN).await;
        for (title, episodes) in [
            (
                "[DBD-Raws][火影忍者 疾风传/Naruto Shippuuden/NARUTO -ナルト- 疾風伝][221-250TV][BOX1][西版/SPA.Ver][1080P][BDRip][HEVC-10bit][FLAC][MKV]",
                221..=250,
            ),
            (
                "[Taka]_Naruto_Shippuuden_221-222_[720p][326E17A5].mp4",
                221..=222,
            ),
        ] {
            assert_eq!(
                grab_episode_list(title, &naruto, GrabFor::Whole, true),
                episodes.collect::<Vec<i32>>(),
                "{title}"
            );
        }
    }

    /// `K-ON!!` is `K-ON!` but for the punctuation.
    #[tokio::test]
    async fn a_name_told_apart_by_punctuation_alone_is_the_series() {
        let show = load_sequel(&K_ON_2).await;
        for (title, episodes) in [
            ("K-ON!!_Ep16-18_[1080p,BluRay,x264]_-_THORA", 16..=18),
            ("[N LogN EG] K-On!! 17-18 [H264 PS3 1080p AAC]", 17..=18),
            (
                "[shincaps] K-ON!! - 17-20 (AT-X 1440x1080 MPEG2 AAC).ts",
                17..=20,
            ),
            // From right after the first series' thirteen.
            ("[Group] K-ON!! - 14-26 [Batch]", 14..=26),
            // The first series' name.
            ("[Group] K-ON! - 14-26 [Batch]", 1..=13),
        ] {
            assert_eq!(
                grab_episode_list(title, &show, GrabFor::Whole, true),
                episodes.collect::<Vec<i32>>(),
                "{title}"
            );
        }
        // The first series' bonus episode.
        assert_eq!(
            grab_episode_list("[Chihiro]_K-ON!_-_14_", &show, GrabFor::Whole, false),
            vec![1]
        );
    }

    /// `S3` is the season both parts are in. SubsPlease numbers it through.
    #[tokio::test]
    async fn a_season_shared_with_the_part_before_does_not_name_the_series() {
        let part = load_sequel(&FIRE_FORCE_3_2).await;
        let through = "[SubsPlease] Enen no Shouboutai S3 - 13 (1080p) [6F636AE0].mkv";
        assert!(!part.names_other_episodes(through, 1));
        assert_eq!(
            grab_episode_list(through, &part, GrabFor::Episode(1), false),
            vec![1]
        );
        let own = "[Erai-raws] Enen no Shouboutai: San no Shou Part 2 - 13 [1080p CR WEB-DL AVC AAC][MultiSub][7FF9B816]";
        assert_eq!(
            grab_episode_list(own, &part, GrabFor::Whole, false),
            vec![13]
        );
        assert!(part.names_other_episodes(own, 1));
    }

    /// One Piece is one entry over TVDB's 23 seasons, and Dragon Ball and
    /// Naruto over several.
    #[tokio::test]
    async fn a_later_seasons_tag_of_one_entry_records_the_entrys_own_episode() {
        use crate::services::anibridge;
        use crate::services::cour_tags::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        for (id, name, episodes, title, posted, is_batch, expected) in [
            (
                ONE_PIECE,
                "ONE PIECE",
                None,
                "[AnoZu] One Piece S23E01 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264 | One Piece",
                Some("2026-10-20"),
                false,
                vec![1156],
            ),
            (
                DRAGON_BALL,
                "Dragon Ball",
                Some(153),
                "Dragon Ball (1986) - S03E01 - The Roaming Lake [DVD-480p][Opus 1.0][AV1]-BlackRabbit",
                None,
                false,
                vec![29],
            ),
            (
                NARUTO,
                "Naruto",
                Some(220),
                "Naruto (2002) - S04E01 - For a Friend [DVD-480p][Opus 2.0][AV1]-BlackRabbit",
                None,
                false,
                vec![132],
            ),
            (
                ONE_PIECE,
                "ONE PIECE",
                None,
                "[Group] One Piece S22E01-E70 (1080p)",
                None,
                true,
                (1086..=1155).collect(),
            ),
            // The show's own number stands, whatever season it is under.
            (
                ONE_PIECE,
                "ONE PIECE",
                None,
                "One Piece S31E1156 The Long-sought Elbaph The Big Reunion Banquet 1080p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Dual-Audio, Multi-Subs)",
                None,
                false,
                vec![1156],
            ),
            (
                ONE_PIECE,
                "ONE PIECE",
                None,
                "[Group] One Piece S01E05 (1080p)",
                None,
                false,
                vec![5],
            ),
        ] {
            let db = in_memory_pool().await;
            let series_id = seed_series(&db, id, name).await;
            make_one_entry_show(&db, series_id, id, name, episodes).await;
            seed_episodes(&db, series_id, id).await;
            let posted = posted.and_then(crate::services::datetime::parse_date);
            let show = GrabSeries::load(&db, series_id).await.posted(posted);
            let list = |target| grab_episode_list(title, &show, target, is_batch);
            assert_eq!(list(GrabFor::Whole), expected, "{title}");
            assert_eq!(list(GrabFor::Episode(expected[0])), expected, "{title}");
        }
    }

    /// Crunchyroll's `S14E16` is a recap, and nothing says that a part of a
    /// pack counts by TVDB. Neither is recorded as an episode, its tag's own
    /// number included, unless a person picked it for one.
    #[tokio::test]
    async fn a_later_seasons_tag_nothing_agrees_with_records_no_episode() {
        use crate::services::anibridge;
        use crate::services::cour_tags::fixtures::*;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, ONE_PIECE, "ONE PIECE").await;
        make_one_entry_show(&db, series_id, ONE_PIECE, "ONE PIECE", Some(1200)).await;
        seed_episodes(&db, series_id, ONE_PIECE).await;
        let recap = "One Piece S14E16 Unwavering Justice The Navys Proud Log 1080p CR WEB-DL.AAC2.0 H 264-VARYG (Multi-Subs)";
        let day = crate::services::datetime::parse_date("2024-09-29");
        let show = GrabSeries::load(&db, series_id).await.posted(day);
        let list = |title, target, is_batch| grab_episode_list(title, &show, target, is_batch);
        assert_eq!(list(recap, GrabFor::Whole, false), Vec::<i32>::new());
        assert_eq!(list(recap, GrabFor::Episode(497), false), [497]);
        assert_eq!(list(recap, GrabFor::Episode(3), false), [3]);
        let part = "[Group] One Piece S14E09-E16 (1080p)";
        assert_eq!(list(part, GrabFor::Whole, true), Vec::<i32>::new());

        let row = crate::models::series::get_by_id(&db, series_id)
            .await
            .unwrap()
            .unwrap();
        let dub = "[Yameii] ONE PIECE - S23E01 [English Dub] [CR WEB-DL 720p H264 AAC] [ACF8D8C0]";
        let by_day = async |title: &str, day: &str| {
            let day = crate::services::datetime::parse_date(day);
            episodes_by_day(&db, &row, title, day).await
        };
        assert_eq!(by_day(dub, "2026-10-20").await, [1156]);
        assert_eq!(by_day(dub, "").await, Vec::<i32>::new());
        assert_eq!(by_day(recap, "2024-09-29").await, Vec::<i32>::new());
    }

    /// AniList counts High School DxD Hero's episode 0 and TVDB does not,
    /// which makes its season 4 no part of a longer entry.
    #[tokio::test]
    async fn a_season_the_entry_begins_records_its_tags_own_numbers() {
        use crate::services::cour_tags::fixtures::*;
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let name = "High School DxD Hero";
        let series_id = seed_series(&db, DXD_HERO, name).await;
        make_one_entry_show(&db, series_id, DXD_HERO, name, Some(13)).await;
        let show = GrabSeries::load(&db, series_id).await;
        for (title, is_batch, expected) in [
            (
                "[Group] High School DxD - S04E01 (BD 1080p)",
                false,
                vec![1],
            ),
            (
                "[Group] High School DxD - S04E02 (BD 1080p)",
                false,
                vec![2],
            ),
            (
                "[Group] High School DxD - S04E01-E12 (BD 1080p)",
                true,
                (1..=12).collect(),
            ),
        ] {
            let list = grab_episode_list(title, &show, GrabFor::Whole, is_batch);
            assert_eq!(list, expected, "{title}");
        }
    }

    /// The offset is stored from the relation, which can come before the
    /// earlier entry's own details.
    #[tokio::test]
    async fn before_the_earlier_names_are_cached_only_a_whole_own_name_is_the_series() {
        for (sequel, title, episodes) in [
            (
                &NARUTO_SHIPPUDEN,
                "[Taka]_Naruto_Shippuuden_311-352_[720p][BATCH]",
                311..=352,
            ),
            (
                &NARUTO_SHIPPUDEN,
                "[Taka]_Naruto_Shippuuden_221-222_[720p][326E17A5].mp4",
                221..=222,
            ),
            (
                &STONE_OCEAN_2,
                "[Group] JoJo's Bizarre Adventure Stone Ocean Part 2 - 13-24 [Batch]",
                1..=12,
            ),
            (&NETTOU_HEN, "[Group] Ranma 1/2 - 041-064 [Batch]", 23..=46),
            (
                &NETTOU_HEN,
                "[Group] Ranma 1/2 (1989) - 041-064 [Batch]",
                23..=46,
            ),
            (
                &HERO_ACADEMIA_2,
                "[Group] Boku no Hero Academia - 14-20 [Batch]",
                1..=7,
            ),
        ] {
            let db = in_memory_pool().await;
            let id = seed_sequel(&db, sequel).await;
            sqlx::query("DELETE FROM provider_metadata_cache")
                .execute(&db)
                .await
                .unwrap();
            let show = GrabSeries::load(&db, id).await;
            assert_eq!(
                grab_episode_list(title, &show, GrabFor::Whole, true),
                episodes.collect::<Vec<i32>>(),
                "{title}"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_episode_count_leaves_a_number_past_the_offset_counted_on() {
        let mut show = load_sequel(&NARUTO_SHIPPUDEN).await;
        show.episode_count = None;
        assert_eq!(
            grab_episode_list(
                "[Taka]_Naruto_Shippuuden_311-352_[720p][BATCH]",
                &show,
                GrabFor::Whole,
                true
            ),
            (91..=132).collect::<Vec<i32>>()
        );
    }

    #[tokio::test]
    async fn a_pack_is_read_by_all_its_files_and_not_by_extras_or_tags() {
        let mob = load_sequel(&MOB_2).await;
        let title = "[Group] Mob Psycho 100 II (BD 1080p) [Batch]";
        let reading = |files: &[&str]| mob.numbering_of(title, files.iter().copied()).reading;
        // `13` alone is the last episode. Beside `25` it is the first.
        assert_eq!(
            reading(&["[Group] Mob Psycho 100 II - 13.mkv"]),
            Reading::Relative
        );
        assert_eq!(
            reading(&[
                "[Group] Mob Psycho 100 II - 13.mkv",
                "[Group] Mob Psycho 100 II - 25.mkv"
            ]),
            Reading::Either
        );
        // Nothing here numbers an episode bare.
        assert_eq!(
            reading(&[
                "[Group] Mob Psycho 100 II - S02E13.mkv",
                "Extras/[Group] Mob Psycho 100 II - NCOP1.mkv",
                "readme 05.txt"
            ]),
            Reading::Either
        );
    }

    #[tokio::test]
    async fn a_release_in_the_series_own_numbers_names_no_episode_it_does_not_hold() {
        let show = load_sequel(&NARUTO_SHIPPUDEN).await;
        let pack = "[Taka]_Naruto_Shippuuden_311-352_[720p][BATCH]";
        assert!(show.names_other_episodes(pack, 91));
        assert!(!show.names_other_episodes(pack, 311));
        // No number, or a season's own: nothing to say.
        assert!(!show.names_other_episodes("[Group] Naruto Shippuuden [Batch]", 91));
        assert!(!show.names_other_episodes("[Group] Naruto Shippuuden - S02E05", 91));
        // Counted on under the earlier name, it does hold the episode.
        let hero = load_sequel(&HERO_ACADEMIA_2).await;
        assert!(!hero.names_other_episodes("[Group] Boku no Hero Academia - 14", 1));
    }

    /// The picker's commit with three files of a 250-file pack ticked.
    #[tokio::test]
    async fn commit_records_the_ticked_files_under_the_series_own_numbers() {
        let db = in_memory_pool().await;
        let series_id = seed_sequel(&db, &NARUTO_SHIPPUDEN).await;
        let state = build_test_app_state(db.clone(), None);
        let names: Vec<String> = (251..=500)
            .map(|n| format!("Naruto Shippuden {n} [1080p BD AV1 Dual Audio].mkv"))
            .collect();
        let mut row = pending_grab_for(Some(series_id), "halfpack");
        row.file_list_json = serde_json::to_string(
            &names
                .iter()
                .map(|name| serde_json::json!({ "name": name, "size": 1 }))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let grab_id = commit_grab_and_expand(
            &state,
            &row,
            selected_file_names(names.iter().map(String::as_str), &[0, 1, 3]),
            "Naruto Shippuden 251-500 1080p AV1 BD+WEB Dual Audio",
            true,
        )
        .await
        .unwrap()
        .expect("a grab row");
        let recorded: String =
            sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
                .bind(grab_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(recorded, "[251,252,254]");
        let tagged: Vec<i32> = sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags \
             WHERE series_id = ? AND state = 'grabbed' ORDER BY episode_number",
        )
        .bind(series_id)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(tagged, vec![251, 252, 254]);
    }

    /// A file ticked in a pack of two seasons is recorded by the season it
    /// names, also when nothing of the other one is ticked beside it.
    #[tokio::test]
    async fn commit_records_no_episode_for_another_seasons_file() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let series_id = crate::test_support::seed_series(&db, 1, "Show Title").await;
        cour_tags::fixtures::make_rezero_part_2(&db, series_id).await;
        let state = build_test_app_state(db.clone(), None);
        let mut names: Vec<String> = Vec::new();
        for season in [1, 2] {
            names.extend(
                (1..=25).map(|n| format!("Season {season}/ReZERO - S{season:02}E{n:02}.mkv")),
            );
        }
        let listed: Vec<serde_json::Value> = names
            .iter()
            .map(|name| serde_json::json!({ "name": name, "size": 1 }))
            .collect();
        let (s01e05, s02e18) = (4, 25 + 17);
        for (hash, ticked, expected) in [
            ("bothseasons", &[s01e05, s02e18][..], "[5]"),
            ("ownseason", &[s02e18], "[5]"),
            ("firstseason", &[s01e05], "[]"),
        ] {
            let mut row = pending_grab_for(Some(series_id), hash);
            row.file_list_json = serde_json::to_string(&listed).unwrap();
            let grab_id = commit_grab_and_expand(
                &state,
                &row,
                selected_file_names(names.iter().map(String::as_str), ticked),
                "[Group] Re Zero S1+S2+OVAs+Movies [BD][1080p]",
                true,
            )
            .await
            .expect("a grab row");
            let recorded: String =
                sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
                    .bind(grab_id)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert_eq!(recorded, expected, "{hash}");
        }
    }

    #[test]
    fn a_batch_ignores_the_searched_episode() {
        // The import's pack preflight reads `13-36` past an offset of 12
        // as absolute whatever was searched for.
        let long = series("Show", 12, Some(24));
        assert_eq!(
            grab_episode_list(
                "[Group] Show - 13-36 (BD) [Batch]",
                &long,
                GrabFor::Episode(14),
                true
            ),
            (1..=24).collect::<Vec<i32>>()
        );
    }

    #[test]
    fn a_pick_of_only_name_vetoed_files_is_no_episode() {
        let mob = series("Mob Psycho 100", 0, Some(12));
        let eps = episode_numbers_for_commit(
            "[G] Mob Psycho 100 (BD 1080p)",
            &["[G] Mob Psycho 100 (BD 1080p)/[G] Mob Psycho 100 (BD 1080p).mkv".to_string()],
            &mob,
        );
        assert!(eps.is_empty(), "{eps:?}");
    }

    /// New-raws' whole second season of Oshi no Ko, 13 episodes after 11.
    /// The title ends in `.mkv`, so it is no batch by its name.
    #[test]
    fn a_range_past_the_seasons_end_is_recorded_from_episode_one() {
        let title = "[New-raws] Oshi No Ko S2 - 12~24 [1080p] [AMZN].mkv";
        let oshi = series("Oshi no Ko 2nd Season", 11, Some(13));
        let all: Vec<i32> = (1..=13).collect();
        for is_batch in [false, true] {
            assert_eq!(
                grab_episode_list(title, &oshi, GrabFor::Whole, is_batch),
                all,
                "batch: {is_batch}"
            );
        }
        let pack: Vec<String> = (12..=24)
            .map(|n| format!("[New-raws] Oshi No Ko S2 - {n} [1080p] [AMZN].mkv"))
            .collect();
        // By the title alone, and by the files alone.
        for (title, files) in [
            (title, &pack[1..2]),
            ("[New-raws] Oshi No Ko S2 [1080p]", &pack[..]),
        ] {
            let read = oshi.numbering_of(title, files.iter().map(String::as_str));
            assert_eq!(read.reading, Reading::Absolute, "{title}");
        }
        // A list recorded with the title's numbers is still told apart.
        let read = oshi
            .clone()
            .with_numbering(oshi.numbering_of(title, std::iter::empty()));
        let titles_own: Vec<i32> = (12..=24).collect();
        assert_eq!(
            grab_list_numbering(title, &titles_own, &read, false),
            ListNumbering::TitlesOwn
        );
        assert_eq!(
            grab_list_numbering(title, &all, &read, false),
            ListNumbering::Series
        );
    }
}
