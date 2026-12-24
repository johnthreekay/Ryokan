//! Narrowing a pack to the files of the series it was grabbed for (the
//! second film of a trilogy, one season of a franchise pack), on every
//! path that adds such a grab.
//!
//! It needs the pack's file list, which the client may not have at the
//! grab: qBittorrent answers an add before it has fetched the `.torrent`
//! link, and a magnet's list comes from peers. The grab then does not
//! wait for it, and does not settle for the whole pack either, whose
//! other films would be imported as this series'. It is recorded as
//! owing the narrowing (`grabbed_torrents.narrowing_owed`), a task
//! narrows it once the list is in, and [`settle_owed`] takes over what
//! that task did not get to (a restart, a list that took minutes). Until
//! then qBittorrent holds the torrent stopped at its file list, and no
//! import takes it on any client.
//!
//! A trilogy is one torrent for three grabs. The client still has the first
//! film wanted when the second is grabbed, so the second grab records which
//! files are its own (`grabbed_torrents.own_files`), and its import leaves
//! the others alone.
//!
//! A grab from an indexer whose torrents come whole
//! (`indexers.whole_torrents`) skips no file in the client. Which files are
//! its own is recorded the same way.

use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::grabbed_torrents::{self, AheadGrab};
use crate::models::log::LogCategory;
use crate::models::{indexers, metadata_cache, series};
use crate::services::anilist::AnimeDetail;
use crate::services::download_client::{
    self, AddOutcome, DownloadClient, DownloadFile, SelectiveOutcome,
};
use crate::services::{auto_search, logger, post_processing};

/// How long the task started at the grab waits for the file list.
const LIST_WAIT: Duration = Duration::from_secs(180);

/// What became of a grab's narrowing when its release was added.
#[derive(Debug, PartialEq, Eq)]
pub enum Narrowing {
    /// The grab takes the release as it is.
    NotAsked,
    /// Only these files (the client's indices) are downloaded.
    Kept(Vec<usize>),
    /// The files don't tell the series' own apart: all are downloaded.
    WholePack,
    /// The client had no file list yet.
    Owed,
}

/// A release its client has taken.
#[derive(Debug)]
pub struct Added {
    /// The client's id for it, which goes on the grab's row.
    pub hash: String,
    pub narrowing: Narrowing,
    /// Whether the client had it already. A narrowing add does not say.
    pub outcome: AddOutcome,
    /// The files kept, when the client already had others wanted.
    own_files: Option<Vec<usize>>,
}

/// Whether a grab narrows its release to this series' files. Only for a
/// torrent client: SABnzbd takes an NZB whole, and a filtered add returns
/// no id, so the grab's row would never match its job.
pub fn narrows_to_series(
    client: &dyn DownloadClient,
    info_hash: &str,
    detail: &AnimeDetail,
) -> bool {
    client.protocol() == "torrent"
        && !info_hash.is_empty()
        && auto_search::has_selective_discriminator(detail)
}

/// The metadata RSS, autobrr and the upgrade search narrow a release with,
/// or `None` when it is taken as it is. Only a pack is narrowed, or any
/// release for one film of several: a trilogy's title often does not say
/// it is one (`[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]`).
///
/// The cached copy only: these paths ask no provider.
pub async fn detail_to_narrow_by(
    db: &SqlitePool,
    client: &dyn DownloadClient,
    info_hash: &str,
    series_id: i64,
    is_batch: bool,
) -> Option<AnimeDetail> {
    let detail = cached_detail(db, series_id).await?;
    let one_film_of_several = detail.effective_episode_count() == 1
        && auto_search::extract_part_number(&detail).is_some();
    ((is_batch || one_film_of_several) && narrows_to_series(client, info_hash, &detail))
        .then_some(detail)
}

/// The series whose files alone a grab is for.
#[derive(Clone, Copy)]
pub struct NarrowTo<'a> {
    pub detail: &'a AnimeDetail,
    /// Every file is downloaded and the import reads the series' own.
    pub comes_whole: bool,
}

