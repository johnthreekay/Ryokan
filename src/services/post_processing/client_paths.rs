//! Where Ryokan sees what a download client reports.
//!
//! A client row's Download path is Ryokan's view of the client's
//! download folder, for when the two see it at different places (a
//! container with its own mount, a seedbox share). Blank means both
//! see the same paths and nothing is rewritten.
//!
//! The setting names Ryokan's side only. The client's side used to be
//! taken to be each item's own save path, so the item's whole save
//! path was replaced by the folder: a torrent saved in a subfolder of
//! the download folder (a qBittorrent category with its own save path,
//! Deluge's move-completed per label, a torrent the user moved) was
//! looked for in the folder's top level, never found, and failed as a
//! stalled import a day later. For SABnzbd, whose save path is the
//! job's own folder, every job mapped onto the whole complete folder,
//! which the import then walked.
//!
//! [`resolve`] works out the client's side per item: the save path is
//! the folder or somewhere below it, and the candidate under which the
//! item's content is really there on Ryokan's side is the one taken.

use std::path::{Path, PathBuf};

/// How one item's client-side paths turn into Ryokan's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClientPathMap {
    /// The client's own path for the folder `local` names. No trailing
    /// slash; empty when that folder is the client's `/`.
    remote_root: String,
    /// The client row's Download path. Empty: nothing is rewritten.
    local: String,
}

impl ClientPathMap {
    fn same_paths() -> Self {
        Self {
            remote_root: String::new(),
            local: String::new(),
        }
    }

    /// `path` as Ryokan sees it. A path that is not inside the
    /// client's download folder comes back as it is: a quiet rewrite
    /// would hide a wrong setting behind a later "file not found".
    pub(crate) fn apply(&self, path: &str) -> String {
        if self.local.is_empty() {
            return path.to_string();
        }
        match path.strip_prefix(&self.remote_root) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                format!("{}{}", self.local, rest)
            }
            _ => path.to_string(),
        }
    }
}

/// The map for one item: `save_path` and `content_path` as its client
/// reports them, `download_path` from the client's row.
///
/// `usenet` says the save path is the job's own folder (SABnzbd), which
/// is never the download folder itself.
pub(crate) async fn resolve(
    save_path: &str,
    content_path: &str,
    download_path: &str,
    usenet: bool,
) -> ClientPathMap {
    if download_path.trim().is_empty() {
        return ClientPathMap::same_paths();
    }
    let (save_path, content_path, download_path) = (
        save_path.to_string(),
        content_path.to_string(),
        download_path.to_string(),
    );
    tokio::task::spawn_blocking(move || {
        choose(&save_path, &content_path, &download_path, usenet, |p| {
            p.exists()
        })
    })
    .await
    .unwrap_or_else(|_| ClientPathMap::same_paths())
}

