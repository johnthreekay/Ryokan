//! Sibling auto-expansion for multi-series batch releases.
//!
//! Given a batch torrent's file list and its parent's AniList detail,
//! detect sibling anime entries in the pack (sequels, prequels, side
//! stories whose own episodes are present), upsert each into the
//! tracked series table, and write `grabbed_torrent_series` route rows
//! so post-processing can move each file into the correct sibling's
//! folder.
//!
//! Callers:
//! - `handlers::library::search::auto_expand_library_from_pack` — runs
//!   at grab time after qBit returns the torrent's file list.
//! - `services::post_processing` — runs at import time as a fallback
//!   when the grab-time path bailed (e.g. qBit metadata wait timed
//!   out on a slow tracker). Post-processing always has the file list
//!   because it's about to move files, so this is the safety net that
//!   guarantees siblings land correctly even when grab-time expansion
//!   failed.
//!
//! Pure async fn — takes a pre-fetched file list so handler tests can
//! exercise the sibling detection, series upsert, and route-writing
//! logic without spinning up qBittorrent.

use sqlx::SqlitePool;

use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, grabbed_torrents, series};
use crate::services::anilist::AnimeDetail;
use crate::services::numbering::{Numbering, Reading};
use crate::services::release_title::SeriesAnchors;
use crate::services::source::ClassificationResult;
use crate::services::{anilist, auto_search, logger, media, metadata_sync};

/// Grab-time context threaded through the auto-expand path so each
/// detected sibling gets its own `episode_quality_tags` +
/// `episode_grab_history` rows alongside its route record. Without
/// these, the sibling's series page shows UNKNOWN with no progress bar
/// until post-processing runs and backfills the tags.
pub struct AutoExpandGrabContext {
    pub classification: ClassificationResult,
    pub release_group: String,
    pub size_bytes: i64,
}

/// Returns the number of siblings *newly added* to the library
/// (upserts that hit an existing row don't count). Route rows are
/// written regardless — a re-grab of a pack whose siblings are already
/// in the library should still get per-file routing so post-processing
/// can move files to each sibling's folder.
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
        parent_detail,
        parent_series_id,
        parent_episode_numbers,
        grab_id,
        torrent_title,
        grab_ctx,
        When::Grabbed,
    )
    .await
}

/// [`expand_from_files`] for the import's retry, when the download is
/// finished and its files are about to be placed.
/// `parent_episode_numbers` is the grab's own list here too. The import
/// used to pass the series' whole episode range, which was then written
/// back as what the grab covers: a pack of episodes 3 to 6 came out of
/// its import claiming every episode of the series, and an upgrade of
/// any of them removed the pack from the client.
///
/// No `grabbed` tag row is written for the grab's own series: the
/// import writes each landed file's row itself a moment later, and a
/// row written here would replace the one describing a file already on
/// disk with an unclassified one.
#[allow(clippy::too_many_arguments)]
pub async fn expand_from_files_at_import(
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
        parent_detail,
        parent_series_id,
        parent_episode_numbers,
        grab_id,
        torrent_title,
        grab_ctx,
        When::Importing,
    )
    .await
}

/// How many earlier episodes a pack's files count the parent's own on
/// from: the parent's offset when every number in them is past it, with
/// no season tag to count within (`Mob Psycho 100 - 13` to `- 37` for
/// the second season, after twelve episodes), else 0. A split part
/// (#303) is numbered on whatever else the pack holds.
fn counts_on_from(filenames: &[String], numbering: Numbering, anchors: &SeriesAnchors) -> i32 {
    if numbering.offset <= 0 || numbering.reading == Reading::Relative {
        return 0;
    }
    let mut numbered = false;
    for name in filenames
        .iter()
        .filter(|name| auto_search::is_media_filename(name))
    {
        let Some(span) = media::parse_file_path_for(name, anchors) else {
            continue;
        };
        if span.special && !anchors.specials_are_episodes() {
            continue;
        }
        let an_own_number = numbering.reading == Reading::Either && span.first <= numbering.offset;
        if span.season.is_some() || an_own_number {
            return 0;
        }
        numbered = true;
    }
    if numbered { numbering.offset } else { 0 }
}

/// Which of the two call sites is asking.
#[derive(Clone, Copy, PartialEq, Eq)]
enum When {
    Grabbed,
    Importing,
}