/// Send a release to its client, narrowed to the files of `narrow_to`
/// when the grab asks for that ([`narrows_to_series`]). `Err` is the
/// client's refusal.
///
/// The caller records the grab, then calls [`Added::recorded`].
pub async fn add(
    db: &SqlitePool,
    client: &dyn DownloadClient,
    ahead: &AheadGrab,
    url: &str,
    info_hash: &str,
    title: &str,
    narrow_to: Option<NarrowTo<'_>>,
) -> Result<Added, String> {
    if let Some(NarrowTo {
        detail,
        comes_whole,
    }) = narrow_to
    {
        // On the row before the client is asked: a request cut off or a
        // process stopped during the wait still owes it.
        if let Some(id) = ahead.id() {
            let _ = grabbed_torrents::set_narrowing_owed(db, id, true).await;
        }
        if comes_whole {
            return add_and_owe(db, client, url, info_hash).await;
        }
        // What an earlier grab left wanted, read before this one's files
        // join it. Asked of the client alone: a torrent outlives its grab's
        // row (an upgrade that kept it seeding, its series removed). One the
        // client doesn't know is an error or an empty list.
        let before = client.get_files(info_hash).await.unwrap_or_default();
        let mut pick = |files: &[String]| auto_search::pick_wanted_file_indices(files, detail);
        let narrowing = match client
            .add_torrent_with_file_filter(url, info_hash, &mut pick)
            .await
        {
            Ok(SelectiveOutcome::Filtered(kept)) => Narrowing::Kept(kept),
            Ok(SelectiveOutcome::FullDownload) => Narrowing::WholePack,
            Ok(SelectiveOutcome::AwaitingFiles) => Narrowing::Owed,
            Err(e) if download_client::is_link_error(&e) => return Err(e),
            Err(e) => {
                logger::warn(
                    db,
                    LogCategory::Grab,
                    &format!("Could not narrow '{title}' to the series' files yet"),
                    &e,
                )
                .await;
                // The client may have taken it before the error. Adding
                // again says so, and is the grab's second try if not.
                return add_and_owe(db, client, url, info_hash).await;
            }
        };
        let own_files = match &narrowing {
            Narrowing::Kept(kept) => own_among_others(&before, kept),
            _ => None,
        };
        return Ok(Added {
            hash: info_hash.to_string(),
            narrowing,
            outcome: AddOutcome::Added,
            own_files,
        });
    }
    let (outcome, hash) = client.add_torrent_returning_id(url, info_hash).await?;
    Ok(Added {
        hash,
        narrowing: Narrowing::NotAsked,
        outcome,
        own_files: None,
    })
}

/// Add a release as it is. Which of its files are the series' own is settled
/// once they are listed.
async fn add_and_owe(
    db: &SqlitePool,
    client: &dyn DownloadClient,
    url: &str,
    info_hash: &str,
) -> Result<Added, String> {
    let (outcome, hash) = client.add_torrent_returning_id(url, info_hash).await?;
    // Under its real hash it can be a grab's download already, whose files
    // are not this one's to choose.
    let taken = !hash.eq_ignore_ascii_case(info_hash)
        && grabbed_torrents::pending_series_for_hash(db, &hash)
            .await
            .is_some();
    Ok(Added {
        hash,
        narrowing: if taken {
            Narrowing::NotAsked
        } else {
            Narrowing::Owed
        },
        outcome,
        own_files: None,
    })
}

fn is_video(file: &DownloadFile) -> bool {
    auto_search::is_media_filename(&file.name)
}

/// A skipped video means the download was narrowed before (by an earlier
/// grab, or by hand in the client). Other files and samples don't, since
/// qBittorrent skips the names it is set to exclude by itself.
fn narrowed_before(files: &[DownloadFile]) -> bool {
    files
        .iter()
        .any(|f| !f.wanted && is_video(f) && !post_processing::is_sample_file(&f.name))
}

/// `kept`, when the client had this narrowed download's other videos
/// wanted already: those are an earlier grab's.
fn own_among_others(before: &[DownloadFile], kept: &[usize]) -> Option<Vec<usize>> {
    let others = before
        .iter()
        .enumerate()
        .any(|(i, file)| file.wanted && is_video(file) && !kept.contains(&i));
    (narrowed_before(before) && others).then(|| kept.to_vec())
}

