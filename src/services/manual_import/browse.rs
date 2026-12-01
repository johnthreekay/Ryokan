//! The folder picker behind Library Import's Browse button: the
//! folders inside one folder, as Ryokan sees them.
//!
//! "Folder to scan" was a typed path only, and the usual mistake is a
//! path from the host typed into a Ryokan that runs in a container,
//! where it does not exist. Listing what the process can actually see
//! shows the mounts as they are named in here.
//!
//! This reads folder names and nothing else: no files are listed, and
//! nothing is opened. It is reached only by a signed-in user, who can
//! already point the import at any path and have it walked.

use std::path::{Component, Path, PathBuf};

/// The most folders one listing shows. A folder with more than this
/// is a library root with one folder per series, where the user wants
/// the folder itself and not one of its children.
pub const MAX_FOLDERS: usize = 500;

/// Kernel filesystems at the root that hold nothing to import.
const ROOT_SKIP: &[&str] = &["proc", "sys", "dev"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderEntry {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderListing {
    /// The folder being shown, absolute.
    pub path: String,
    /// The folder above it; `None` at the root.
    pub parent: Option<String>,
    /// Its sub-folders, sorted by name without regard to case.
    pub folders: Vec<FolderEntry>,
    /// More sub-folders exist than `MAX_FOLDERS`.
    pub truncated: bool,
    /// Something the user should know: the folder asked for does not
    /// exist and a folder above it is shown, or this one cannot be
    /// read. Empty otherwise.
    pub note: String,
}

/// `raw` as an absolute path with `.` and `..` worked out by name (no
/// symlink is followed, so a folder reached through a link keeps the
/// name the user knows it by). Anything that is not an absolute path
/// is the root.
fn clean(raw: &str) -> PathBuf {
    let raw = raw.trim();
    let path = Path::new(raw);
    if !path.is_absolute() {
        return PathBuf::from("/");
    }
    let mut out = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// The last part of `wanted`, lower-cased, when it is the only part
/// that does not exist: `/mnt/an` under an existing `/mnt`.
fn typed_prefix(wanted: &Path, shown: &Path) -> Option<String> {
    if wanted == shown || wanted.parent() != Some(shown) {
        return None;
    }
    wanted
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_lowercase)
        .filter(|n| !n.is_empty())
}

/// List the folders in `requested`, or in the nearest folder above it
/// that exists. Blocking: call it from `spawn_blocking`.
pub fn list_folders(requested: &str) -> FolderListing {
    let wanted = clean(requested);
    let mut shown = wanted.clone();
    while !shown.is_dir() {
        if !shown.pop() {
            shown = PathBuf::from("/");
            break;
        }
    }

    let mut note = String::new();
    if shown != wanted {
        note = format!(
            "{} is not a folder Ryokan can see. Showing {} instead.",
            wanted.display(),
            shown.display()
        );
    }

    let at_root = shown == Path::new("/");
    let mut folders: Vec<FolderEntry> = Vec::new();
    let mut truncated = false;
    match std::fs::read_dir(&shown) {
        Ok(entries) => {
            for entry in entries.flatten() {
                // A name that is not UTF-8 could not be sent back as a
                // path, so it is left out.
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name.starts_with('.') || (at_root && ROOT_SKIP.contains(&name.as_str())) {
                    continue;
                }
                // `metadata` follows a link: a link to a folder is a
                // folder to pick.
                let path = entry.path();
                if !std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                    continue;
                }
                let Some(path) = path.to_str().map(str::to_string) else {
                    continue;
                };
                folders.push(FolderEntry { name, path });
            }
            folders.sort_by(|a, b| {
                a.name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then_with(|| a.name.cmp(&b.name))
            });
            // A path being typed: everything but its last part exists,
            // and that part is the start of a name here. Show the
            // folders it could become, without the "not a folder" line,
            // which would nag at every keystroke. When nothing starts
            // with it, the whole folder is listed and the line stays.
            if let Some(partial) = typed_prefix(&wanted, &shown) {
                let matching: Vec<FolderEntry> = folders
                    .iter()
                    .filter(|f| f.name.to_lowercase().starts_with(&partial))
                    .cloned()
                    .collect();
                if !matching.is_empty() {
                    folders = matching;
                    note.clear();
                }
            }
            if folders.len() > MAX_FOLDERS {
                folders.truncate(MAX_FOLDERS);
                truncated = true;
            }
        }
        Err(err) => {
            note = format!("Ryokan cannot read {}: {}.", shown.display(), err);
        }
    }

    FolderListing {
        path: shown.to_string_lossy().into_owned(),
        parent: shown
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty()),
        folders,
        truncated,
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_cleaned_by_name_and_anything_relative_is_the_root() {
        assert_eq!(clean("/mnt/anime"), PathBuf::from("/mnt/anime"));
        assert_eq!(clean("  /mnt/anime/  "), PathBuf::from("/mnt/anime"));
        assert_eq!(clean("/mnt/./anime/../shows"), PathBuf::from("/mnt/shows"));
        // `..` never climbs above the root.
        assert_eq!(clean("/../../etc"), PathBuf::from("/etc"));
        for not_absolute in ["", "   ", "anime", "./anime", "../etc"] {
            assert_eq!(clean(not_absolute), PathBuf::from("/"), "{not_absolute:?}");
        }
    }

    #[test]
    fn folders_are_listed_sorted_without_files_or_hidden_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["zeta", "Alpha", "beta", ".hidden"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        std::fs::write(root.join("a-file.mkv"), b"x").unwrap();

        let listing = list_folders(root.to_str().unwrap());
        assert_eq!(listing.path, root.to_str().unwrap());
        assert_eq!(
            listing.parent.as_deref(),
            root.parent().and_then(|p| p.to_str())
        );
        let names: Vec<&str> = listing.folders.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "beta", "zeta"]);
        assert_eq!(
            listing.folders[0].path,
            root.join("Alpha").to_str().unwrap()
        );
        assert!(!listing.truncated);
        assert!(listing.note.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_folder_is_a_folder_and_a_link_to_a_file_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::write(root.join("file"), b"x").unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("linked")).unwrap();
        std::os::unix::fs::symlink(root.join("file"), root.join("linked-file")).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).unwrap();

        let listing = list_folders(root.to_str().unwrap());
        let names: Vec<&str> = listing.folders.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["linked", "real"]);
        // The link keeps its own name in the path that is handed back.
        assert_eq!(
            listing.folders[0].path,
            root.join("linked").to_str().unwrap()
        );
    }

    #[test]
    fn a_folder_that_is_not_there_shows_the_nearest_one_above_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("anime")).unwrap();
        let typed = root.join("anime/not/here");

        let listing = list_folders(typed.to_str().unwrap());
        assert_eq!(listing.path, root.join("anime").to_str().unwrap());
        assert!(listing.folders.is_empty());
        assert!(
            listing.note.contains("is not a folder Ryokan can see")
                && listing.note.contains(typed.to_str().unwrap()),
            "{}",
            listing.note
        );

        // A file is not a folder either: its folder is shown.
        std::fs::write(root.join("anime/ep.mkv"), b"x").unwrap();
        let listing = list_folders(root.join("anime/ep.mkv").to_str().unwrap());
        assert_eq!(listing.path, root.join("anime").to_str().unwrap());
        assert!(!listing.note.is_empty());
    }

    #[test]
    fn a_path_being_typed_narrows_the_list_to_what_it_could_become() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["Anime", "anime-old", "Shows"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let names = |typed: &str| {
            let listing = list_folders(root.join(typed).to_str().unwrap());
            assert_eq!(listing.path, root.to_str().unwrap(), "{typed}");
            (
                listing
                    .folders
                    .iter()
                    .map(|f| f.name.clone())
                    .collect::<Vec<_>>(),
                listing.note,
            )
        };
        // The start of two names, whatever its case: those two, and
        // no "not a folder" line while it can still become one.
        let (found, note) = names("an");
        assert_eq!(found, ["Anime", "anime-old"]);
        assert!(note.is_empty(), "{note}");
        let (found, _) = names("ANIME-");
        assert_eq!(found, ["anime-old"]);
        // The start of nothing: the whole folder, and the line.
        let (found, note) = names("zz");
        assert_eq!(found, ["Anime", "anime-old", "Shows"]);
        assert!(note.contains("is not a folder Ryokan can see"), "{note}");
        // More than the last part missing is not a name being typed.
        let (found, note) = names("an/deeper");
        assert_eq!(found.len(), 3);
        assert!(!note.is_empty());
    }

    #[test]
    fn nothing_typed_starts_at_the_root_which_has_no_parent() {
        let listing = list_folders("");
        assert_eq!(listing.path, "/");
        assert_eq!(listing.parent, None);
        assert!(listing.note.is_empty());
        // The kernel's own trees are not offered.
        assert!(
            listing
                .folders
                .iter()
                .all(|f| !ROOT_SKIP.contains(&f.name.as_str()))
        );
    }

    #[test]
    fn a_long_listing_is_cut_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..(MAX_FOLDERS + 3) {
            std::fs::create_dir(root.join(format!("series-{i:04}"))).unwrap();
        }
        let listing = list_folders(root.to_str().unwrap());
        assert_eq!(listing.folders.len(), MAX_FOLDERS);
        assert!(listing.truncated);
        assert_eq!(listing.folders[0].name, "series-0000");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_says_why() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads anything; the check only means something for an
        // ordinary user, which is what the tests and the container run as.
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let listing = list_folders(locked.to_str().unwrap());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(listing.path, locked.to_str().unwrap());
        assert!(listing.folders.is_empty());
        assert!(
            listing.note.starts_with("Ryokan cannot read "),
            "{}",
            listing.note
        );
    }
}
