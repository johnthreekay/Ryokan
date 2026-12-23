//! The second stage: which series each file of a download goes to, and how
//! the numbers in its name count there.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::sync::OwnedRwLockReadGuard;

use crate::models::log::LogCategory;
use crate::models::metadata_cache::{self, CachedSeriesMetadata};
use crate::models::{grabbed_torrents, series};
use crate::services::auto_expand;
use crate::services::download_client::DownloadFile;
use crate::services::grab_commit::{self, GrabSeries};
use crate::services::identify::FileOwner;
use crate::services::numbering::{Numbering, Reading as Numbers};
use crate::services::source::ClassificationResult;
use crate::services::{cour_tags, logger};

use super::super::files_into;
use super::download::Download;
use super::{Import, ImportOutcome, Stop};

pub(super) struct Reading<'a> {
    import: Import<'a>,
    /// The videos to file.
    pub(super) videos: Vec<(usize, &'a DownloadFile)>,
    /// Auto-expand's per-file routes; empty means every file targets
    /// `grab.series_id`.
    pub(super) routes: Vec<grabbed_torrents::GrabSeriesRoute>,
    /// file_idx → (target series_id, episode_offset). The offset comes off
    /// the parsed number, so an absolute-numbered pack lands on each
    /// sibling's own episodes; 0 for sibling-relative numbering.
    pub(super) routes_by_file: HashMap<usize, (i64, i32)>,
    /// Only what a route names is imported.
    pub(super) routed_only: bool,
    /// The files whose names give them to another entry of the franchise.
    pub(super) named_elsewhere: Vec<Option<FileOwner>>,
    /// How the grab's series reads this download, judged by the client's
    /// whole list: a file left out of the download still shows which
    /// numbering the pack uses.
    pack_numbering: Numbering,
    /// How this download's files are numbered for the grab's own series: as
    /// the series is, unless the release numbers a later cour's season its
    /// own way. `None` when its tags can't be read for it. A pack's files left
    /// out of the download show that too, and another entry's never do.
    pub(super) own_numbering: Option<Numbering>,
    /// The claims on the folders of the siblings a pack is filed under. The
    /// grab's own series is claimed by the caller (`files_into`).
    _siblings: Vec<OwnedRwLockReadGuard<()>>,
}

/// The names a download is read by.
struct Names<'a> {
    whole_list: &'a [String],
    /// The whole list, or nothing where it can be of the folder every usenet
    /// job shares: a single episode's grab, whose other files say nothing
    /// of it.
    listed: &'a [String],
    /// Nor are those files a pack that its title was given to.
    pack_title: &'a str,
}

