//! Shared grab-commit helper for issue #83's interactive file-picker.
//!
//! Two paths end up with a live, file-priority-applied, resumed torrent
//! that Ryokan wants to attribute to the library:
//!
//!   1. **User-confirmed** — `handlers::grab::grab_confirm` applies the
//!      user's selections and resumes the torrent. Filenames here are
//!      the user-kept subset (decision #7).
//!   2. **Walkaway auto-commit** — `services::grab_sweep::auto_commit_row`
//!      marks every file wanted on a heartbeat-lapsed row (decision #3).
//!      Filenames here are the full file list.
//!
//! Both paths need the same downstream work: write a `grabbed_torrents`
//! row so post-processing picks up the download, and run sibling
//! auto-expand so a batch pack's sequels/prequels/side-stories get
//! their own library rows and per-file routing.
//!
//! The auto-search path in `handlers::library::search` already does this
//! with a pre-computed classification from the scoring pipeline. The
//! interactive path doesn't — the modal doesn't run source
//! classification. We fall back to `ClassificationResult::unknown()`
//! and let post-processing backfill the real `(source, resolution,
//! is_remux)` verdict once files land on disk. `needs_review` flips
//! true on the unknown row so the classifier review page surfaces it
//! if post-processing can't confidently classify it either.

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::grabbed_torrents;
use crate::models::log::LogCategory;
use crate::models::pending_grabs::PendingGrab;
use crate::models::series::Series;
use crate::services::anilist;
use crate::services::auto_expand::{self, AutoExpandGrabContext};
use crate::services::auto_search;
use crate::services::logger;
use crate::services::notifications;
use crate::services::numbering::{self, Numbering, Reading};
use crate::services::release_title::{self, SeriesAnchors};
use crate::services::source::ClassificationResult;
use crate::services::{media, post_processing};