/// [`resolve`] with the filesystem passed in.
///
/// The save path's components are tried as "this many of the last ones
/// lie below the download folder", most first: `/downloads/anime` under
/// a Download path of `/mnt/dl` is looked for as
/// `/mnt/dl/downloads/anime`, then `/mnt/dl/anime`, then `/mnt/dl`. The
/// first under which the item's content exists wins. When none does
/// (the folder is not mounted yet), the answer is the old reading, the
/// save path being the folder itself, so the import's "cannot see its
/// files" line names the same path it always did; for a usenet job it
/// is the job's folder directly inside the download folder, which does
/// not exist either, so nothing is walked.
fn choose(
    save_path: &str,
    content_path: &str,
    download_path: &str,
    usenet: bool,
    exists: impl Fn(&Path) -> bool,
) -> ClientPathMap {
    let local = download_path.trim().trim_end_matches('/');
    let save = save_path.trim_end_matches('/');
    if local.is_empty() || save.is_empty() {
        return ClientPathMap::same_paths();
    }
    // What to look for under each candidate: the item's content, as a
    // path below its save path (`/Show - 01.mkv`, `/Pack`). Empty when
    // the client reports none, or reports the save path itself.
    let below_save = content_path
        .trim_end_matches('/')
        .strip_prefix(save)
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or("");
    let parts: Vec<&str> = save.split('/').filter(|part| !part.is_empty()).collect();
    let lead = if save.starts_with('/') { "/" } else { "" };
    let root_keeping = |kept: usize| {
        let head = parts[..parts.len() - kept].join("/");
        if head.is_empty() {
            String::new()
        } else {
            format!("{lead}{head}")
        }
    };
    let fewest = if usenet { parts.len().min(1) } else { 0 };
    for kept in (fewest..=parts.len()).rev() {
        if kept == 0 && below_save.is_empty() {
            // The download folder itself, with nothing to look for in
            // it: no evidence either way, so it is only the fallback.
            break;
        }
        let mut candidate = PathBuf::from(local);
        candidate.extend(&parts[parts.len() - kept..]);
        let candidate = PathBuf::from(format!("{}{below_save}", candidate.display()));
        if exists(&candidate) {
            return ClientPathMap {
                remote_root: root_keeping(kept),
                local: local.to_string(),
            };
        }
    }
    ClientPathMap {
        remote_root: root_keeping(fewest),
        local: local.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A map chosen as if exactly `present` existed on Ryokan's side.
    fn map(
        save: &str,
        content: &str,
        local: &str,
        usenet: bool,
        present: &[&str],
    ) -> ClientPathMap {
        choose(save, content, local, usenet, |p| {
            present.iter().any(|path| Path::new(path) == p)
        })
    }

    #[test]
    fn a_blank_download_path_rewrites_nothing() {
        let m = map("/downloads", "/downloads/x.mkv", "", false, &[]);
        assert_eq!(m.apply("/downloads/x.mkv"), "/downloads/x.mkv");
        let m = map("/downloads", "/downloads/x.mkv", "   ", false, &[]);
        assert_eq!(m.apply("/downloads/x.mkv"), "/downloads/x.mkv");
    }

    #[test]
    fn a_torrent_in_the_download_folder_maps_as_it_always_did() {
        let m = map(
            "/downloads",
            "/downloads/x.mkv",
            "/mnt/dl/",
            false,
            &["/mnt/dl/x.mkv"],
        );
        assert_eq!(m.apply("/downloads/x.mkv"), "/mnt/dl/x.mkv");
        assert_eq!(m.apply("/downloads"), "/mnt/dl");
    }

    #[test]
    fn a_torrent_in_a_subfolder_keeps_the_subfolder() {
        // qBittorrent with a category save path: the torrent's own save
        // path is below the folder the Download path stands for.
        let m = map(
            "/downloads/anime",
            "/downloads/anime/x.mkv",
            "/mnt/dl",
            false,
            &["/mnt/dl/anime/x.mkv"],
        );
        assert_eq!(m.apply("/downloads/anime/x.mkv"), "/mnt/dl/anime/x.mkv");
        assert_eq!(m.apply("/downloads/anime"), "/mnt/dl/anime");
    }

    #[test]
    fn the_deepest_place_the_content_is_found_wins() {
        // A stale copy at the top level does not pull the torrent out
        // of its subfolder.
        let m = map(
            "/data/torrents/anime",
            "/data/torrents/anime/Pack",
            "/mnt/t",
            false,
            &["/mnt/t/Pack", "/mnt/t/anime/Pack"],
        );
        assert_eq!(m.apply("/data/torrents/anime/Pack"), "/mnt/t/anime/Pack");
    }

    #[test]
    fn the_whole_client_path_can_lie_below_the_folder() {
        // The Download path is a mount of the client's `/`.
        let m = map(
            "/downloads/anime",
            "/downloads/anime/x.mkv",
            "/mnt/box",
            false,
            &["/mnt/box/downloads/anime/x.mkv"],
        );
        assert_eq!(
            m.apply("/downloads/anime/x.mkv"),
            "/mnt/box/downloads/anime/x.mkv"
        );
    }

    #[test]
    fn nothing_visible_yet_reads_the_save_path_as_the_folder() {
        let m = map(
            "/downloads/anime",
            "/downloads/anime/x.mkv",
            "/mnt/dl",
            false,
            &[],
        );
        assert_eq!(m.apply("/downloads/anime/x.mkv"), "/mnt/dl/x.mkv");
    }

    #[test]
    fn a_usenet_job_maps_to_its_own_folder_never_to_the_whole_folder() {
        let job = "/data/complete/anime/Show.S01E01";
        let m = map(
            job,
            job,
            "/mnt/complete",
            true,
            &["/mnt/complete/anime/Show.S01E01"],
        );
        assert_eq!(m.apply(job), "/mnt/complete/anime/Show.S01E01");
        // Not there (yet): still a job folder, which the import finds
        // missing and waits on, never `/mnt/complete` itself.
        let m = map(job, job, "/mnt/complete", true, &[]);
        assert_eq!(m.apply(job), "/mnt/complete/Show.S01E01");
    }

    #[test]
    fn a_path_outside_the_download_folder_is_left_alone() {
        let m = map(
            "/downloads/anime",
            "/downloads/anime/x.mkv",
            "/mnt/dl",
            false,
            &["/mnt/dl/anime/x.mkv"],
        );
        assert_eq!(m.apply("/elsewhere/x.mkv"), "/elsewhere/x.mkv");
        // A sibling folder that only shares the prefix's letters.
        assert_eq!(m.apply("/downloads2/x.mkv"), "/downloads2/x.mkv");
    }

    #[test]
    fn no_content_path_goes_by_the_save_folder() {
        let m = map("/downloads/anime", "", "/mnt/dl", false, &["/mnt/dl/anime"]);
        assert_eq!(m.apply("/downloads/anime"), "/mnt/dl/anime");
        let m = map("/downloads", "", "/mnt/dl", false, &[]);
        assert_eq!(m.apply("/downloads"), "/mnt/dl");
    }
}