impl<'a> Reading<'a> {
    pub(super) async fn of(import: Import<'a>, download: &'a Download) -> Result<Self, Stop> {
        let Import { state, grab, .. } = import;
        let whole_list: Vec<String> = download.files.iter().map(|f| f.name.clone()).collect();
        let may_be_shared = download.files_from_walk && !grab.is_batch;
        let names = Names {
            listed: if may_be_shared { &[] } else { &whole_list },
            pack_title: if may_be_shared {
                ""
            } else {
                &grab.torrent_name
            },
            whole_list: &whole_list,
        };
        let pack_numbering = pack_numbering(import, &names).await;

        let mut routes = grabbed_torrents::get_series_routes(&state.db, grab.id)
            .await
            .unwrap_or_default();
        let grab_detail = metadata_cache::get_by_series_id(&state.db, grab.series_id).await;
        let named_elsewhere = named_elsewhere(import, &grab_detail, &names).await;
        let mut routed_only = grabbed_torrents::imports_routed_files_only(&state.db, grab.id).await;
        let mut videos = download.videos();

        // Grab-time auto-expand gives up when the client's metadata wait
        // times out; a batch with no routes retries sibling detection here.
        // After the readiness, misgrab and visibility checks, so a pack that
        // waits does not run it every tick, and at most once an hour, since a
        // pack whose files are all left behind comes back every tick past
        // this point and a retry that finds no sibling writes nothing.
        //
        // Never for a pack that imports only what its routes name: the series
        // whose route is missing left the library, and this would add it back.
        // Nor for the rest of a pack, whose other files went by the old answer.
        //
        // With routes, a video none of them takes can be one that only its number
        // gives to a sequel, which waits for this.
        let routed: HashSet<usize> = routes
            .iter()
            .flat_map(|route| route.file_indices.iter().copied())
            .collect();
        let all_decided = !routes.is_empty()
            && videos.iter().all(|(file_idx, _)| {
                routed.contains(file_idx) || named_elsewhere[*file_idx].is_some()
            });
        if !all_decided
            && !download.is_the_rest
            && (grab.is_batch
                || videos
                    .iter()
                    .any(|(file_idx, _)| named_elsewhere[*file_idx].is_some()))
            && grab.series_id > 0
            && !routed_only
            && import.first_said_for("import-expand", Duration::from_secs(3600))
            && expand(
                import,
                download,
                &grab_detail,
                &names,
                pack_numbering,
                &routed,
            )
            .await
        {
            // Reload whatever it returned: routes are written even
            // when no sibling was newly added.
            routes = grabbed_torrents::get_series_routes(&state.db, grab.id)
                .await
                .unwrap_or_default();
            routed_only = grabbed_torrents::imports_routed_files_only(&state.db, grab.id).await;
        }

        let routes_by_file: HashMap<usize, (i64, i32)> = routes
            .iter()
            .flat_map(|r| {
                let series_id = r.series_id;
                let offset = r.episode_offset;
                r.file_indices
                    .iter()
                    .map(move |i| (*i, (series_id, offset)))
            })
            .collect();

        let mut siblings = Vec::new();
        for route in routes.iter().filter(|r| r.series_id != grab.series_id) {
            match files_into(&state.db, route.series_id) {
                Some(claim) => siblings.push(claim),
                None => return Err(ImportOutcome::NotReady.into()),
            }
        }

        // A pack one of whose series left the library
        // (`hand_shared_grabs_to_siblings`, `route_only_packs_feeding`), whose
        // files no route names were the departed series', or one with a show's
        // specials beside an OVA's or film's files (auto-expand). Falling back
        // to the grab's series would file them over its episodes, so they are
        // left behind, which keeps the download in the client.
        if routed_only {
            videos.retain(|(file_idx, _)| routes_by_file.contains_key(file_idx));
            if videos.is_empty() {
                return Err(ImportOutcome::NotReady.into());
            }
        }

        leave_other_entries(import, &mut videos, &routes_by_file, &named_elsewhere).await;
        if videos.is_empty() {
            return Err(ImportOutcome::NotReady.into());
        }

        let own_numbering =
            own_numbering(import, &names, &videos, &named_elsewhere, pack_numbering).await;
        Ok(Self {
            import,
            videos,
            routes,
            routes_by_file,
            routed_only,
            named_elsewhere,
            pack_numbering,
            own_numbering,
            _siblings: siblings,
        })
    }

    /// The series a file goes to: its route's, else the grab's.
    pub(super) fn target_of(&self, file_idx: usize) -> i64 {
        self.routes_by_file
            .get(&file_idx)
            .map_or(self.import.grab.series_id, |(series_id, _)| *series_id)
    }

    pub(super) fn numbering_of(&self, series: &series::Series) -> Numbering {
        match self.own_numbering {
            Some(numbering) if series.id == self.import.grab.series_id => numbering,
            _ => series.numbering(),
        }
    }

    /// The numbering of the grab's own files in a pack: the tags as this
    /// download reads them, the bare numbers as the whole pack does.
    pub(super) fn own_numbering_in_a_pack(&self) -> Numbering {
        self.own_numbering
            .map_or(self.pack_numbering, |tags| Numbering {
                reading: self.pack_numbering.reading,
                ..tags
            })
    }
}

async fn pack_numbering(import: Import<'_>, names: &Names<'_>) -> Numbering {
    let Import { state, grab, .. } = import;
    let mut pack_numbering = GrabSeries::load(&state.db, grab.series_id)
        .await
        .numbering_of(
            &grab.torrent_name,
            names.whole_list.iter().map(String::as_str),
        );
    if let Ok(Some(row)) = series::get_by_id(&state.db, grab.series_id).await {
        let anchors = grab_commit::series_anchors(&row);
        pack_numbering.other_seasons =
            cour_tags::other_seasons(&state.db, &row, names.listed, &anchors).await;
    }
    pack_numbering
}

async fn named_elsewhere(
    import: Import<'_>,
    grab_detail: &Result<Option<CachedSeriesMetadata>, sqlx::Error>,
    names: &Names<'_>,
) -> Vec<Option<FileOwner>> {
    let Import { state, grab, .. } = import;
    let Ok(Some(cached)) = grab_detail else {
        return vec![None; names.whole_list.len()];
    };
    let row = series::get_by_id(&state.db, grab.series_id)
        .await
        .ok()
        .flatten();
    auto_expand::files_of_other_entries(
        &state.db,
        row.as_ref(),
        &cached.detail,
        names.whole_list,
        names.pack_title,
    )
    .await
    .files
}

