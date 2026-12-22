//! Recursive media walk for the manual-import wizard: every library file
//! under an arbitrary folder, with its size and root-relative path.
//!
//! Hidden entries are skipped and symlinks not followed unless asked for
//! (*arr libraries often link media-side files to download-side originals,
//! and following both imports the same bytes twice). Ryokan's media root
//! and recycle bin are always excluded, whichever mount or followed link
//! leads to them, so a walk over a folder holding them doesn't re-import
//! tracked files. A release's sample clip is left
//! out too: it reads as the episode it was cut from. So are macOS's `._`
//! files, which carry a video's whole name, and a video whose own name is
//! not valid UTF-8, since nothing that reads the library could read it.
//!
//! IO and permission errors are counted per entry and skipped. Only a
//! root that doesn't exist or isn't a directory fails the walk.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

/// `Anime/<Show>/<Season>/<file>` is depth 3; 8 allows extra grouping
/// levels without letting a mounted `/` walk the whole disk.
pub const DEFAULT_MAX_DEPTH: usize = 8;

/// Most files per preview: far past any real collection, and it bounds the
/// in-memory session when the root holds a huge unrelated tree.
pub const MAX_FILES: usize = 50_000;

/// Most left-out names kept for the log.
const MAX_NAMED: usize = 50;

/// Directory names that are never media, whatever the hidden toggle says
/// (some aren't dot-prefixed): NAS sidecars, OS trash, Ryokan's copy
/// staging name.
const JUNK_DIRS: &[&str] = &[
    ".thumbnails",
    ".AppleDouble",
    "@eaDir",
    "lost+found",
    "#recycle",
    "$RECYCLE.BIN",
    "System Volume Information",
    ".ryokan-tmp",
];

#[derive(Clone, Debug)]
pub struct WalkOptions {
    pub root: PathBuf,
    /// Follow symlinked files and directories (off by default, see the
    /// module docs).
    pub follow_symlinks: bool,
    pub max_depth: usize,
    /// Descend into dot-prefixed directories and include dot-prefixed
    /// files. Off by default.
    pub include_hidden: bool,
    /// Subtrees to skip (the media root and recycle bin), each known by
    /// its paths and by its folder ([`Excluded`]).
    pub excludes: Vec<PathBuf>,
}

impl WalkOptions {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            follow_symlinks: false,
            max_depth: DEFAULT_MAX_DEPTH,
            include_hidden: false,
            excludes: Vec::new(),
        }
    }
}

/// What the walk saw, for the preview's summary line and for the
/// "why isn't my file listed" question.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalkStats {
    /// Video files returned.
    pub files: usize,
    /// Directories entered (the root counts).
    pub dirs: usize,
    pub skipped_hidden: usize,
    pub skipped_junk: usize,
    /// Entries under an excluded subtree (Ryokan's media root or bin).
    pub skipped_excluded: usize,
    /// Symlinks skipped because `follow_symlinks` is off.
    pub skipped_symlinks: usize,
    /// Sample clips (`post_processing::is_sample_file`).
    pub skipped_samples: usize,
    /// Videos whose own name is not valid UTF-8 ([`WalkOutput::not_utf8`]).
    pub skipped_not_utf8: usize,
    /// Regular files with a non-video extension.
    pub skipped_non_video: usize,
    /// Per-entry IO / permission errors.
    pub errors: usize,
    /// The walk stopped at [`MAX_FILES`].
    pub truncated: bool,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawFile {
    /// Absolute path (root-canonical when the root canonicalized).
    pub path: PathBuf,
    /// Path relative to the walk root; what the preview shows and
    /// what the parser reads parent-folder hints from.
    pub rel_path: PathBuf,
    pub size_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct WalkOutput {
    /// The root as walked (canonicalized when possible).
    pub root: PathBuf,
    pub files: Vec<RawFile>,
    pub stats: WalkStats,
    /// The first [`MAX_NAMED`] videos left out for a name that is not valid
    /// UTF-8, relative to the root, so the log can say which to rename.
    pub not_utf8: Vec<PathBuf>,
}

/// True for the files Ryokan imports: post-processing's video extensions,
/// plus `.strm` stubs, which the library scan counts as the episode's file.
pub fn is_library_file(name: &str) -> bool {
    crate::services::post_processing::is_video_file(name)
        || crate::services::media::is_stream_stub(name)
}

fn is_hidden_name(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

/// The Finder metadata macOS writes beside each file on a share or an exFAT
/// disk: `._Show - 01.mkv`, a few KB under the video's name and extension.
/// Not what "include hidden files" asks for.
fn is_apple_double(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"._")
}

fn is_junk_dir(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| JUNK_DIRS.iter().any(|j| s.eq_ignore_ascii_case(j)))
}

