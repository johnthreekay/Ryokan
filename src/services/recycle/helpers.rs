//! Filesystem primitives for the recycle bin. All synchronous: run them
//! inside `spawn_blocking`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::services::media::is_video_file;

/// Suffix of an in-flight cross-filesystem copy, so a partial file never
/// sits at the final name. The same suffix post-processing uses.
pub(super) const TMP_SUFFIX: &str = ".ryokan-tmp";

/// 8 hex chars. The caller retries on `AlreadyExists`.
pub(super) fn new_entry_id() -> String {
    hex::encode(rand::random::<[u8; 4]>())
}

/// Entry ids come back from the browser as path segments. Only the shape
/// [`new_entry_id`] mints is accepted, so a crafted id can't walk the tree.
pub fn is_valid_entry_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A regular file, or a symlink standing in for one. The library scan
/// follows links, so a linked video is an episode's file. The link counts
/// whether or not its target is there (a mount that is down).
pub(super) fn is_file_or_link(path: &Path, ty: fs::FileType) -> bool {
    ty.is_file() || (ty.is_symlink() && !path.is_dir())
}

/// Where `path` itself is: its folder resolved, its own name kept, so a
/// link is placed by where it sits and not by what it names.
pub(super) fn resolve_folder(path: &Path) -> io::Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => Ok(fs::canonicalize(dir)?.join(name)),
        _ => fs::canonicalize(path),
    }
}

/// Files that travel with an episode: files (or links to files) in the
/// same directory named `<stem>` followed by `.` or `-`
/// (`Show - S01E07.en.srt`, `-thumb.jpg`), never `Show - S01E070.mkv`.
///
/// A companion is a sidecar, never another episode file: under plain names
/// `Show - 06.5.mkv` and `Show - 06-E07.mkv` both start with `Show - 06`
/// and a separator. Videos and `.strm` stubs are left.
pub fn companions(main: &Path) -> Vec<PathBuf> {
    let Some(parent) = main.parent() else {
        return Vec::new();
    };
    let Some(stem) = main.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let Some(main_name) = main.file_name() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name() != main_name)
        .filter(|e| e.file_type().is_ok_and(|ty| is_file_or_link(&e.path(), ty)))
        .filter(|e| {
            let name = e.file_name();
            let Some(name) = name.to_str() else {
                return false;
            };
            match name.strip_prefix(stem) {
                Some(rest) => {
                    (rest.starts_with('.') || rest.starts_with('-'))
                        && !is_video_file(Path::new(name))
                }
                None => false,
            }
        })
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// How [`place`] put a file or folder at its destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Placed {
    /// Moved. The source is gone.
    Renamed,
    /// Copied and checked. The source is still whole, for [`remove_copied`].
    Copied,
}

/// The first half of a move: rename `src` to `dst`. On `CrossesDevices` (or
/// `force_copy`, for tests) copy through a `.ryokan-tmp` sibling and leave
/// `src` alone. An error leaves nothing at `dst`. A symlink moves as the
/// link: its target is never read, copied or removed.
pub(super) fn place(src: &Path, dst: &Path, force_copy: bool) -> io::Result<Placed> {
    if !force_copy {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(Placed::Renamed),
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {}
            Err(e) => return Err(e),
        }
    }
    let meta = fs::symlink_metadata(src)?;
    if meta.is_symlink() {
        copy_link(src, dst)?;
    } else if meta.is_dir() {
        copy_dir_via_tmp(src, dst)?;
        if let Err(e) = verify_tree_size(src, dst) {
            let _ = fs::remove_dir_all(dst);
            return Err(e);
        }
    } else {
        copy_file_via_tmp(src, dst)?;
    }
    Ok(Placed::Copied)
}

/// The second half: remove `src`, which `copy` holds in full, and go on past
/// what can't be removed (a folder another user made). `Ok(Some(..))` names
/// what stayed. `Err` means nothing went, so `src` is still whole. Only then
/// may the copy be dropped: after a partial removal it is the only one.
pub(super) fn remove_copied(src: &Path, copy: &Path) -> Result<Option<String>, String> {
    let mut removal = Removal::default();
    removal.remove(src, Some(copy));
    removal.outcome()
}

/// Delete `path` for good, with the same answer as [`remove_copied`].
/// `fs::remove_dir_all` stops at the first thing it can't remove, and what
/// it reaches before that depends on the order the folder is listed in.
pub(super) fn remove_for_good(path: &Path) -> Result<Option<String>, String> {
    let mut removal = Removal::default();
    removal.remove(path, None);
    removal.outcome()
}

/// A removal that goes on past what it can't remove.
#[derive(Default)]
pub(super) struct Removal {
    pub(super) removed: usize,
    left: usize,
    first_left: Option<String>,
}

impl Removal {
    /// What stayed: the first of it with the reason, and how much more.
    pub(super) fn what_stayed(&self) -> Option<String> {
        let first = self.first_left.as_ref()?;
        Some(match self.left {
            1 => first.clone(),
            n => format!("{first}, and {} more", n - 1),
        })
    }

    fn outcome(self) -> Result<Option<String>, String> {
        match self.what_stayed() {
            Some(left) if self.removed == 0 => Err(left),
            stayed => Ok(stayed),
        }
    }