/// Write the `grabbed_torrents` row and kick off sibling auto-expand
/// for a pending grab that's now live on the download client. Returns
/// `Some(grab_id)` on success, `None` when library attribution was
/// skipped (no series context, empty title, DB insert deduped against
/// an in-flight row).
///
/// `filenames` is the file list to feed into auto-expand
/// ([`selected_file_names`]): the client's whole list in the client's
/// order, with an empty name in place of each file the selection left
/// out. Auto-expand writes `grabbed_torrent_series` routes only for
/// files named in the list, so sibling library attribution is limited
/// to what is going to import (decision #7's post-confirm timing
/// shift), and the routes it writes hold the client's own file indices,
/// which is what the import reads them as.
///
/// Auto-expand fires as a `tokio::spawn` — the caller returns to the
/// HTTP response before the metadata-bound relation walk completes.
/// Post-processing has its own auto-expand safety net so a failure
/// here doesn't prevent eventual library attribution.
pub async fn commit_grab_and_expand(
    state: &AppState,
    row: &PendingGrab,
    filenames: Vec<String>,
    release_title: &str,
    is_batch: bool,
) -> Option<i64> {
    // A grab from the Search page carries no series: the library series
    // its title names is found, or added when the Search page's auto-add
    // is on, the way the same grab without the picker is linked
    // (`handlers::search::grab_release`). It used to be skipped here, so
    // a batch picked on the Search page downloaded with no grab row and
    // was never imported. `grab_confirm` resolves it first, to report
    // the outcome; the walkaway auto-commit arrives here with none.
    let series_id = match row.series_id {
        Some(id) => id,
        // The callers pass the info hash for a release with no title,
        // which names no series to look up.
        None if release_title == row.info_hash => {
            logger::debug(
                &state.db,
                LogCategory::Grab,
                "skipping grab-row write — no series_id on pending grab and no title",
                &row.info_hash,
            )
            .await;
            return None;
        }
        None => match link_series(state, release_title, is_batch).await.0 {
            Some(id) => id,
            None => {
                // No library series and none added: the torrent still
                // downloads (the caller already issued the resume), and
                // post-processing has no `grabbed_torrents` row to key
                // off.
                logger::info(
                    &state.db,
                    LogCategory::Grab,
                    "Grab not linked to a series: no grab row written",
                    &format!("{} ({})", release_title, row.info_hash),
                )
                .await;
                return None;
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
        return None;
    }

    // The series' absolute-numbering offset, so a pack whose files are
    // numbered `25..48` for the second season records episodes 1..24
    // the way the Wanted page asked for them and the import files them.
    let series = GrabSeries::load(&state.db, series_id).await;
    let ep_nums = episode_numbers_for_commit(release_title, &filenames, &series);

    // Set when the release was downloading for this series already and
    // the pick joined that grab.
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
            // Stamp the dispatch client id captured at preview time so
            // post-processing's `resolve_grab_client` routes the import /
            // delete back through the same client even if defaults change.
            // Without this, picker-confirm and walkaway-auto-commit grabs
            // land NULL-stamped: SAB rows are still rescued by the
            // `SABnzbd_nzo_` hash heuristic, but a BT grab routed to a
            // non-default client (e.g. indexer pinned to seedbox-qBit
            // while local-qBit is the default) silently falls through to
            // the torrent default at import time.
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
            // The source indexer's seed rules, as on every grab path.
            // The preview kept the indexer on its row; the client is the
            // one the preview added the torrent to.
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
            // The release is a `pending` grab already. For this series
            // the picked episodes join it, by hand, as a pick from an
            // interactive list does (`join_pending_grab`): they are
            // tagged below with a grab behind them, and a release
            // Ryokan had taken by itself is the person's from here on.
            // The grab's own flow drives auto-expand. For another
            // series nothing is recorded (the callers refuse that
            // before the client is asked).
            let Some(id) = grabbed_torrents::join_pending_grab(
                &state.db,
                &row.info_hash,
                series_id,
                &ep_nums,
                true,
            )
            .await
            else {
                logger::debug(
                    &state.db,
                    LogCategory::Grab,
                    "grab dedup hit — skipping auto-expand",
                    &row.info_hash,
                )
                .await;
                return None;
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
            return None;
        }
    };

    // The grab's own episodes read as downloading from here on. The
    // direct grab endpoints write these rows themselves; this path
    // (picker confirm, walkaway auto-commit) used to leave the parent
    // untagged, so the Wanted page kept listing a picked episode as
    // missing until the import landed. Auto-expand only backfills what
    // the grab did not already claim, so nothing is written twice.
    let classification = crate::services::source::classify_release_sync(release_title, None);
    let release_group = release_group_from_metadata(&row.release_metadata_json);
    let tags = crate::models::episode_tags::get_for_series(&state.db, series_id)
        .await
        .unwrap_or_default();
    for ep in &ep_nums {
        // An episode with a file on disk keeps its `completed` row. The
        // upsert would replace the file's classification with the
        // pack's, and a cancelled download would then delete the row
        // (`clear_tags_for_removal`) with the file still there. The
        // walkaway auto-commit takes a whole pack, episodes on disk
        // included; a hand-picked upgrade reads as downloading only
        // once the import has replaced the file.
        if tags.get(ep).is_some_and(|t| t.state == "completed") {
            continue;
        }
        // Joined: the grab's own rows are there already.
        if joined
            && tags
                .get(ep)
                .is_some_and(|t| t.state == "grabbed" && t.release_title == release_title)
        {
            continue;
        }
        if let Err(e) = crate::models::episode_tags::record_grab(
            &state.db,
            series_id,
            *ep,
            &classification,
            release_title,
            &release_group,
            0,
            is_batch,
        )
        .await
        {
            logger::warn(
                &state.db,
                LogCategory::Grab,
                &format!("failed to record grabbed tag for episode {ep}"),
                &format!("{} ({})", e, row.info_hash),
            )
            .await;
        }
    }

    // Issue #118 — fire `NotificationEvent::Grabbed` for this commit.
    // No-op early-return when no providers are configured (the
    // foundation PR ships an always-empty cache); subsequent provider
    // PRs flip this from a tree-fall into a real outbound dispatch
    // without further changes here. Indexer name + score aren't
    // resolvable from the picker/walkaway path's `PendingGrab` row
    // (the modal doesn't carry the auto_search scoring context);
    // both default to None. Episode number is the lowest in the
    // parsed range — single-episode grabs use it directly, batches
    // pick the first.
    if joined {
        // Announced, and expanded to its sibling series, by the grab
        // that was joined.
        return Some(grab_id);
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

    // Fire-and-forget the sibling auto-expand. Don't block the HTTP
    // response — the transitive relation walk can take several
    // seconds on cold DETAIL_CACHE, and confirm / auto-commit both
    // want to return as soon as the client-side work is done.
    //
    // A failed fetch or panic inside the spawn drops the auto-expand
    // silently; the import-time call in `services::post_processing`
    // is the safety net that guarantees siblings land eventually.
    if filenames.iter().any(|name| !name.is_empty()) {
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
            )
            .await;
        });
    }

    Some(grab_id)
}