impl Added {
    /// The files kept, when the pack was narrowed.
    pub fn kept(&self) -> Option<&[usize]> {
        match &self.narrowing {
            Narrowing::Kept(ids) => Some(ids),
            _ => None,
        }
    }

    /// Whether the whole release is downloaded, so its other files may
    /// belong to other series of the library (`auto_expand`).
    pub fn is_whole(&self) -> bool {
        matches!(self.narrowing, Narrowing::NotAsked | Narrowing::WholePack)
    }

    /// For the grab's log line.
    pub fn log_suffix(&self) -> String {
        match &self.narrowing {
            Narrowing::NotAsked => String::new(),
            Narrowing::Kept(ids) => format!(", selective={}", ids.len()),
            Narrowing::WholePack => ", selective=full".to_string(),
            Narrowing::Owed => ", selective=waiting for the file list".to_string(),
        }
    }

    /// Call once the grab is recorded: its row says which files are its own
    /// and whether the narrowing is still owed, and if so a task waits for
    /// the file list. `grab_id` is `None` for a grab with no row (a series
    /// outside the library), which only that task narrows. `narrow_to` is
    /// what [`add`] was given.
    pub async fn recorded(
        &self,
        db: &SqlitePool,
        client: &Arc<dyn DownloadClient>,
        grab_id: Option<i64>,
        title: &str,
        narrow_to: Option<NarrowTo<'_>>,
    ) {
        let owed = self.narrowing == Narrowing::Owed;
        if let Some(id) = grab_id {
            if self.own_files.is_some() {
                let _ = grabbed_torrents::set_own_files(db, id, self.own_files.as_deref()).await;
            }
            let _ = if self.kept().is_some() {
                grabbed_torrents::set_narrowed(db, id).await
            } else {
                grabbed_torrents::set_narrowing_owed(db, id, owed).await
            };
        }
        let (true, Some(narrow_to)) = (owed, narrow_to) else {
            return;
        };
        let comes_whole = narrow_to.comes_whole;
        let db = db.clone();
        let client = client.clone();
        let hash = self.hash.clone();
        let title = title.to_string();
        let detail = narrow_to.detail.clone();
        tokio::spawn(async move {
            match download_client::wait_for_files(&*client, &hash, LIST_WAIT).await {
                Ok(files) => {
                    let listed = Listed {
                        grab_id,
                        hash: &hash,
                        title: &title,
                        files: &files,
                        detail: Some(&detail),
                        comes_whole,
                    };
                    finish(&db, &*client, listed).await;
                }
                Err(e) if grab_id.is_none() => {
                    logger::warn(
                        &db,
                        LogCategory::Grab,
                        &format!(
                            "'{title}' has no file list yet, so it was not narrowed to one series"
                        ),
                        &format!("Check it in the download client: it may be stopped there. {e}"),
                    )
                    .await;
                }
                // `settle_owed` goes on asking.
                Err(_) => {}
            }
        });
    }
}

/// Narrow the pending grabs that still owe it and whose client has their
/// file list by now. Every post-processing pass starts with it.
pub async fn settle_owed(state: &AppState) {
    let Ok(owed) = grabbed_torrents::list_narrowing_owed(&state.db).await else {
        return;
    };
    for grab in owed {
        let Some(client) = state
            .resolve_grab_client(grab.download_client_id, &grab.hash)
            .await
        else {
            continue;
        };
        let Ok(files) = client.get_files(&grab.hash).await else {
            continue;
        };
        if files.is_empty() {
            continue;
        }
        let detail = cached_detail(&state.db, grab.series_id).await;
        let listed = Listed {
            grab_id: Some(grab.id),
            hash: &grab.hash,
            title: &grab.torrent_name,
            files: &files,
            detail: detail.as_ref(),
            comes_whole: indexers::sends_whole_torrents(&state.db, grab.indexer_id).await,
        };
        finish(&state.db, &*client, listed).await;
    }
}

