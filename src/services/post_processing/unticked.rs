//! The files the client was told not to download. The grab took their
//! episodes' rows over before anyone said so, and a search skips an episode
//! that reads as downloading.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{is_sample_file, is_video_file, resolve_episode, route_offset_for};
use crate::models::grabbed_torrents::GrabbedTorrent;
use crate::models::{episode_tags, series};
use crate::services::download_client::DownloadFile;
use crate::services::numbering::Numbering;
use crate::services::{cour_tags, media};

/// Undo what the grab wrote for the episodes only an unticked file of it
/// holds, for its own series and each routed sibling. Only rows still
/// `grabbed` change, so for a pass that has filed what it could.
///
/// `may_be_ours` is whether a file no route takes could be the grab's own
/// series'. `ticked` are the episodes, by series, of the files the client
/// did download.
pub(super) async fn undo_rows(
    db: &sqlx::SqlitePool,
    grab: &GrabbedTorrent,
    files: &[DownloadFile],
    routes: &HashMap<usize, (i64, i32)>,
    may_be_ours: impl Fn(usize) -> bool,
    own_numbering: Numbering,
    ticked: &HashSet<(i64, i32)>,
) {
    let mut unticked: BTreeMap<i64, Vec<(usize, &str)>> = BTreeMap::new();
    for (idx, file) in files.iter().enumerate() {
        if file.wanted || !is_video_file(&file.name) || is_sample_file(&file.name) {
            continue;
        }
        let series_id = match routes.get(&idx) {
            Some((series_id, _)) => *series_id,
            None if may_be_ours(idx) => grab.series_id,
            None => continue,
        };
        unticked
            .entry(series_id)
            .or_default()
            .push((idx, &file.name));
    }
    for (series_id, files) in unticked {
        let Ok(Some(row)) = series::get_by_id(db, series_id).await else {
            continue;
        };
        let anchors = crate::services::grab_commit::series_anchors(&row);
        let numbering = if series_id == grab.series_id {
            own_numbering
        } else {
            row.numbering()
        };
        let mut episodes: Vec<i32> = files
            .into_iter()
            .filter_map(|(idx, name)| {
                let span = media::parse_file_path_for(name, &anchors)
                    .filter(|span| !(span.special && media::is_tv_format(&row.format)))
                    .filter(|span| !cour_tags::is_another_seasons(&numbering, name, span))?;
                let offset = route_offset_for(routes.get(&idx).copied(), grab.series_id, numbering);
                resolve_episode(span, offset, numbering, &[], row.episodes.unwrap_or(0)).ok()
            })
            .flat_map(|slot| slot.episodes())
            .filter(|episode| !ticked.contains(&(series_id, *episode)))
            .collect();
        episodes.sort_unstable();
        episodes.dedup();
        if !episodes.is_empty() {
            let _ = episode_tags::clear_grab_rows_for_removal(
                db,
                series_id,
                &grab.torrent_name,
                Some(&episodes),
            )
            .await;
        }
    }
}
