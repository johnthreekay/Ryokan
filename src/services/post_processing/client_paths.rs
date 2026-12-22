//! Where Ryokan sees what a download client reports.
//!
//! A client row's Download path is Ryokan's view of the client's
//! download folder, for when the two see it at different places (a
//! container with its own mount, a seedbox share). Blank means both
//! see the same paths and nothing is rewritten.
//!
//! The setting names Ryokan's side only. [`resolve`] works out the
//! client's side per item: the save path is the folder or somewhere below
//! it (a qBittorrent category, a Deluge label's move-completed folder), and
//! the candidate under which the item's content exists on Ryokan's side is
//! taken. A SABnzbd save path is the job's own folder, never the whole
//! download folder.

use std::path::{Path, PathBuf};

/// How one item's client-side paths turn into Ryokan's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClientPathMap {
    /// The client's own path for the folder `local` names. No trailing
    /// slash; empty when that folder is the client's `/`.
    remote_root: String,
    /// The client row's Download path. Empty: nothing is rewritten.
    local: String,
    /// Nothing of the item was found below the Download path, and its save
    /// path is only taken for the folder itself.
    guessed: bool,
}

impl ClientPathMap {
    fn same_paths() -> Self {
        Self {
            remote_root: String::new(),
            local: String::new(),
            guessed: false,
        }
    }

    /// Blocking. The map for one folder of the client's, by whether Ryokan
    /// sees that folder. For a delete: [`resolve`] goes by where the item
    /// is, and an item an import moved away could settle on one of the same
    /// name further up, which is another download's.
    pub(crate) fn of_folder(folder: &str, download_path: &str) -> Self {
        choose(folder, "", download_path, false, |p| p.exists())
    }

    pub(crate) fn guessed(&self) -> bool {
        self.guessed
    }

    /// Whether both take the same folder of the client's for the Download
    /// path. It is only ever one, so of two that differ one is wrong.
    pub(crate) fn same_root(&self, other: &Self) -> bool {
        self.remote_root == other.remote_root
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

/// Every place `path`, as its client reports it, can be for Ryokan: each
/// end of it below the client row's Download path, or `path` itself with
/// none set. For showing that nothing of the client's is somewhere, where
/// the first place that exists ([`resolve`]) proves nothing.
pub(crate) fn places(path: &str, download_path: &str) -> Vec<PathBuf> {
    let local = download_path.trim();
    if local.is_empty() {
        return vec![PathBuf::from(path)];
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    (0..parts.len())
        .map(|from| {
            let mut place = PathBuf::from(local);
            place.extend(&parts[from..]);
            place
        })
        .collect()
}

/// [`resolve`] with the filesystem passed in.
///
/// The save path's components are tried as "this many of the last ones
/// lie below the download folder", most first: `/downloads/anime` under
/// a Download path of `/mnt/dl` is looked for as
/// `/mnt/dl/downloads/anime`, then `/mnt/dl/anime`, then `/mnt/dl`. The
/// first under which the item's content exists wins. When none does (not
/// mounted yet), the save path is read as the folder itself; for a usenet
/// job it is the job's folder directly inside the download folder, which
/// does not exist either, so nothing is walked.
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
                guessed: false,
            };
        }
    }
    let remote_root = root_keeping(fewest);
    ClientPathMap {
        // Both name the folder the same: nothing is rewritten, as with no
        // Download path set.
        guessed: remote_root != local,
        remote_root,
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
    fn places_are_every_end_of_the_path_below_the_download_folder() {
        assert_eq!(
            places("/downloads/anime/Pack/", "/mnt/dl/"),
            [
                "/mnt/dl/downloads/anime/Pack",
                "/mnt/dl/anime/Pack",
                "/mnt/dl/Pack"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            places("/downloads/Pack", " "),
            [PathBuf::from("/downloads/Pack")]
        );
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
    fn a_map_says_when_the_folder_is_only_a_guess() {
        // The save folder itself is there, or the item in it is.
        let m = map("/downloads/anime", "", "/mnt/dl", false, &["/mnt/dl/anime"]);
        assert!(!m.guessed());
        let m = map(
            "/downloads",
            "/downloads/x.mkv",
            "/mnt/dl",
            false,
            &["/mnt/dl/x.mkv"],
        );
        assert!(!m.guessed());
        // Neither: right only if `/downloads/temp` is the Download path.
        let temp = map("/downloads/temp", "", "/mnt/dl", false, &["/mnt/dl"]);
        assert!(temp.guessed());
        let done = map("/downloads/done", "", "/mnt/dl", false, &["/mnt/dl"]);
        assert!(!temp.same_root(&done));
        // No Download path, or the client's own path: nothing to guess.
        assert!(!map("/downloads", "", "", false, &[]).guessed());
        let own = map("/downloads", "", "/downloads/", false, &["/downloads"]);
        assert!(!own.guessed());
        assert_eq!(own.apply("/downloads/Pack"), "/downloads/Pack");
        // A folder below it that Ryokan does not see still is one.
        let temp = map("/downloads/temp", "", "/downloads", false, &["/downloads"]);
        assert!(temp.guessed());
    }

    #[test]
    fn no_content_path_goes_by_the_save_folder() {
        let m = map("/downloads/anime", "", "/mnt/dl", false, &["/mnt/dl/anime"]);
        assert_eq!(m.apply("/downloads/anime"), "/mnt/dl/anime");
        let m = map("/downloads", "", "/mnt/dl", false, &[]);
        assert_eq!(m.apply("/downloads"), "/mnt/dl");
    }
}