pub(crate) async fn cached_detail(db: &SqlitePool, series_id: i64) -> Option<AnimeDetail> {
    if let Ok(Some(cached)) = metadata_cache::get_by_series_id(db, series_id).await {
        return Some(cached.detail);
    }
    let row = series::get_by_id(db, series_id).await.ok().flatten()?;
    let cached = metadata_cache::get_by_provider_id(db, row.anilist_id).await;
    cached.ok().flatten().map(|cached| cached.detail)
}

/// A download still to be narrowed, once its client lists it.
struct Listed<'a> {
    grab_id: Option<i64>,
    hash: &'a str,
    title: &'a str,
    files: &'a [DownloadFile],
    detail: Option<&'a AnimeDetail>,
    comes_whole: bool,
}

/// Narrow a listed download, start it and clear its row. On an error the
/// row keeps owing it.
async fn finish(db: &SqlitePool, client: &dyn DownloadClient, listed: Listed<'_>) {
    let Listed {
        grab_id,
        hash,
        title,
        files,
        comes_whole,
        ..
    } = listed;
    // The task and the pass can both get here.
    if let Some(id) = grab_id
        && !grabbed_torrents::is_narrowing_owed(db, id).await
    {
        return;
    }
    let narrowed = match own_files_of(&listed) {
        Ok(kept) => narrow_and_start(client, &listed, kept.as_deref())
            .await
            .map(|()| kept),
        Err(e) => Err(e),
    };
    match narrowed {
        Ok(kept) => {
            if let Some(id) = grab_id {
                let own = match kept.as_deref() {
                    Some(kept) if comes_whole => Some(kept.to_vec()),
                    Some(kept) => own_among_others(files, kept),
                    None => None,
                };
                if own.is_some() {
                    let _ = grabbed_torrents::set_own_files(db, id, own.as_deref()).await;
                }
                let _ = if kept.is_some() && !comes_whole {
                    grabbed_torrents::set_narrowed(db, id).await
                } else {
                    grabbed_torrents::set_narrowing_owed(db, id, false).await
                };
            }
            if let Some(kept) = kept {
                let names: Vec<&str> = kept.iter().map(|&i| files[i].name.as_str()).collect();
                let (kept, all) = (kept.len(), files.len());
                let what = if comes_whole {
                    format!("{kept} of the {all} files of '{title}' will be imported")
                } else {
                    format!("Narrowed '{title}' to {kept} of its {all} files")
                };
                logger::info(db, LogCategory::Grab, &what, &names.join(", ")).await;
            }
        }
        Err(e) => {
            if logger::first_in_window(&format!("narrowing-owed:{hash}"), Duration::from_secs(3600))
            {
                logger::warn(
                    db,
                    LogCategory::Grab,
                    &format!("Could not narrow '{title}' to the series' files yet"),
                    &format!("{e}. Tried again every minute."),
                )
                .await;
            }
        }
    }
}

/// The series' own files, `None` when all of them are.
fn own_files_of(listed: &Listed<'_>) -> Result<Option<Vec<usize>>, String> {
    let files = listed.files;
    match listed.detail {
        Some(detail) => {
            let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
            Ok(auto_search::pick_wanted_file_indices(&names, detail)
                .filter(|ids| ids.len() < files.len()))
        }
        // One video is the series' own whatever the series is called.
        None if files.iter().filter(|f| is_video(f)).count() <= 1 => Ok(None),
        None => Err("the series' metadata is not cached".to_string()),
    }
}

/// Skip every file but the ones kept, then start the download.
async fn narrow_and_start(
    client: &dyn DownloadClient,
    listed: &Listed<'_>,
    kept: Option<&[usize]>,
) -> Result<(), String> {
    let (hash, files) = (listed.hash, listed.files);
    if let Some(kept) = kept {
        // Only add to a download that was narrowed before, or that its
        // tracker wants whole.
        let adds = listed.comes_whole || narrowed_before(files);
        let ids: Vec<usize> = if adds {
            kept.iter().copied().filter(|&i| !files[i].wanted).collect()
        } else {
            (0..files.len()).filter(|i| !kept.contains(i)).collect()
        };
        if !ids.is_empty() {
            client.set_file_wanted(hash, &ids, adds).await?;
        }
    }
    client.resume(hash).await
}

#[cfg(test)]
mod tests;
