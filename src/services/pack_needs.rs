//! Which files of a pack Ryokan chose are needed.
//!
//! A person who picks a pack from a list gets all of it, and every entry in
//! it comes to the library (`auto_expand`). A pack that Ryokan chose brings
//! the series it was grabbed for, and the episodes that other series of the
//! library are missing. It adds no series. `auto_expand` records the files
//! that leaves on the grab's row (`grabbed_torrents.own_files`), which the
//! import goes by, and `grab_narrowing` has the client skip the others.
//!
//! What the names leave open is skipped only when the episodes the pack was
//! grabbed for are found in it: otherwise one of those files can be the very
//! episode that was wanted.

use std::collections::HashSet;

use sqlx::SqlitePool;

use crate::models::{config, episode_tags};
use crate::services::auto_search::{SiblingMatch, is_media_filename};
use crate::services::post_processing::single_entry;
use crate::services::release_title::SeriesAnchors;
use crate::services::{library_add, library_root, media};

/// The files of `sibling` that bring an episode its library series has no
/// file of and none on its way, with its specials and extra episodes beside
/// them. None when it is not in the library.
pub(crate) async fn of_sibling(
    db: &SqlitePool,
    sibling: &SiblingMatch,
    filenames: &[String],
    anchors: &SeriesAnchors,
) -> Vec<usize> {
    let row = library_add::find_by_ids(db, Some(sibling.anilist_id), sibling.mal_id).await;
    let Ok(Some(row)) = row else {
        return Vec::new();
    };
    let cfg = config::get_config(db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let count = row.episodes.filter(|n| *n > 0);
    let known_total = i64::from(count.unwrap_or(0));
    let held = library_root::held_files(db, &cfg, row.id, &row.folder_name, known_total).await;
    let mut has = held.files.present_episodes();
    has.extend(episode_tags::downloading_episodes(db, row.id).await);
    if single_entry::has_one_slot(&row) {
        return if has.contains(&1) {
            Vec::new()
        } else {
            sibling.file_indices.clone()
        };
    }
    let (mut missing, mut unnumbered) = (Vec::new(), Vec::new());
    for &index in &sibling.file_indices {
        let episodes = media::parse_file_path_for(&filenames[index], anchors)
            .filter(|span| !span.special)
            .map(|span| {
                (span.first - sibling.episode_offset)..=(span.last - sibling.episode_offset)
            })
            .filter(|episodes| {
                *episodes.start() > 0 && count.is_none_or(|count| *episodes.start() <= count)
            });
        match episodes {
            Some(mut episodes) => {
                if episodes.any(|n| !has.contains(&n)) {
                    missing.push(index);
                }
            }
            None => unnumbered.push(index),
        }
    }
    // How long the files are decides at the import whether they are its
    // episodes at all, by all of them together.
    if sibling.by_number && !missing.is_empty() {
        return sibling.file_indices.clone();
    }
    if !missing.is_empty() {
        missing.append(&mut unnumbered);
        missing.sort_unstable();
    }
    missing
}

/// The `candidates` that are extras of what is `skipped`: the nearest folder
/// around them with an episode in it holds skipped ones alone.
pub(crate) fn extras_beside(
    names: &[String],
    candidates: &[usize],
    episodes: &HashSet<usize>,
    skipped: &HashSet<usize>,
) -> Vec<usize> {
    let is_extra_of_skipped = |index: usize| {
        let mut folder = names[index].as_str();
        while let Some((outer, _)) = folder.rsplit_once(['/', '\\']) {
            folder = outer;
            let mut beside = episodes
                .iter()
                .filter(|&&i| {
                    names[i]
                        .strip_prefix(folder)
                        .is_some_and(|rest| rest.starts_with(['/', '\\']))
                })
                .peekable();
            if beside.peek().is_some() {
                return beside.all(|i| skipped.contains(i));
            }
        }
        false
    };
    candidates
        .iter()
        .copied()
        .filter(|i| is_media_filename(&names[*i]) && !episodes.contains(i))
        .filter(|&i| is_extra_of_skipped(i))
        .collect()
}

#[cfg(test)]
mod tests;