/// Device and inode: the same for a folder through every mount of it.
type FolderId = (u64, u64);

/// `None` where the filesystem gives its folders no number.
#[cfg(unix)]
fn folder_id(meta: &std::fs::Metadata) -> Option<FolderId> {
    use std::os::unix::fs::MetadataExt;
    (meta.is_dir() && meta.ino() != 0).then(|| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn folder_id(_meta: &std::fs::Metadata) -> Option<FolderId> {
    None
}

/// A subtree the walk leaves out. In Docker one folder is often mounted
/// twice (`/media` for the library, and `/data` over the whole disk so that
/// hardlinks work), and `/data/media` is then no path of `/media`.
struct Excluded {
    /// As configured, and canonicalized when that differs.
    paths: Vec<PathBuf>,
    id: Option<FolderId>,
    /// Held open so that a network or FUSE mount can't give its inode number
    /// to another folder during the walk.
    _open: Option<std::fs::File>,
}

impl Excluded {
    fn new(path: &Path) -> Self {
        let mut paths = vec![path.to_path_buf()];
        if let Ok(real) = std::fs::canonicalize(path)
            && real != path
        {
            paths.push(real);
        }
        let open = std::fs::File::open(path).ok();
        let meta = open.as_ref().and_then(|f| f.metadata().ok());
        Self {
            paths,
            id: meta.as_ref().and_then(folder_id),
            _open: open,
        }
    }

    fn is_folder(&self, meta: &std::fs::Metadata) -> bool {
        self.id.is_some() && folder_id(meta) == self.id
    }

    /// Whether `path`, canonical, is the folder or lies in it.
    fn holds(&self, path: &Path) -> bool {
        self.paths.iter().any(|own| path.starts_with(own))
            || path
                .ancestors()
                .any(|dir| std::fs::metadata(dir).is_ok_and(|meta| self.is_folder(&meta)))
    }
}

/// Whether `dir` is `outer` or a folder in it, whichever mount or link
/// leads there.
pub fn is_inside(dir: &Path, outer: &Path) -> bool {
    let real = std::fs::canonicalize(dir);
    Excluded::new(outer).holds(real.as_deref().unwrap_or(dir))
}

/// Skip counters shared by `filter_entry` and the main loop (`Cell`: both
/// closures mutate through a shared borrow).
#[derive(Default)]
struct Skips {
    hidden: Cell<usize>,
    junk: Cell<usize>,
    excluded: Cell<usize>,
    symlinks: Cell<usize>,
}

/// Synchronous walk. Callers on the async runtime go through [`walk`].
pub fn walk_blocking(opts: &WalkOptions) -> Result<WalkOutput, String> {
    let root = &opts.root;
    let meta =
        std::fs::metadata(root).map_err(|e| format!("cannot read {}: {}", root.display(), e))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    // Canonicalize so exclude prefixes compare on the same footing and
    // a root given through a symlink still walks its real subtree.
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    let excludes: Vec<Excluded> = opts
        .excludes
        .iter()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| Excluded::new(p))
        .collect();
    // A root that is an excluded subtree walks nothing. The handler refuses
    // it first with a clearer message; this is the backstop.
    if excludes.iter().any(|ex| ex.holds(&root)) {
        return Err(format!(
            "{} is inside Ryokan's own media root or recycle bin",
            root.display()
        ));
    }

    let excluded = |e: &walkdir::DirEntry| {
        let by_path = |ex: &Excluded| ex.paths.iter().any(|own| e.path().starts_with(own));
        excludes.iter().any(by_path)
            || e.file_type().is_dir()
                && std::fs::metadata(e.path())
                    .is_ok_and(|meta| excludes.iter().any(|ex| ex.is_folder(&meta)))
    };

    // Below a followed link the paths carry the link's name, not where it
    // leads, so a folder or link is also compared by its real path. A file
    // that is no link is where its folder is.
    let linked_into_excluded = |e: &walkdir::DirEntry| {
        opts.follow_symlinks
            && (e.path_is_symlink() || e.file_type().is_dir())
            && std::fs::canonicalize(e.path())
                .is_ok_and(|real| excludes.iter().any(|ex| ex.holds(&real)))
    };

    let skips = Skips::default();
    let include_hidden = opts.include_hidden;
    let follow = opts.follow_symlinks;
    let walker = WalkDir::new(&root)
        .follow_links(follow)
        .max_depth(opts.max_depth)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name();
            if !include_hidden && is_hidden_name(name) {
                skips.hidden.set(skips.hidden.get() + 1);
                return false;
            }
            let is_dir = e.file_type().is_dir();
            if (is_dir && is_junk_dir(name)) || (!is_dir && is_apple_double(name)) {
                skips.junk.set(skips.junk.get() + 1);
                return false;
            }
            if !follow && e.path_is_symlink() {
                skips.symlinks.set(skips.symlinks.get() + 1);
                return false;
            }
            if excluded(e) || linked_into_excluded(e) {
                skips.excluded.set(skips.excluded.get() + 1);
                return false;
            }
            true
        });

    let mut stats = WalkStats::default();
    let mut files = Vec::new();
    let mut not_utf8 = Vec::new();
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                stats.errors += 1;
                continue;
            }
        };
        if entry.file_type().is_dir() {
            stats.dirs += 1;
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if !is_library_file(&name) {
            stats.skipped_non_video += 1;
            continue;
        }
        let rel_path = entry
            .path()
            .strip_prefix(&root)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| PathBuf::from(entry.file_name()));
        // An old text encoding. What can be read of such a name is a guess,
        // and the library would need another name for the file.
        if entry.file_name().to_str().is_none() {
            stats.skipped_not_utf8 += 1;
            if not_utf8.len() < MAX_NAMED {
                not_utf8.push(rel_path);
            }
            continue;
        }
        // Relative, so a folder of that name above the root says nothing.
        if crate::services::post_processing::is_sample_file(&rel_path.to_string_lossy()) {
            stats.skipped_samples += 1;
            continue;
        }
        if files.len() >= MAX_FILES {
            stats.truncated = true;
            break;
        }
        let size_bytes = match entry.metadata() {
            Ok(m) => m.len(),
            Err(_) => {
                stats.errors += 1;
                continue;
            }
        };
        stats.total_bytes += size_bytes;
        files.push(RawFile {
            path: entry.path().to_path_buf(),
            rel_path,
            size_bytes,
        });
    }
    stats.files = files.len();
    stats.skipped_hidden = skips.hidden.get();
    stats.skipped_junk = skips.junk.get();
    stats.skipped_excluded = skips.excluded.get();
    stats.skipped_symlinks = skips.symlinks.get();

    Ok(WalkOutput {
        root,
        files,
        stats,
        not_utf8,
    })
}