/// The picker's selection as the file list [`commit_grab_and_expand`]
/// takes: every file of the preview in its place, the ones left
/// unticked as empty names, which every name-reading pass skips.
///
/// The list used to be the ticked names alone. Auto-expand records each
/// routed file by its position in the list it is given, and the import
/// reads those positions as the client's file indices, so one unticked
/// file ahead of a sibling's (a README left out of a two-series pack)
/// shifted every route by one: the sibling's last file had no route,
/// fell back to the pack's own series, and replaced that series'
/// episode of the same number.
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
/// no series Ryokan may link it to, or has no title to go by.
pub async fn link_series(
    state: &AppState,
    release_title: &str,
    is_batch: bool,
) -> (
    Option<i64>,
    Option<crate::services::library_link::LibraryLinkOutcome>,
) {
    use crate::services::library_link::LibraryLinkOutcome;
    if release_title.trim().is_empty() {
        return (None, None);
    }
    let outcome = crate::services::library_link::resolve_or_add_series_for_grab(
        state,
        release_title,
        is_batch,
    )
    .await;
    let series_id = match &outcome {
        LibraryLinkOutcome::LinkedExisting { series, .. }
        | LibraryLinkOutcome::LinkedByAnilist { series, .. }
        | LibraryLinkOutcome::AutoAdded { series, .. } => Some(series.id),
        LibraryLinkOutcome::AmbiguousMatch { .. }
        | LibraryLinkOutcome::AutoAddDisabled { .. }
        | LibraryLinkOutcome::DetailFetchFailed { .. }
        | LibraryLinkOutcome::SearchFailed { .. }
        | LibraryLinkOutcome::NoMatch { .. } => None,
    };
    (series_id, Some(outcome))
}