/// Look for the siblings a pack's files belong to again. `false` when the
/// series' metadata was not there to look with.
async fn expand(
    import: Import<'_>,
    download: &Download,
    grab_detail: &Result<Option<CachedSeriesMetadata>, sqlx::Error>,
    names: &Names<'_>,
    pack_numbering: Numbering,
    routed: &HashSet<usize>,
) -> bool {
    let Import { state, grab, .. } = import;
    match grab_detail {
        Ok(Some(cached)) => {
            // A file the client skips never lands, so it must not
            // widen coverage or add a sibling. An empty name keeps
            // the indices aligned with the client's list.
            let filenames: Vec<String> = download
                .files
                .iter()
                .map(|f| {
                    if f.wanted {
                        f.name.clone()
                    } else {
                        String::new()
                    }
                })
                .collect();
            // The tag rows this writes are reclassified after the
            // download lands, so an unknown classification is fine.
            let ctx = auto_expand::AutoExpandGrabContext {
                classification: ClassificationResult::unknown(),
                release_group: String::new(),
                size_bytes: 0,
            };
            // The grab's own list, never the series' whole range:
            // this is written back as what the grab covers.
            let _ = auto_expand::expand_from_files_at_import(
                &state.db,
                &filenames,
                names.whole_list,
                &cached.detail,
                grab.series_id,
                &grab.episode_numbers,
                grab.id,
                &grab.torrent_name,
                names.pack_title,
                &ctx,
                pack_numbering,
                &download.source_base,
                routed,
            )
            .await;
            true
        }
        Ok(None) => {
            // The metadata sync has not cached this series yet.
            logger::debug(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Auto-expand retry skipped for '{}' — no cached AniList detail for parent series_id={}",
                    grab.torrent_name, grab.series_id,
                ),
                "",
            )
            .await;
            false
        }
        Err(e) => {
            logger::debug(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Auto-expand retry skipped for '{}' — metadata_cache lookup failed for parent series_id={}",
                    grab.torrent_name, grab.series_id,
                ),
                &e.to_string(),
            )
            .await;
            false
        }
    }
}

/// A file of another entry that no route takes there is no episode of the
/// grab's series, whatever its number: filed here it would replace one. It
/// is left behind.
async fn leave_other_entries(
    import: Import<'_>,
    videos: &mut Vec<(usize, &DownloadFile)>,
    routes_by_file: &HashMap<usize, (i64, i32)>,
    named_elsewhere: &[Option<FileOwner>],
) {
    let Import { state, grab, .. } = import;
    let mut left_elsewhere: Vec<&str> = Vec::new();
    videos.retain(|(file_idx, file)| {
        let routed_away = routes_by_file
            .get(file_idx)
            .is_some_and(|(series_id, _)| *series_id != grab.series_id);
        if routed_away || named_elsewhere[*file_idx].is_none() {
            return true;
        }
        left_elsewhere.push(&file.name);
        false
    });
    if !left_elsewhere.is_empty() && import.first_said_of_this_grab("import-elsewhere") {
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Left {} file(s) of '{}' in the download: their names or numbers give another entry than the series it was grabbed for",
                left_elsewhere.len(),
                grab.torrent_name
            ),
            &format!("series_id={} left={:?}", grab.series_id, left_elsewhere),
        )
        .await;
    }
}

async fn own_numbering(
    import: Import<'_>,
    names: &Names<'_>,
    videos: &[(usize, &DownloadFile)],
    named_elsewhere: &[Option<FileOwner>],
    pack_numbering: Numbering,
) -> Option<Numbering> {
    let Import { state, grab, .. } = import;
    let own_numbering = match series::get_by_id(&state.db, grab.series_id).await {
        Ok(Some(row)) => {
            let own_names: Vec<String> = videos
                .iter()
                .filter(|(file_idx, _)| named_elsewhere[*file_idx].is_none())
                .map(|(_, f)| f.name.clone())
                .collect();
            let own_list: Vec<String> = names
                .whole_list
                .iter()
                .zip(named_elsewhere)
                .filter(|(_, elsewhere)| elsewhere.is_none())
                .map(|(name, _)| name.clone())
                .collect();
            let release = cour_tags::Release {
                title: &grab.torrent_name,
                files: &own_names,
                whole_list: &own_list,
                listed: names.listed,
                claimed: &grab.episode_numbers,
                posted: grabbed_torrents::posted(&state.db, grab.id).await,
                is_batch: grab.is_batch,
                left_over: own_names.len() < videos.len(),
            };
            cour_tags::numbering_for(&state.db, &row, None, &release).await
        }
        // The series gone or unreadable: said where the row is needed.
        _ => Some(Numbering::relative()),
    };
    // One file kept of a pack that counts on past the series' end counts on
    // too, whatever its own number could be read as.
    own_numbering.map(|tags| match pack_numbering.reading {
        Numbers::Absolute => Numbering {
            reading: pack_numbering.reading,
            ..tags
        },
        _ => tags,
    })
}