    /// `true` when nothing is at `path` any more. With a `copy`, a file it
    /// doesn't hold in full stays.
    pub(super) fn remove(&mut self, path: &Path, copy: Option<&Path>) -> bool {
        match self.try_remove(path, copy) {
            Ok(gone) => {
                self.removed += usize::from(gone);
                gone
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.removed += 1;
                true
            }
            Err(e) => {
                self.left += 1;
                self.first_left
                    .get_or_insert_with(|| format!("{}: {e}", path.display()));
                false
            }
        }
    }

    /// `Ok(false)` for a folder that something inside keeps.
    fn try_remove(&mut self, path: &Path, copy: Option<&Path>) -> io::Result<bool> {
        let ty = fs::symlink_metadata(path)?.file_type();
        if ty.is_dir() {
            let entries = fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?;
            let mut emptied = true;
            for entry in entries {
                let name = entry.file_name();
                let copy = copy.map(|copy| copy.join(&name));
                emptied &= self.remove(&path.join(&name), copy.as_deref());
            }
            if emptied {
                fs::remove_dir(path)?;
            }
            return Ok(emptied);
        }
        // Another program can write into the folder while it is copied.
        if ty.is_file() && copy.is_some_and(|copy| verify_size(path, copy).is_err()) {
            return Err(io::Error::other("changed after it was copied"));
        }
        fs::remove_file(path)?;
        Ok(true)
    }
}

/// Move `src` to `dst`, for a restore. With `dst` complete the move is done,
/// even when a source on another mount can't all be removed.
pub(super) fn move_path(src: &Path, dst: &Path, force_copy: bool) -> io::Result<()> {
    if place(src, dst, force_copy)? == Placed::Copied {
        let _ = remove_copied(src, dst);
    }
    Ok(())
}

/// The same link at `dst`, its target text as it stands: a relative one
/// resolves again once the link is back in its folder.
#[cfg(unix)]
fn copy_link(src: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(src)?, dst)
}

#[cfg(not(unix))]
fn copy_link(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

fn tmp_name(dst: &Path) -> PathBuf {
    let mut tmp = dst.as_os_str().to_os_string();
    tmp.push(TMP_SUFFIX);
    PathBuf::from(tmp)
}

/// A cross-filesystem copy is trusted only when the destination is exactly
/// as long as the source (Sonarr's check). A short copy is an error.
pub(super) fn verify_size(src: &Path, dst: &Path) -> io::Result<()> {
    let expected = fs::metadata(src)?.len();
    let actual = fs::metadata(dst)?.len();
    if expected != actual {
        return Err(io::Error::other(format!(
            "size mismatch after copy: {} is {} bytes, {} is {} bytes",
            src.display(),
            expected,
            dst.display(),
            actual
        )));
    }
    Ok(())
}

/// [`verify_size`] for a tree: total bytes under both roots.
pub(super) fn verify_tree_size(src: &Path, dst: &Path) -> io::Result<()> {
    let expected = path_size(src);
    let actual = path_size(dst);
    if expected != actual {
        return Err(io::Error::other(format!(
            "size mismatch after folder copy: {} holds {} bytes, {} holds {} bytes",
            src.display(),
            expected,
            dst.display(),
            actual
        )));
    }
    Ok(())
}

fn copy_file_via_tmp(src: &Path, dst: &Path) -> io::Result<()> {
    let tmp = tmp_name(dst);
    if let Err(e) = fs::copy(src, &tmp).and_then(|_| verify_size(src, &tmp)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn copy_dir_via_tmp(src: &Path, dst: &Path) -> io::Result<()> {
    let tmp = tmp_name(dst);
    if let Err(e) = copy_dir_recursive(src, &tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), &to)?;
            verify_size(&entry.path(), &to)?;
        }
        // Symlinks are skipped on purpose: a link into the downloads dir
        // must not drag its target along. A rename keeps the link anyway.
    }
    Ok(())
}

/// Bytes under `path`. Unreadable entries count as zero.
pub(super) fn path_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ty) = entry.file_type() else {
                continue;
            };
            if ty.is_dir() {
                stack.push(entry.path());
            } else if ty.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// Remove a folder that holds nothing but empty folders. `false`, with
/// nothing touched, when there is a file or a link in it or it can't all be
/// read.
pub fn remove_empty_folders(root: &Path) -> bool {
    fn collect(dir: &Path, out: &mut Vec<PathBuf>) -> bool {
        out.push(dir.to_path_buf());
        fs::read_dir(dir).is_ok_and(|entries| {
            entries.into_iter().all(|entry| {
                entry.is_ok_and(|e| {
                    e.file_type().is_ok_and(|ty| ty.is_dir()) && collect(&e.path(), out)
                })
            })
        })
    }
    let is_folder = fs::symlink_metadata(root).is_ok_and(|m| m.is_dir());
    let mut folders = Vec::new();
    // `remove_dir` refuses one that something was put into meanwhile.
    is_folder
        && collect(root, &mut folders)
        && folders.iter().rev().all(|dir| fs::remove_dir(dir).is_ok())
}

/// Remove a directory if empty, ignoring every failure.
pub(super) fn remove_dir_if_empty(path: &Path) {
    let _ = fs::remove_dir(path);
}