#[allow(clippy::too_many_arguments)]
async fn expand(
    db: &SqlitePool,
    filenames: &[String],
    parent_detail: &AnimeDetail,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    grab_ctx: &AutoExpandGrabContext,
    when: When,
) -> usize {
    // Misgrab guardrails: judge the file list before anything is
    // written. A detected misgrab must not upsert siblings, write
    // routes, or widen the grab's episode coverage; the unclaimed-files
    // fallback below would otherwise route every wrong file to the
    // parent and legitimize the grab.
    //
    // The verdict may already be stamped: the grab-time waiter polls
    // the client for minutes, and the sweep can read the file list,
    // condemn the grab, and remove the torrent in between two polls.
    // A stamped misgrab is final whoever stamped it; only an unjudged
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

    // Depth-1 transitive relation walk: AniList's relation graph has
    // missing direct edges across split sagas (Monogatari is the
    // motivating case — Owarimonogatari 21262 does not list
    // Owarimonogatari 2nd Season 99423 as a direct neighbor, but
    // reaches it via the shared saga graph). Before running sibling
    // detection we fetch each walkable direct neighbor's AL detail,
    // then graft its OWN relations onto the parent so
    // `detect_sibling_entries_in_pack` sees a broader candidate pool.
    // Fetches are capped by `auto_search::TRANSITIVE_WALK_MAX_FETCHES`.
    // Failures are soft — any neighbor we can't fetch is silently
    // skipped and detection falls back to the parent's direct relations.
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
    let neighbor_details: std::collections::HashMap<i64, anilist::AnimeDetail> =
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
                    // Recover partial results from DETAIL_CACHE: chunks
                    // that completed before the failure already wrote
                    // their entries (the batch helper aborts on Err but
                    // the writes survive).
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
        if !neighbor_details.contains_key(rel_id) {
            let rel_type = walk_id_to_type.get(rel_id).cloned().unwrap_or_default();
            tracing::debug!(
                "auto-expand: transitive neighbor missing from batch rel_id={} rel_type={}",
                rel_id,
                rel_type
            );
        }
    }
    let expanded_parent =
        auto_search::expand_parent_with_transitive_relations(parent_detail, &neighbor_details);
    // A number the parent's own name holds is never a file's episode,
    // and an absolute-numbered file lands in its relative slot, the
    // numbering `parent_episode_numbers` and the import both use. The
    // names are the import's own (`series_anchors`: the row's title and
    // alternate titles too), so both read a file alike.
    let parent_row = series::get_by_id(db, parent_series_id).await.ok().flatten();
    let parent_numbering = parent_row
        .as_ref()
        .map(series::Series::numbering)
        .unwrap_or_default();
    let parent_anchors = match &parent_row {
        Some(row) => crate::services::grab_commit::series_anchors(row),
        None => SeriesAnchors::new(&auto_search::collect_aliases(parent_detail))
            .with_specials_as_episodes(!media::is_tv_format(&parent_detail.format)),
    };
    let siblings = auto_search::detect_siblings_numbered_from(
        filenames,
        &expanded_parent,
        counts_on_from(filenames, parent_numbering, &parent_anchors),
    );

    // No early bail when `siblings.is_empty()` — the parent-file walk
    // below still needs to run so the grab row's `episode_numbers` +
    // `is_batch` get corrected from the discovered file shape. A
    // single-series BD batch (no siblings) is the common case for the
    // Houseki no Kuni / Land of the Lustrous bug: title carries no
    // batch keyword + no episode range, `record_grab` registered
    // `[1]` + `is_batch=false`, post-processing's `grab_claims_episode`
    // guard then rejects every file beyond ep 1.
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

    let siblings_considered = siblings.len();
    let mut added = 0_usize;
    let mut claimed: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut routes: Vec<grabbed_torrents::GrabSeriesRoute> = Vec::new();

    for sibling in siblings {
        let primary_title = if !sibling.title_english.is_empty() {
            sibling.title_english.clone()
        } else {
            sibling.title_romaji.clone()
        };

        // Upsert finds the sibling by AniList id (or promotes its
        // MAL-fallback row), so a sibling already in the library
        // updates in place instead of duplicating. A sibling sharing
        // the parent's MAL id stays its own series (#292).
        let upsert_result = series::upsert(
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
                // Relation cards don't carry end_year — the background
                // metadata refresh populates it.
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

            // Kick off a background metadata refresh so the full
            // detail (description, artwork, end_year, etc.) gets
            // hydrated for the UI. Fire-and-forget — the route is
            // already recorded below either way.
            let db_clone = db.clone();
            tokio::spawn(async move {
                if let Ok(Some(tracked)) = series::get_by_id(&db_clone, sibling_id).await {
                    let force_fallback = config::get_config(&db_clone)
                        .await
                        .ok()
                        .flatten()
                        .map(|c| c.force_mal_fallback)
                        .unwrap_or(false);
                    let _ =
                        metadata_sync::refresh_series_metadata(&db_clone, &tracked, force_fallback)
                            .await;
                }
            });
        }

        // Derive episode numbers per sibling so find_imported_for_episode
        // can locate this route when an upgrade later targets one of
        // the sibling's episodes.
        //
        // The stored ep_nums are *effective* (post-offset) numbers so
        // an upgrade searching by episode 1 of Owari S2 finds a route
        // whose files were originally numbered E14 on disk.
        let mut ep_nums: Vec<i32> = Vec::new();
        let sibling_anchors = SeriesAnchors::new(&[
            sibling.title_romaji.as_str(),
            sibling.title_english.as_str(),
            sibling.title_native.as_str(),
        ])
        .with_specials_as_episodes(!media::is_tv_format(&sibling.format));
        for &file_idx in &sibling.file_indices {
            if let Some(name) = filenames.get(file_idx)
                && let Some(span) = media::parse_file_path_for(name, &sibling_anchors)
            {
                // Every episode a multi-episode file holds (issue #246).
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

        for &i in &sibling.file_indices {
            claimed.insert(i);
        }

        // Write per-episode grab history + quality tag rows for this
        // sibling so its episode list shows `state=grabbed` in the UI
        // (progress bar + "came from X GB batch" tooltip). Every
        // auto-expand firing is a batch by definition, so
        // `is_batch=true` is always correct here.
        for &local_ep in &ep_nums {
            if let Err(e) = episode_tags::record_grab(
                db,
                sibling_id,
                local_ep,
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
                        "Auto-expand: failed to backfill grab history for sibling {} ep {}",
                        sibling_id, local_ep,
                    ),
                    &format!("{}: {}", torrent_title, e),
                )
                .await;
            }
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

    // Parent route: every media file not claimed by a sibling routes
    // to the parent series.
    let parent_file_indices: Vec<usize> = (0..filenames.len())
        .filter(|i| {
            filenames
                .get(*i)
                .map(|n| auto_search::is_media_filename(n))
                .unwrap_or(false)
                && !claimed.contains(i)
        })
        .collect();

    // Backfill grab-tag rows for parent files whose parsed episode
    // number exceeds what the caller's `parent_episode_numbers` covered.
    // Motivating case: the [smol] Owarimonogatari BD splits the 48-min
    // aired ep 1 into two files, so S1 has files for eps 1..=13 on
    // disk even though AL reports 12 eps. `batch_episode_numbers` only
    // produced 1..=12 at grab time; without this pass the S1 ep 13
    // row never renders in the UI until post-processing imports the
    // file. Write the overflow tag rows now so the user sees a
    // "downloading" row for ep 13 the moment the pack is queued.
    //
    // While walking parent files, also accumulate the full set of
    // episode numbers actually present so we can correct the grab
    // row's `episode_numbers` + `is_batch` once we know the true
    // file shape. Without that correction, post-processing's
    // `grab_claims_episode` guard rejects every parent file beyond
    // what the grab originally registered (BD batches with no
    // episode-range or batch keyword in the title — like
    // "[Arid] Land of the Lustrous [BDRip 1080p Hi10 FLAC]" —
    // come in as `episode_numbers=[1], is_batch=0` and post-
    // processing only imports ep 1).
    let parent_eps_covered: std::collections::HashSet<i32> =
        parent_episode_numbers.iter().copied().collect();
    let mut all_parent_eps: std::collections::BTreeSet<i32> =
        parent_eps_covered.iter().copied().collect();
    for &file_idx in &parent_file_indices {
        let Some(name) = filenames.get(file_idx) else {
            continue;
        };
        let Some(span) = media::parse_file_path_for(name, &parent_anchors) else {
            continue;
        };
        // A TV series' special (`OVA 01`) is filed under Specials, no
        // episode slot: tagging its number would mark a regular episode
        // grabbed, and the specials cleanup would then delete that row.
        if span.special && !parent_anchors.specials_are_episodes() {
            continue;
        }
        // Every episode a multi-episode file holds (issue #246).
        for raw_ep in crate::services::grab_commit::file_slot_episodes(span, parent_numbering) {
            if raw_ep <= 0 {
                continue;
            }
            all_parent_eps.insert(raw_ep);
            if when == When::Importing || parent_eps_covered.contains(&raw_ep) {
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

    // Correct the grab row's `episode_numbers` + `is_batch` if the
    // discovered file set goes beyond what `record_grab` originally
    // wrote. Drives post-processing's `grab_claims_episode` guard so
    // every parent file imports correctly even when title-based batch
    // detection missed (no `[BD]` / `Batch` / `Complete` / episode-
    // range token, common with BD release groups like Arid / Legion).
    //
    // Filter on `> 1` so a single-episode grab whose file count is 1
    // doesn't get falsely flagged as `is_batch=true`.
    let parent_ep_vec: Vec<i32> = all_parent_eps.iter().copied().collect();
    if parent_ep_vec.len() > 1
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

    if !routes.is_empty() && !parent_file_indices.is_empty() {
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

        let parent_files: Vec<String> = parent_file_indices
            .iter()
            .map(|&i| filenames[i].clone())
            .collect();
        routes.push(grabbed_torrents::GrabSeriesRoute {
            grab_id,
            series_id: parent_series_id,
            file_indices: parent_file_indices,
            episode_numbers: parent_episode_numbers.to_vec(),
            matched_subtitle: String::new(),
            // Parent-route files use their own arc-local numbering, no
            // offset, unless they are numbered on from the earlier
            // seasons; a split part's always are (#303). The import
            // reads a split part's own route with its numbering, not
            // this offset, so a tag counts the way the coverage above
            // was read (`route_offset_for`).
            episode_offset: match parent_numbering.reading {
                Reading::Absolute => parent_numbering.offset,
                _ => counts_on_from(&parent_files, parent_numbering, &parent_anchors),
            },
        });
    }

    if !routes.is_empty()
        && let Err(e) = grabbed_torrents::record_grab_series_routes(db, &routes).await
    {
        logger::warn(
            db,
            LogCategory::Library,
            &format!(
                "auto-expand: failed to write route rows for '{}'",
                torrent_title
            ),
            &e.to_string(),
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

    /// Issue #45 follow-up: simulate the post-processing retry path.
    /// Grab-time auto-expand failed (metadata wait timed out on a slow
    /// tracker), so there's a parent series row + a grab row but no
    /// route rows. post_processing::import_torrent calls
    /// `expand_from_files` at import time with the file list qBit
    /// finally returned. Verify that:
    ///   1. the sibling (Egypt-hen) gets auto-added,
    ///   2. sibling + parent routes get written,
    ///   3. sibling route has offset=24 mapping E25..=E48 to local 1..=24.
    ///
    /// This is the path that would have rescued the
    /// HorribleSubs JoJo P3 48-ep grab the user reported.
    #[tokio::test]
    async fn expand_from_files_rescues_grab_when_called_at_post_processing_time() {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        crate::models::migrate(&db).await.expect("migrate");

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

        // A grab row exists (the user did grab the pack) but no routes
        // were written because grab-time auto-expand timed out.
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
        parent_detail.relations.push(related_entry(
            22663,
            "JoJo's Bizarre Adventure: Stardust Crusaders - Egypt-hen",
            Some(24),
        ));

        let filenames: Vec<String> = (1..=48)
            .map(|n| format!("[HorribleSubs] JoJo Stardust - {:02} [720p].mkv", n))
            .collect();

        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: String::new(),
            size_bytes: 0,
        };

        let added = expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &(1..=24).collect::<Vec<_>>(),
            grab_id,
            "[HorribleSubs] JoJo P3 (1-48)",
            &ctx,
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
    }

    /// The whole way for a II + III pack numbered through: the routes
    /// put `13` to `25` on the second season as its 1 to 13, and `26` to
    /// `37` on the third, which is in the library, as its 1 to 12.
    #[tokio::test]
    async fn a_numbered_through_pack_is_split_between_its_two_seasons() {
        // The neighbors' details are asked for on the way; nothing here
        // reaches the network.
        unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9") };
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
        let title = "[Hall_of_C] Mob Psycho 100 II + III [1080p]";
        let grab_id = grabbed_torrents::record_grab(&db, "mobpack", title, second, &[], true)
            .await
            .unwrap()
            .unwrap();
        let files: Vec<String> = (13..=37)
            .map(|n| format!("[Hall_of_C] Mob Psycho 100 - {n} [1080p].mkv"))
            .collect();

        let added = expand_from_files_at_import(
            &db,
            &files,
            &detail,
            second,
            &[],
            grab_id,
            title,
            &AutoExpandGrabContext {
                classification: ClassificationResult::unknown(),
                release_group: String::new(),
                size_bytes: 0,
            },
        )
        .await;
        unsafe { std::env::remove_var("RYOKAN_ANILIST_API_BASE") };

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

    /// Issue #45 follow-up: auto-expand must backfill a grab-tag row
    /// for parent-side episodes whose parsed number exceeds the
    /// caller's `parent_episode_numbers` set (AL-overflow case). Without
    /// this, the [smol] Owari BD's E13 never renders in the UI until
    /// post-processing imports it — the user sees 12 rows during the
    /// download with no indication that a 13th is coming.
    #[tokio::test]
    async fn expand_writes_grab_tag_for_parent_al_overflow_episodes() {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        crate::models::migrate(&db).await.expect("migrate");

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
            "[smol] Monogatari - S07 [BD 1080p HEVC Opus]",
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

        // 13 parent files + 7 sibling files. Parent caller passes
        // 1..=12 (AL's count), so E13 is the overflow case we want to
        // backfill.
        let mut filenames: Vec<String> = Vec::new();
        for n in 1..=13 {
            filenames.push(format!(
                "[smol] Monogatari - S07E{:02} - Owarimonogatari (BD 1080p).mkv",
                n
            ));
        }
        for n in 14..=20 {
            filenames.push(format!(
                "[smol] Monogatari - S07E{:02} - Owarimonogatari Second Season (Ge) (BD 1080p).mkv",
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
            "[smol] Monogatari - S07 [BD 1080p HEVC Opus]",
            &ctx,
        )
        .await;

        // The parent should now have a quality_tag row for E13 even
        // though it wasn't in parent_episode_numbers. The caller's
        // grab handler writes 1..=12; expand_from_files fills the gap.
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

    /// Regression for the Land of the Lustrous (Houseki no Kuni) case:
    /// Seerr-driven add → auto_search picked the [Arid] BD batch
    /// release. The release title carries no episode-range token and
    /// no "[BD]"/"Batch"/"Complete" keyword, so:
    ///   - `parse_release_numbers` returned empty,
    ///   - `batch_episode_numbers` fell back to `[1]`,
    ///   - `detect_batch_from_title` returned false
    ///
    /// (the title readers of the time, since replaced by `release_title`).
    ///
    /// The grab row lands as `episode_numbers=[1], is_batch=0`, and
    /// post-processing's `grab_claims_episode` guard rejects every
    /// file beyond ep 1 — eps 2..=12 land on disk via the auto-expand
    /// overflow path but their history rows stay stuck at `grabbed`
    /// because post-processing never imports their files.
    ///
    /// `expand_from_files` should observe the actual file shape
    /// (12 episode files for the parent series) and overwrite the
    /// grab row's `episode_numbers` + `is_batch` so the post-
    /// processing guard sees the full picture when the torrent lands.
    #[tokio::test]
    async fn expand_corrects_grab_row_when_title_misses_batch_indicators() {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        crate::models::migrate(&db).await.expect("migrate");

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

        // record_grab simulates the title-only registration: episode_numbers=[1]
        // (the auto_search target ep) and is_batch=false (title-detect missed).
        let torrent_title =
            "[Arid] Land of the Lustrous [Dual-Audio][BDRip 1080p Hi10 FLAC] | Houseki no Kuni";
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
        let filenames: Vec<String> = (1..=12)
            .map(|n| {
                format!(
                    "[Arid] Land of the Lustrous - {:02} (BD 1080p Hi10 FLAC).mkv",
                    n
                )
            })
            .collect();
        let parent_episode_numbers: Vec<i32> = vec![1]; // mirrors batch_episode_numbers' fallback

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

        // The grab row's episode_numbers should now cover 1..=12 (the
        // discovered set) and is_batch should be true.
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
            "grab row should be corrected to cover all 12 discovered episodes"
        );
        assert_eq!(row.1, 1, "grab row should be flipped to is_batch=true");
    }

    #[tokio::test]
    async fn expand_from_files_ignores_files_the_client_was_told_to_skip() {
        // A partial pick from the file picker: the client holds the
        // whole pack but downloads one file. The import-time pass gets
        // the skipped files as empty names (index-aligned with the
        // client's list) and must neither widen the grab to the pack
        // nor mark the skipped episodes as downloading.
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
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
        let title = "[Judas] Bocchi the Rock! (Season 1) [BD 1080p] (Batch)";
        let grab_id = grabbed_torrents::record_grab(&db, hash, title, parent_id, &[2], true)
            .await
            .unwrap()
            .unwrap();
        let parent_detail = empty_anime_detail(130003, "BOCCHI THE ROCK!", Some(12));
        let filenames: Vec<String> = (1..=12)
            .map(|n| {
                if n == 2 {
                    format!(
                        "[Judas] Bocchi the Rock! (Season 01)/[Judas] Bocchi the Rock! - {n:02}.mkv"
                    )
                } else {
                    String::new()
                }
            })
            .collect();
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: "Judas".to_string(),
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

    /// The import's retry adds what the files hold to the grab's own
    /// list and writes no `grabbed` row for the grab's series: the
    /// import tags each file as it lands, and a row written here would
    /// replace the one that describes a file already on disk.
    #[tokio::test]
    async fn the_import_time_retry_adds_only_what_the_files_hold() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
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
        let title = "[Judas] Sousou no Frieren (07-08) [BD 1080p]";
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
            .map(|n| format!("[Judas] Sousou no Frieren - S01E{n:02}.mkv"))
            .collect();
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: String::new(),
            size_bytes: 0,
        };

        expand_from_files_at_import(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &[7, 8],
            grab_id,
            title,
            &ctx,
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
        // The grab-time waiter can lose the race to the sweep: by the
        // time the client hands back the file list, the sweep has
        // condemned the grab, removed the torrent, and blocklisted it.
        // A stamped misgrab is final, even for a file list that would
        // verify on its own; nothing may be written for it.
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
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
            "[H-Enc] Kowaremono Risa The Animation 01-02",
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
            "[H-Enc] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01.mkv"
                .to_string(),
            "[H-Enc] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 02.mkv"
                .to_string(),
        ];
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: "H-Enc".to_string(),
            size_bytes: 0,
        };

        let added = expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &[1],
            grab_id,
            "[H-Enc] Kowaremono Risa The Animation 01-02",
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

        // A stamp in the other direction is honored too: a verified
        // grab is not judged again (no second verdict log) and the
        // call proceeds.
        let ok_id = grabbed_torrents::record_grab(
            &db,
            "0123456789012345678901234567890123456789",
            "[H-Enc] Kowaremono Risa The Animation 01-02 v2",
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
            "[H-Enc] Kowaremono Risa The Animation 01-02 v2",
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
        // Misgrab guardrails: the unclaimed-files fallback used to route
        // every wrong file to the parent and widen the grab's episode
        // coverage. The verdict now runs first and a misgrab returns
        // before any write.
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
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
            "[Xonline] Grisaia Phantom Trigger The Animation",
            parent_id,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        let parent_detail = empty_anime_detail(21521, "Kowaremono: Risa THE ANIMATION", Some(1));
        let filenames: Vec<String> = vec![
            "[Xonline] Grisaia Phantom Trigger The Animation - 01 (BD 1920p x.264-10Bit Flac) [2E112DAF].mkv".to_string(),
            "[Xonline] Grisaia Phantom Trigger The Animation - 02 (BD 1920p x.264-10Bit Flac) [02964F5A].mkv".to_string(),
        ];
        let ctx = AutoExpandGrabContext {
            classification: ClassificationResult::unknown(),
            release_group: "Xonline".to_string(),
            size_bytes: 0,
        };

        let added = expand_from_files(
            &db,
            &filenames,
            &parent_detail,
            parent_id,
            &[1],
            grab_id,
            "[Xonline] Grisaia Phantom Trigger The Animation",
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

        // The legitimate release still expands as before (nothing to add
        // here, but the verdict is verified and the call proceeds).
        let good_id = grabbed_torrents::record_grab(
            &db,
            "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
            "[H-Enc] Kowaremono Risa The Animation 01-02",
            parent_id,
            &[1],
            true,
        )
        .await
        .unwrap()
        .unwrap();
        let good_files = vec![
            "[H-Enc] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01.mkv"
                .to_string(),
            "[H-Enc] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 02.mkv"
                .to_string(),
        ];
        let _ = expand_from_files(
            &db,
            &good_files,
            &parent_detail,
            parent_id,
            &[1],
            good_id,
            "[H-Enc] Kowaremono Risa The Animation 01-02",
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
        // A pack named by the series' alternate title, the name the
        // groups use when AniList's titles do not match. The verdict
        // here read the bare provider detail, so the pack was a
        // misgrab, while a single file of the same name was verified by
        // the import path, which folds the alternates in.
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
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