/// `spawn_blocking` wrapper: a deep tree on a network mount can stall
/// for seconds, which must not land on a Tokio worker.
pub async fn walk(opts: WalkOptions) -> Result<WalkOutput, String> {
    tokio::task::spawn_blocking(move || walk_blocking(&opts))
        .await
        .map_err(|e| format!("walk task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn touch(p: &Path) {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, b"x").unwrap();
    }

    fn rel_names(out: &WalkOutput) -> Vec<String> {
        let mut v: Vec<String> = out
            .files
            .iter()
            .map(|f| f.rel_path.to_string_lossy().replace('\\', "/"))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn lists_strm_stubs_beside_videos() {
        // A `.strm` is an episode file to the library scan, so it is listed.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join("Frieren/Sousou no Frieren - 05.mkv"));
        touch(&root.join("Frieren/Sousou no Frieren - 06.strm"));

        let out = walk_blocking(&WalkOptions::new(root)).unwrap();
        assert_eq!(
            rel_names(&out),
            vec![
                "Frieren/Sousou no Frieren - 05.mkv",
                "Frieren/Sousou no Frieren - 06.strm",
            ]
        );
        assert_eq!(out.stats.skipped_non_video, 0);
    }

    #[test]
    fn lists_video_files_relative_to_root_and_skips_other_extensions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join("Naruto/Season 01/Naruto - 01.mkv"));
        touch(&root.join("Naruto/Season 01/Naruto - 01.nfo"));
        touch(&root.join("Naruto/Season 01/Naruto - 02.mp4"));
        touch(&root.join("poster.jpg"));

        let out = walk_blocking(&WalkOptions::new(root)).unwrap();
        assert_eq!(
            rel_names(&out),
            vec![
                "Naruto/Season 01/Naruto - 01.mkv",
                "Naruto/Season 01/Naruto - 02.mp4",
            ]
        );
        assert_eq!(out.stats.files, 2);
        assert_eq!(out.stats.skipped_non_video, 2);
        assert_eq!(out.stats.total_bytes, 2);
        assert!(out.stats.dirs >= 3);
    }

    #[test]
    fn sample_clips_are_skipped_and_counted() {
        let tmp = tempfile::tempdir().unwrap();
        // The folder walked is the user's choice, whatever it is called.
        let root = &tmp.path().join("samples");
        let release = "KAGUYA-SAMA.LOVE.IS.WAR.S02E03.1080p.WEB.H264-SKYANiME";
        let name = "kaguya-sama.love.is.war.s02e03.1080p.web.h264-skyanime";
        touch(&root.join(format!("{release}/{name}.mkv")));
        touch(&root.join(format!("{release}/Sample/{name}.sample.mkv")));
        touch(&root.join(format!("{release}/{name}-sample.mkv")));
        touch(&root.join("Show/Samples/Show - 01.mkv"));
        touch(&root.join("Show/A Sample of Things - 03.mkv"));

        let out = walk_blocking(&WalkOptions::new(root)).unwrap();
        assert_eq!(
            rel_names(&out),
            vec![
                format!("{release}/{name}.mkv"),
                "Show/A Sample of Things - 03.mkv".to_string(),
            ]
        );
        assert_eq!(out.stats.skipped_samples, 3);
        assert_eq!(out.stats.total_bytes, 2);
    }

    #[test]
    fn hidden_entries_skipped_unless_opted_in() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join(".hidden/Show - 01.mkv"));
        touch(&root.join("Show/.Show - 02.mkv"));
        touch(&root.join("Show/Show - 03.mkv"));

        let out = walk_blocking(&WalkOptions::new(root)).unwrap();
        assert_eq!(rel_names(&out), vec!["Show/Show - 03.mkv"]);
        assert_eq!(out.stats.skipped_hidden, 2);

        let mut opts = WalkOptions::new(root);
        opts.include_hidden = true;
        let out = walk_blocking(&opts).unwrap();
        assert_eq!(out.stats.files, 3);
        assert_eq!(out.stats.skipped_hidden, 0);
    }

    /// A share a Mac wrote to, scanned with hidden files included: each
    /// video has a `._` twin that reads as the same episode.
    #[test]
    fn apple_double_files_are_never_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let name = "[Group] Jujutsu Kaisen 2nd Season - 01 [BD 1080p].mkv";
        touch(&root.join(format!(".library/Jujutsu Kaisen S2/{name}")));
        touch(&root.join(format!(".library/Jujutsu Kaisen S2/._{name}")));
        touch(&root.join(".library/._Jujutsu Kaisen S2"));

        let mut opts = WalkOptions::new(root);
        opts.include_hidden = true;
        let out = walk_blocking(&opts).unwrap();
        assert_eq!(
            rel_names(&out),
            vec![format!(".library/Jujutsu Kaisen S2/{name}")]
        );
        assert_eq!(out.stats.skipped_junk, 2);
        assert_eq!(out.stats.skipped_hidden, 0);
    }

    /// A name from a Shift-JIS archive. Filed under what can be read of it,
    /// the video would have no extension.
    #[cfg(unix)]
    #[test]
    fn a_video_whose_name_is_not_utf8_is_left_out_and_named() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old =
            std::ffi::OsStr::from_bytes(b"[Group] Mob Psycho 100 - 05 \x83\x82\x83\x75 [BD].mkv");
        let folder = std::ffi::OsStr::from_bytes(b"\x83\x82\x83\x75");
        touch(&root.join("Mob Psycho 100").join(old));
        touch(&root.join("Mob Psycho 100/[Group] Mob Psycho 100 - 06 [BD].mkv"));
        // Only the folder's name is old: the video's own is kept.
        touch(
            &root
                .join(folder)
                .join("[Group] Mob Psycho 100 - 07 [BD].mkv"),
        );

        let out = walk_blocking(&WalkOptions::new(root)).unwrap();
        let names: Vec<_> = out
            .files
            .iter()
            .map(|f| f.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "[Group] Mob Psycho 100 - 06 [BD].mkv",
                "[Group] Mob Psycho 100 - 07 [BD].mkv",
            ]
        );
        assert_eq!(out.stats.skipped_not_utf8, 1);
        assert_eq!(out.not_utf8, vec![Path::new("Mob Psycho 100").join(old)]);
    }

    #[test]
    fn junk_dirs_are_always_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join("@eaDir/Show - 01.mkv"));
        touch(&root.join("lost+found/Show - 01.mkv"));
        touch(&root.join("Show/Show - 01.mkv"));

        let mut opts = WalkOptions::new(root);
        opts.include_hidden = true;
        let out = walk_blocking(&opts).unwrap();
        assert_eq!(rel_names(&out), vec!["Show/Show - 01.mkv"]);
        assert_eq!(out.stats.skipped_junk, 2);
    }

    #[test]
    fn excluded_subtree_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join("ryokan/Tracked/Season 01/Tracked - 01.mkv"));
        touch(&root.join("Other/Other - 01.mkv"));

        let mut opts = WalkOptions::new(root);
        opts.excludes = vec![root.join("ryokan")];
        let out = walk_blocking(&opts).unwrap();
        assert_eq!(rel_names(&out), vec!["Other/Other - 01.mkv"]);
        assert_eq!(out.stats.skipped_excluded, 1);
    }

    /// Every link that can lead into the media root or the bin: to it, to a
    /// folder in it, to a folder above it, and to one file in it. A link
    /// to anywhere else is followed as before.
    #[cfg(unix)]
    #[test]
    fn a_followed_link_does_not_lead_into_an_excluded_subtree() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("downloads");
        let srv = tmp.path().join("srv");
        let media = srv.join("anime");
        let bin = srv.join("bin");
        touch(&media.join("Show/Season 01/Show - S01E01.mkv"));
        touch(&bin.join("2026-01-01/Show/Season 01/Show - S01E02.mkv"));
        touch(&srv.join("other/Other - 01.mkv"));
        touch(&root.join("Show/Show - 03.mkv"));
        symlink(&media, root.join("library")).unwrap();
        symlink(media.join("Show"), root.join("one show")).unwrap();
        symlink(&bin, root.join("deleted")).unwrap();
        symlink(&srv, root.join("srv")).unwrap();
        symlink(
            media.join("Show/Season 01/Show - S01E01.mkv"),
            root.join("Show/Show - 01.mkv"),
        )
        .unwrap();

        let mut opts = WalkOptions::new(&root);
        opts.excludes = vec![media, bin];
        opts.follow_symlinks = true;
        let out = walk_blocking(&opts).unwrap();
        assert_eq!(
            rel_names(&out),
            vec!["Show/Show - 03.mkv", "srv/other/Other - 01.mkv"]
        );
        // The four links, and the root and the bin again under `srv`.
        assert_eq!(out.stats.skipped_excluded, 6);
        assert_eq!(out.stats.errors, 0);
    }

    #[test]
    fn root_inside_exclude_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        touch(&root.join("Show/Show - 01.mkv"));
        let mut opts = WalkOptions::new(root.join("Show"));
        opts.excludes = vec![root.clone()];
        let err = walk_blocking(&opts).unwrap_err();
        assert!(err.contains("inside Ryokan's own media root"), "{err}");
    }

    /// The library mounted at `/media` and once more inside `/data`. The
    /// test runs itself again in a mount namespace that has both, and passes
    /// without checking where the machine gives it none.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_mount_of_an_excluded_folder_is_skipped() {
        const NAME: &str =
            "services::manual_import::walk::tests::a_second_mount_of_an_excluded_folder_is_skipped";
        const INSIDE: &str = "RYOKAN_TEST_SECOND_MOUNT";
        if let Some(root) = std::env::var_os(INSIDE) {
            let root = Path::new(&root);
            let (media, bin, data) = (root.join("media"), root.join("bin"), root.join("data"));
            let mut opts = WalkOptions::new(&data);
            opts.excludes = vec![media.clone(), bin];
            let out = walk_blocking(&opts).unwrap();
            assert_eq!(rel_names(&out), vec!["torrents/Other - 01.mkv"]);
            assert_eq!(out.stats.skipped_excluded, 2);

            // The scanned folder is the library, or a show in it.
            for inside in ["media/anime", "media/anime/Show"] {
                let inside = data.join(inside);
                assert!(is_inside(&inside, &media), "{inside:?}");
                opts.root = inside;
                let err = walk_blocking(&opts).unwrap_err();
                assert!(err.contains("inside Ryokan's own media root"), "{err}");
            }
            for outside in ["", "media", "torrents"] {
                assert!(!is_inside(&data.join(outside), &media), "{outside:?}");
            }
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join("data/media/anime/Show/Season 01/Show - S01E01.mkv"));
        touch(&root.join("data/recycle/2026-01-01/Show/Show - S01E02.mkv"));
        touch(&root.join("data/torrents/Other - 01.mkv"));
        fs::create_dir_all(root.join("media")).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        let script = "mount --bind \"$1/data/media/anime\" \"$1/media\" || exit 77; \
                      mount --bind \"$1/data/recycle\" \"$1/bin\" || exit 77; \
                      exec \"$2\" --exact \"$3\"";
        let Ok(out) = std::process::Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount"])
            .args(["sh", "-c", script, "sh"])
            .arg(root)
            .arg(std::env::current_exe().unwrap())
            .arg(NAME)
            .env(INSIDE, root)
            .output()
        else {
            return;
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        // libtest exits 101 for a failed test. Anything else is no namespace.
        assert_ne!(out.status.code(), Some(101), "{stdout}");
        if out.status.success() {
            assert!(stdout.contains("1 passed"), "{stdout}");
        } else {
            eprintln!("skipped: {}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[test]
    fn missing_root_and_file_root_are_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope");
        assert!(walk_blocking(&WalkOptions::new(&missing)).is_err());
        let file = tmp.path().join("file.mkv");
        touch(&file);
        let err = walk_blocking(&WalkOptions::new(&file)).unwrap_err();
        assert!(err.contains("not a directory"), "{err}");
    }

    #[test]
    fn max_depth_is_honored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join("a/b/c/deep - 01.mkv"));
        touch(&root.join("shallow - 01.mkv"));
        let mut opts = WalkOptions::new(root);
        opts.max_depth = 2;
        let out = walk_blocking(&opts).unwrap();
        assert_eq!(rel_names(&out), vec!["shallow - 01.mkv"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_follow_toggle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = &tmp.path().join("root");
        touch(&root.join("real/Show - 01.mkv"));
        // A linked directory and a linked file, both pointing at a
        // sibling of the walk root so they are only reachable through
        // the links.
        let outside = tmp.path().join("outside");
        touch(&outside.join("Linked - 01.mkv"));
        std::os::unix::fs::symlink(&outside, root.join("linkdir")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("Linked - 01.mkv"),
            root.join("real/linkfile - 02.mkv"),
        )
        .unwrap();

        let out = walk_blocking(&WalkOptions::new(root)).unwrap();
        assert_eq!(rel_names(&out), vec!["real/Show - 01.mkv"]);
        assert_eq!(out.stats.skipped_symlinks, 2);

        let mut opts = WalkOptions::new(root);
        opts.follow_symlinks = true;
        let out = walk_blocking(&opts).unwrap();
        assert_eq!(
            rel_names(&out),
            vec![
                "linkdir/Linked - 01.mkv",
                "real/Show - 01.mkv",
                "real/linkfile - 02.mkv",
            ]
        );
        assert_eq!(out.stats.skipped_symlinks, 0);
    }
}