/// The episodes a confirmed grab is for: the selected files' own
/// numbers when any of them parse (a picker grab that kept two files
/// of a twelve-episode batch is a grab for those two, so the Wanted
/// page and the series page show only those as downloading and the
/// import claims only those), else the episodes the release title
/// names for the series ([`relative_title_episodes`]: a single, a
/// range, an absolute-numbered range); an unparseable title yields an
/// empty list, which post-processing tolerates.
///
/// A special (`OVA 01`) is no episode slot, and a pick made only of
/// specials is a grab for no episode at all: the title's range must
/// not stand in for it, or one OVA would tag a whole pack as
/// downloading. Numbers are series-relative: `cumulative_prior_episodes`
/// is taken off an absolute-numbered file the way the import does it
/// (`fallback_ep_offset`), so the row's list matches what the Wanted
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
        if span.special {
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

/// The series a grab records its episode list for: its names (so a bare
/// number right after one is read, a number inside one never is), its
/// format, its numbering (#303: the absolute offset and which reading
/// counts) and its episode count.
#[derive(Debug, Clone, Default)]
pub(crate) struct GrabSeries {
    anchors: SeriesAnchors,
    numbering: Numbering,
    episode_count: Option<i32>,
}

/// A library series' names and format as `release_title` reads them, for
/// reading its releases and its files.
pub(crate) fn series_anchors(row: &Series) -> SeriesAnchors {
    let mut names = vec![
        row.title.clone(),
        row.title_romaji.clone(),
        row.title_english.clone(),
        row.title_native.clone(),
    ];
    names.extend(row.alternate_title_list());
    names.retain(|n| !n.trim().is_empty());
    SeriesAnchors::new(&names).with_specials_as_episodes(!media::is_tv_format(&row.format))
}

impl GrabSeries {
    pub(crate) fn from_row(row: &Series) -> Self {
        Self {
            anchors: series_anchors(row),
            numbering: row.numbering(),
            episode_count: row.episodes,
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
        crate::models::series::get_by_id(db, series_id)
            .await
            .ok()
            .flatten()
            .map(|row| Self::from_row(&row))
            .unwrap_or_default()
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
    relative_episodes(&release_title::parse(title), series, searched, true)
}

/// [`relative_title_episodes`] over an already parsed title. A real tag
/// (`S02E05`) is relative, as the import reads it; so, for a single
/// release, is a season-bound run (`S2 - 05`) that fits the series'
/// episode count (the import's `claimed_ep_offset`). A pack's files are
/// read with no claim, so for a pack only the tag counts. Otherwise a run
/// past `cumulative_prior_episodes` is absolute, judged on its first
/// number (`fallback_ep_offset`), unless `searched` shows the numbering.
///
/// That is `Reading::Either`. A series with one reading (#303) reads
/// every bare run that way, tags aside: a split part's `- 07` is its
/// episode 6 whatever was searched, and `01-12` is `1-11` with 1st
/// STAGE's `01` dropped.
fn relative_episodes(
    parsed: &release_title::ParsedTitle,
    series: &GrabSeries,
    searched: Option<i32>,
    pack: bool,
) -> Vec<i32> {
    let mut raw: Vec<i32> = parsed
        .for_series(&series.anchors)
        .episodes
        .into_iter()
        .collect();
    raw.sort_unstable();
    let (Some(&first), Some(&last)) = (raw.first(), raw.last()) else {
        return raw;
    };
    let cumulative = series.numbering.offset;
    let claim = parsed.episodes.as_ref();
    let tag = numbering::season_tag(parsed);
    let bound_and_fits = !pack
        && claim.is_some_and(|c| c.season.is_some())
        && series.episode_count.is_some_and(|n| last <= n);
    let offset = match series.numbering.reading {
        Reading::Relative => 0,
        // A tag counts within its season, unless it names the TVDB season
        // the split counts in (`S06E07`).
        Reading::Absolute => series.numbering.file_offset(tag, first),
        Reading::Either => match searched {
            _ if tag.is_some() || bound_and_fits => 0,
            Some(ep) if raw.contains(&ep) => 0,
            Some(ep) if cumulative > 0 && raw.contains(&(ep + cumulative)) => cumulative,
            _ => post_processing::fallback_ep_offset(first, cumulative),
        },
    };
    // A single release whose run reaches back past the offset (`- 01-02`
    // for a split part) is one file the import refuses
    // (`resolve_episode`: its first episode is no slot), so it records
    // nothing; a pack only loses the earlier part's numbers.
    if series.numbering.reading == Reading::Absolute && !pack && first - offset <= 0 {
        return Vec::new();
    }
    raw.into_iter()
        .map(|n| n - offset)
        .filter(|n| *n > 0)
        .collect()
}

/// The episodes a grab records (the grab row's list and its `grabbed`
/// tags), series-relative so a sequel's pack `25-48` is its episodes
/// 1-24. One episode searched for or clicked: a single release holds
/// the run its title names around it (`- 05-06`, one file with both,
/// #246), else that episode alone. A pack: the episodes its title
/// names, else every episode of the series (up to
/// [`WHOLE_SERIES_CAP`]), unless the title is a special, an extra or a
/// half episode (an OVA pack of a TV series holds no regular episode). A
/// [`GrabFor::Single`] release that names nothing is episode 1.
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
    let searched = match target {
        GrabFor::Episode(ep) if !is_batch => Some(ep),
        _ => None,
    };
    let relative = relative_episodes(&parsed, series, searched, is_batch);
    let names_no_slot = parsed.extra
        || parsed.half_episode
        || (parsed.is_special_for(&series.anchors) && !series.anchors.specials_are_episodes());
    match target {
        GrabFor::Episode(ep) if !is_batch => {
            if relative.contains(&ep) && relative.len() <= media::MAX_FILE_SPAN as usize {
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

/// Which numbering a grab's recorded episode list is in, against its
/// series' current reading (#303, [`grab_list_numbering`]).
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

/// How a grab's recorded `list` reads for `series`. Only the single
/// absolute reading has two numberings to tell apart: under
/// [`Reading::Either`] a list may hold either and the import's claim rule
/// reads both, as it did before #303. The title decides: a list it
/// reproduces under the series' reading is [`ListNumbering::Series`],
/// one it reproduces with no offset is [`ListNumbering::TitlesOwn`]; a
/// title that names no episode under either reading is
/// [`ListNumbering::Undecided`].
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

/// The library slots a file's parsed span lands in: the import's own
/// rule (`resolve_episode`), a `SxxExx` name is already relative and a
/// bare number is read the way the series' numbering says (#303; a
/// bare offset reads as #30's rule: past `cumulative_prior_episodes` is
/// absolute).
pub(crate) fn file_slot_episodes(
    span: crate::services::media::EpisodeSpan,
    numbering: impl Into<Numbering>,
) -> impl Iterator<Item = i32> {
    let offset = numbering.into().file_offset(span.season, span.first);
    // The import gives a span whose first episode is no slot nothing at
    // all (`resolve_episode`), a split part's `01-02` included.
    let first = span.first - offset;
    let last = if first > 0 { span.last - offset } else { 0 };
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

/// Resolve the parent series's AL detail and invoke `expand_from_files`.
/// Broken out of the spawn so the `?`-style control flow reads cleanly
/// without making every step inside the spawn an `if let Some` ladder.
async fn run_auto_expand(
    db: SqlitePool,
    info_hash: String,
    series_id: i64,
    ep_nums: Vec<i32>,
    grab_id: i64,
    title: String,
    filenames: Vec<String>,
) {
    // Look up anilist_id from series_id. Negative AL IDs (MAL-fallback
    // sentinel per CLAUDE.md) route to Jikan inside
    // `get_anime_detail_with_options`, which correctly returns an
    // AnimeDetail for display purposes but carries the negated id —
    // sibling detection still runs against that shape since
    // expand_from_files already filters `parent_detail.id <= 0`
    // internally.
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
    // `expand_from_files` returns `newly_added_siblings: usize` and
    // handles its own per-sibling error logging; we only surface the
    // count here so a zero-sibling detection run is visible in the
    // logs alongside a match-heavy one. Matches the style of the
    // two DB fetches above which log their outcomes explicitly.
    let newly_added = auto_expand::expand_from_files(
        &db, &filenames, &detail, series_id, &ep_nums, grab_id, &title, &ctx,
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
        // Emit a debug tombstone for the zero-sibling run too — makes
        // "did auto-expand even fire on this grab?" answerable from
        // logs without re-deriving from the absence of an info line.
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

    /// A series known only by its absolute-numbering offset.
    fn offset(cumulative_prior_episodes: i32) -> GrabSeries {
        GrabSeries {
            numbering: Numbering::either(cumulative_prior_episodes),
            ..GrabSeries::default()
        }
    }
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

    /// The list the commit hands auto-expand has every file of the
    /// preview in its place: a route written from it holds the client's
    /// own file indices. With the unticked files dropped, every index
    /// after one was off by the number dropped before it.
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
        // Bare-magnet grab from the global search page (no series
        // attribution) with nothing to look a series up by: the callers
        // pass the info hash for a release with no title. The handler
        // still issues the resume — this helper just bails on the
        // library-attribution write.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(None, "deadbeef");
        let result = commit_grab_and_expand(&state, &row, vec![], "deadbeef", false).await;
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
        // The Search page's picker (and the walkaway commit of one)
        // carries no series. It wrote no row, so the download was never
        // imported.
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
        // Defensive — the handler shouldn't be calling with an empty
        // title, but if it does we don't want to write a grab row
        // with `release_title = ''` (post-processing keys naming
        // off this column).
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "deadbeef");
        let result = commit_grab_and_expand(&state, &row, vec!["a.mkv".into()], "  ", false).await;
        assert!(result.is_none());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn commit_writes_grab_row_with_parsed_episode_numbers() {
        // Happy path: series attribution + a parseable single-episode
        // title → record_grab returns Some(id), the row lands with
        // episode_numbers=[1]. We pass empty `filenames` so the
        // fire-and-forget auto_expand spawn no-ops (the
        // `if !filenames.is_empty()` guard skips it), keeping the
        // test deterministic.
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
        // One OVA out of a twelve-episode pack used to fall through to
        // the title's range and tag all twelve as downloading.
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
        // A title that the parser can't decode (no number tokens at
        // all) writes the grab row with an empty episode_numbers
        // array. Post-processing per-file classification picks up
        // the slack at import time.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 200, "Movie").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "unparseable01");
        let id = commit_grab_and_expand(&state, &row, vec![], "Some Movie [1080p]", false)
            .await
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
            .expect("first commit");
        // As an automatic path leaves the grab it began.
        sqlx::query("UPDATE grabbed_torrents SET automatic = 1 WHERE id = ?")
            .bind(first)
            .execute(&db)
            .await
            .unwrap();

        let second =
            commit_grab_and_expand(&state, &row, vec![], "[G] Show - 01-02.mkv", false).await;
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
        let third =
            commit_grab_and_expand(&state, &elsewhere, vec![], "[G] Show - 01.mkv", false).await;
        assert!(third.is_none(), "another series' download is not joined");
        let tagged_elsewhere: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
                .bind(other)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(tagged_elsewhere, 0);
    }

    #[tokio::test]
    async fn commit_stamps_download_client_id_from_pending_grab() {
        // Picker confirm + walkaway auto-commit both flow through this
        // helper. Without the stamp, post-processing's resolve_grab_client
        // can't route the import / delete back through the same client
        // that received the grab — a non-default-client BT pin would
        // silently fall through to the torrent default at import.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 500, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let mut row = pending_grab_for(Some(series_id), "stamp-hash");
        row.download_client_id = Some(7);
        let id = commit_grab_and_expand(&state, &row, vec![], "[G] Show - 01.mkv", false)
            .await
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
        // Bare-magnet / legacy pending rows with no client capture still
        // round-trip cleanly: the stamp call writes NULL, which is the
        // sentinel post-processing's heuristic chain expects.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 501, "Show").await;
        let state = build_test_app_state(db.clone(), None);
        let row = pending_grab_for(Some(series_id), "null-stamp-hash");
        let id = commit_grab_and_expand(&state, &row, vec![], "[G] Show - 02.mkv", false)
            .await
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
        }
    }

    /// #303: Steel Ball Run 2nd - 3rd STAGE, offset 1 from its split,
    /// reads every bare number absolute only.
    fn split_part() -> GrabSeries {
        GrabSeries {
            anchors: SeriesAnchors::new(&["Steel Ball Run"]),
            numbering: Numbering::resolve(
                1,
                numbering::OffsetSource::Split,
                numbering::NumberingSetting::Automatic,
            )
            .with_tag_season(Some(6)),
            episode_count: Some(11),
        }
    }

    #[test]
    fn a_split_part_records_the_absolute_reading_only() {
        let sbr = split_part();
        let title =
            |n: &str| format!("[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - {n} [1080p]");
        // Searched for episode 6, `- 07` is episode 6.
        assert_eq!(
            grab_episode_list(&title("07"), &sbr, GrabFor::Episode(6), false),
            vec![6]
        );
        // Linked after the fact (Search page, RSS), the same.
        assert_eq!(
            grab_episode_list(&title("07"), &sbr, GrabFor::Whole, false),
            vec![6]
        );
        // A pack is 1-11; 1st STAGE's `01` is no episode of this series.
        assert_eq!(
            grab_episode_list(&title("01-12"), &sbr, GrabFor::Whole, true),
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

    /// #303: tags of the TVDB season the split was confirmed in count on
    /// from 1st STAGE (`S06E07` is episode 6); a season-bound bare number
    /// is a bare number under the absolute reading, as the import reads it.
    #[test]
    fn a_split_part_reads_its_tvdb_season_tags_and_season_bound_numbers_absolute() {
        let sbr = split_part();
        for (title, eps) in [
            (
                "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E07 [1080p]",
                vec![6],
            ),
            (
                "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E01 [1080p]",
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

    /// #303: a single file reaching back into 1st STAGE (`01-02`) is one
    /// the import refuses, so the picker, the commit and the title list
    /// record nothing for it; a pack only loses 1st STAGE's number.
    #[test]
    fn a_split_part_records_nothing_for_a_straddling_file() {
        let sbr = split_part();
        let multi = crate::services::media::EpisodeSpan {
            season: None,
            first: 1,
            last: 2,
            special: false,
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
        // Either never had the rule: a bare offset keeps #30's reading.
        let either = GrabSeries {
            numbering: Numbering::either(1),
            ..sbr.clone()
        };
        assert_eq!(
            file_slot_episodes(multi, either.numbering).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    /// #303: a list recorded before a split part's offset was stored holds
    /// its title's own numbers; one recorded since, the series' reading; a
    /// title that names no episode cannot say which.
    #[test]
    fn a_raw_list_is_told_apart_from_the_series_reading() {
        let sbr = split_part();
        let title = "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 07 [1080p]";
        let reads = |title: &str, list: &[i32], series: &GrabSeries| {
            grab_list_numbering(title, list, series, false)
        };
        assert_eq!(reads(title, &[7], &sbr), ListNumbering::TitlesOwn);
        assert_eq!(reads(title, &[6], &sbr), ListNumbering::Series);
        // An unnumbered release grabbed for an episode, or through the
        // picker, records a list the title cannot place either way.
        assert_eq!(
            reads("[Group] Steel Ball Run [1080p]", &[6], &sbr),
            ListNumbering::Undecided
        );
        // A numbered title whose list is neither reading is the series'
        // own (an episode click on a `- 07` release for episode 3).
        assert_eq!(reads(title, &[3], &sbr), ListNumbering::Series);
        // Only the single absolute reading can tell them apart.
        let either = GrabSeries {
            numbering: Numbering::either(1),
            ..sbr.clone()
        };
        assert_eq!(reads(title, &[7], &either), ListNumbering::Series);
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
        };
        assert_eq!(
            grab_episode_list(
                "[SubsPlease] Jujutsu Kaisen - 05 (1080p)",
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
            one("[SakuraCircle] Saimin Seishidou - 05-06 (DVD 720x480)", 5),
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
                "[SubsPlease] RWBY - Hyousetsu Teikoku - 02 (720p) [4A0FE134].mkv",
                2
            ),
            vec![2]
        );
        // A run wider than one file, or one without the requested
        // episode, is not this grab's.
        assert_eq!(
            one(
                "[SubsPlease] RWBY - Hyousetsu Teikoku (01-12) (720p) [Batch]",
                4
            ),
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
        // An absolute weekly found for a relative target records it.
        let jjk = series("Jujutsu Kaisen", 47, Some(23));
        assert_eq!(
            grab_episode_list(
                "[SubsPlease] Jujutsu Kaisen - 56 (1080p)",
                &jjk,
                GrabFor::Episode(9),
                false
            ),
            vec![9]
        );
        // EternalAnimes' dashless pack (#296).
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
                "[Vodes] Some Series (BDRip)",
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
                "[Vodes] Some Movie (BDRip)",
                &series("Some Movie", 0, Some(12)),
                GrabFor::Whole,
                false
            )
            .is_empty()
        );
        assert_eq!(
            grab_episode_list(
                "[Vodes] Some Movie (BDRip)",
                &series("Some Movie", 0, Some(1)),
                GrabFor::Whole,
                false
            ),
            vec![1]
        );
    }

    #[test]
    fn a_title_number_of_the_series_is_never_recorded() {
        // `Kaiju No. 8 - 09` holds episode 9 alone; a pack of `Mob
        // Psycho 100` that names no episodes takes the series' count.
        let kaiju = series("Kaiju No. 8", 0, Some(12));
        assert_eq!(
            grab_episode_list(
                "[SubsPlease] Kaiju No. 8 - 09 (1080p)",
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
}
