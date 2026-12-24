use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;

// The file-name parser (`parse_episode_span` and friends) lives in
// `release_title::file_mode`; these re-exports keep its call sites.
pub use crate::services::release_title::file_mode::{
    EpisodeSpan, MAX_FILE_SPAN, ReleaseRevision, has_special_marker, is_special_release,
    is_special_release_for, names_a_commentary, parse_episode_number, parse_episode_span,
    parse_episode_span_for, parse_file_path, parse_file_path_for, parse_release_revision,
    parse_release_version, parse_special_span_for, path_names_extras, path_names_side_specials,
};
pub(crate) use crate::services::release_title::file_mode::{library_span, parse_library_name};

/// A string made safe as a folder name: unsafe characters replaced, leading
/// and trailing dots and whitespace trimmed.
pub fn sanitize_folder_name(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect::<String>()
        // Dots and whitespace in one pass: trimming them in turn leaves
        // " .. " as "..", the media root's parent.
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string()
}

/// Longest release title Ryokan accepts from an indexer, a feed or an
/// autobrr push; longer ones are dropped where they enter. Real titles
/// stay under 300 bytes.
pub(crate) const MAX_RELEASE_TITLE_BYTES: usize = 1024;

/// Whether a stored `series.folder_name` can be joined onto the media
/// root: one non-empty component that isn't `.` or `..`. A `.` folder is
/// the media root itself, whose scan claims every series' files and
/// whose removal would recycle the whole library. [`sanitize_folder_name`]
/// can't produce one, but an old row can hold one.
pub fn usable_folder_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && !name.chars().all(|c| c == '.') && !name.contains(['/', '\\', '\0'])
}

/// A file on disk holding one episode or several: `episode_number` is the
/// first, `episode_last` the last. A have-set walks
/// [`EpisodeFile::episodes`], so `S01E05-E06` counts for both.
#[derive(Debug, Clone, Serialize)]
pub struct EpisodeFile {
    pub filename: String,
    pub episode_number: i32,
    pub episode_last: i32,
    /// The season its `SxxEyy` tag names, else the one its folder names
    /// ([`folder_names_season`]).
    pub season_number: Option<i32>,
    pub quality: String,
    pub size_bytes: u64,
    pub size_display: String,
    /// Modification time as Unix seconds, when the scan stat'ed the file.
    /// The upgrade policy's RSS revision window reads it as the file's
    /// age.
    pub modified_secs: Option<i64>,
    /// The file is in a Specials or `Season 00` folder or numbered
    /// `S00Exx`, so its number is no episode of the series. Decided by place and season
    /// only, never a name marker: an OVA-format series' `OVA 01` files are
    /// its episodes. `scan_series_folder` drops these;
    /// `scan_series_folder_split` lists them.
    pub is_special: bool,
}

impl EpisodeFile {
    /// Every episode number the file holds, first to last.
    pub fn episodes(&self) -> std::ops::RangeInclusive<i32> {
        self.episode_number..=self.episode_last
    }

    /// True for a multi-episode file (`S01E05-E06`).
    pub fn is_multi_episode(&self) -> bool {
        self.episode_last > self.episode_number
    }

    /// True when `episode` is one of the episodes this file holds.
    pub fn holds(&self, episode: i32) -> bool {
        self.episodes().contains(&episode)
    }

    /// The file is marked as the commentary of its episode. Beside another
    /// file of the episode it is not the one that stands for it, and alone
    /// it is the episode as any other file is.
    pub fn is_commentary(&self) -> bool {
        names_a_commentary(self.filename.rsplit('/').next().unwrap_or(&self.filename))
    }

    /// The season the file's own name gives in an `SxxEyy` tag.
    pub fn tag_season(&self) -> Option<i32> {
        let base = self
            .filename
            .rsplit('/')
            .next()
            .unwrap_or(&self.filename)
            .to_lowercase();
        cached_reading(&base, read_file_name).and_then(|(span, ..)| span.season)
    }

    /// The file the scan of a series folder reads at `rel`, a path below
    /// it, from the names alone.
    pub fn at(rel: &str) -> Option<Self> {
        let (folders, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let dir = folders
            .split('/')
            .filter(|folder| !folder.is_empty())
            .fold(ScanDir::ROOT, |dir, folder| {
                dir.child(std::ffi::OsStr::new(folder))
            });
        parse_episode_file(std::ffi::OsStr::new(name), &dir, || None)
    }

    /// The file's span as parsed from its name.
    pub fn span(&self) -> EpisodeSpan {
        EpisodeSpan {
            season: self.season_number,
            first: self.episode_number,
            last: self.episode_last,
            special: self.is_special,
            marked_season: None,
        }
    }
}

/// The episode files in a series folder, specials left out. The walk runs
/// in `spawn_blocking`: a deep tree on a network mount must not stall a
/// runtime worker.
pub async fn scan_series_folder(media_root: &str, folder_name: &str) -> Vec<EpisodeFile> {
    if media_root.is_empty() || folder_name.is_empty() {
        return Vec::new();
    }

    let media_root = media_root.to_string();
    let folder_name = folder_name.to_string();
    tokio::task::spawn_blocking(move || scan_series_folder_blocking(&media_root, &folder_name))
        .await
        .unwrap_or_default()
}

/// Batch variant of `scan_series_folder`: one `spawn_blocking` hop for
/// many `(series_id, folder_name)` pairs, mapping each id to its files.
///
/// Names only: no file is stat'ed, so `size_bytes` is 0, `modified_secs`
/// `None` and `size_display` empty. Callers must not read size or date.
pub async fn scan_series_folders_batch(
    media_root: &str,
    folders: Vec<(i64, String)>,
) -> std::collections::HashMap<i64, Vec<EpisodeFile>> {
    if media_root.is_empty() || folders.is_empty() {
        return std::collections::HashMap::new();
    }
    let media_root = media_root.to_string();
    tokio::task::spawn_blocking(move || {
        folders
            .into_iter()
            .map(|(id, folder)| (id, scan_split(&media_root, &folder, false).0))
            .collect()
    })
    .await
    .unwrap_or_default()
}

fn scan_series_folder_blocking(media_root: &str, folder_name: &str) -> Vec<EpisodeFile> {
    scan_series_folder_split(media_root, folder_name).0
}

/// Every episode file in a series folder: `(episodes, specials)`. Specials
/// (`S00Exx`, anything under `Specials/`) are apart so no have-set counts
/// an OVA's `01` as episode 1.
pub fn scan_series_folder_split(
    media_root: &str,
    folder_name: &str,
) -> (Vec<EpisodeFile>, Vec<EpisodeFile>) {
    scan_split(media_root, folder_name, true)
}

/// [`scan_series_folder_split`], reading each video's size and mtime
/// only when `stat_files` is set.
fn scan_split(
    media_root: &str,
    folder_name: &str,
    stat_files: bool,
) -> (Vec<EpisodeFile>, Vec<EpisodeFile>) {
    let scan = scan_videos(media_root, folder_name, stat_files);
    (scan.episodes, scan.specials)
}

/// Every video in a series folder, for a reader that has to know what
/// else is there ([`scan_series_videos`]).
#[derive(Debug, Clone, Default)]
pub struct FolderScan {
    pub episodes: Vec<EpisodeFile>,
    pub specials: Vec<EpisodeFile>,
    /// The videos no page lists: the ones that are no episode by their
    /// name or place (`Show - OVA.mkv`, `Extras/`), numbered 0, and the
    /// ones in a container the library doesn't take (`S02E01.m2ts`).
    pub others: Vec<EpisodeFile>,
    /// Every folder was listed down to the last, or there is no folder.
    /// Without it there may be videos this scan does not know of.
    pub read_whole: bool,
}

impl FolderScan {
    /// The scan of a folder that is not there.
    fn nothing() -> Self {
        Self {
            read_whole: true,
            ..Self::default()
        }
    }
}

/// [`scan_series_folder`] with the specials and the videos it leaves out.
pub async fn scan_series_videos(media_root: &str, folder_name: &str) -> FolderScan {
    if media_root.is_empty() || folder_name.is_empty() {
        return FolderScan::nothing();
    }
    let media_root = media_root.to_string();
    let folder_name = folder_name.to_string();
    tokio::task::spawn_blocking(move || scan_videos(&media_root, &folder_name, true))
        .await
        .unwrap_or_default()
}

fn scan_videos(media_root: &str, folder_name: &str, stat_files: bool) -> FolderScan {
    if !usable_folder_name(folder_name) {
        return FolderScan::default();
    }
    let series_path = Path::new(media_root).join(folder_name);
    let meta = match std::fs::metadata(&series_path) {
        Ok(meta) if meta.is_dir() => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FolderScan::nothing(),
        _ => return FolderScan::default(),
    };

    let mut found = Found::default();
    scan_dir_recursive(
        &series_path,
        &meta,
        &ScanDir::ROOT,
        stat_files,
        &mut found,
        0,
        &mut HashSet::new(),
    );
    let (specials, mut episodes): (Vec<EpisodeFile>, Vec<EpisodeFile>) =
        found.files.into_iter().partition(|f| f.is_special);

    episodes.sort_by(|a, b| {
        a.season_number
            .unwrap_or(0)
            .cmp(&b.season_number.unwrap_or(0))
            .then(a.episode_number.cmp(&b.episode_number))
    });

    FolderScan {
        episodes,
        specials,
        others: found.others,
        read_whole: !found.missed,
    }
}

/// List top-level directories in the media root.
pub fn list_media_folders(media_root: &str) -> Vec<String> {
    if media_root.is_empty() {
        return Vec::new();
    }

    let root = Path::new(media_root);
    if !root.is_dir() {
        return Vec::new();
    }

    let mut folders = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            if entry.path().is_dir()
                && let Some(name) = entry.file_name().to_str()
            {
                folders.push(name.to_string());
            }
        }
    }
    folders.sort_by_key(|a| a.to_lowercase());
    folders
}

/// How far below a series folder the scan reads. Real layouts are one or
/// two levels deep (`Season 01/`, `Specials/`, a release folder inside).
const MAX_SCAN_DEPTH: usize = 6;

/// What identifies a real directory for the scan's "read once" rule:
/// device and inode, from the one stat the scan makes of each folder.
#[cfg(unix)]
type DirKey = (u64, u64);
#[cfg(not(unix))]
type DirKey = std::path::PathBuf;

#[cfg(unix)]
fn dir_key(_dir: &Path, meta: &std::fs::Metadata) -> Option<DirKey> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn dir_key(dir: &Path, _meta: &std::fs::Metadata) -> Option<DirKey> {
    dir.canonicalize().ok()
}

/// The folder a scan is reading, as its files see it: its path below the
/// series folder (`/`-joined, empty at the top), whether it is or sits in
/// an extras or specials folder, and the season a folder names
/// ([`folder_names_season`]), decided once per folder. `rel` is `None`
/// below a folder whose name is not UTF-8: its files go by their own names
/// and count as none of these.
struct ScanDir {
    rel: Option<String>,
    extras: bool,
    specials: bool,
    season: Option<i32>,
}

impl ScanDir {
    const ROOT: ScanDir = ScanDir {
        rel: Some(String::new()),
        extras: false,
        specials: false,
        season: None,
    };

    fn child(&self, name: &std::ffi::OsStr) -> ScanDir {
        match (self.rel.as_deref(), name.to_str()) {
            (Some(rel), Some(name)) => ScanDir {
                rel: Some(if rel.is_empty() {
                    name.to_string()
                } else {
                    format!("{rel}/{name}")
                }),
                // `path_names_extras` reads every segment but the last.
                extras: self.extras || path_names_extras(&format!("{name}/")),
                specials: self.specials || name.eq_ignore_ascii_case("specials"),
                // The Sonarr / Plex / Jellyfin layout: `Season 2/Show -
                // 05.mkv` is season 2's, `Season 00/` holds specials.
                season: folder_names_season(name).or(self.season),
            },
            _ => ScanDir {
                rel: None,
                extras: false,
                specials: false,
                season: None,
            },
        }
    }
}

/// What the scan has found so far.
#[derive(Default)]
struct Found {
    files: Vec<EpisodeFile>,
    others: Vec<EpisodeFile>,
    /// Something could not be read, or lies past [`MAX_SCAN_DEPTH`].
    missed: bool,
}

impl Found {
    /// The video `name` of the folder `at`. `stat` runs at most once.
    /// Finder metadata ([`is_apple_double`]) is no video.
    fn video(
        &mut self,
        name: &std::ffi::OsStr,
        at: &ScanDir,
        stat: impl Fn() -> Option<std::fs::Metadata>,
    ) {
        if is_apple_double(name) {
            return;
        }
        match parse_episode_file(name, at, &stat) {
            Some(ep) if is_library_file(Path::new(name)) => self.files.push(ep),
            Some(ep) => self.others.push(ep),
            None => {
                let span = EpisodeSpan::single(None, 0);
                let ep = episode_file(&name.to_string_lossy(), at, span, String::new(), stat());
                self.others.push(ep);
            }
        }
    }
}

/// The season a folder inside a series' folder names: a plain `Season 2`,
/// or one with more around it, as packs ship them (`K-ON! Season 2
/// (2010)`, `S02 - Startdust Crusaders`, `Overlord II`), read the way a
/// release title is. A part alone (`Part 2`) is no season, and a folder
/// of several (`S1-S3`) names none. Neither does `Season 0` beside a
/// show's name: fans call the 1998 Yu-Gi-Oh! that (`Yu-Gi-Oh! [Season 0]`),
/// and its episodes are no specials.
pub(crate) fn folder_names_season(name: &str) -> Option<i32> {
    crate::services::manual_import::parse::folder_season(name).or_else(|| {
        let parsed = crate::services::release_title::parse(name);
        parsed
            .season_hint()
            .filter(|_| !parsed.seasons.hint_only)
            .filter(|season| *season != 0 || !names_season_zero(name))
    })
}

/// `Season 0` in words, with nothing that calls it specials. `S00` and
/// `Season 00` are how files are numbered and mean them.
fn names_season_zero(name: &str) -> bool {
    static RE: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(r"\bseason[\s._-]*0\b").expect("RE compiles")
    });
    let name = name.to_lowercase();
    RE.is_match(&name) && !name.contains("special")
}

/// Symlinked folders are followed (a season linked in from another drive
/// is a real layout), but each real directory is read once and never past
/// [`MAX_SCAN_DEPTH`], so a link to a parent can't recurse until the stack
/// overflows.
///
/// `meta` is `dir`'s own stat, made by the caller. Below that each folder
/// is stat'ed once and, with `stat_files`, each video once; readdir's file
/// type tells folders from files without a stat.
fn scan_dir_recursive(
    dir: &Path,
    meta: &std::fs::Metadata,
    at: &ScanDir,
    stat_files: bool,
    found: &mut Found,
    depth: usize,
    visited: &mut HashSet<DirKey>,
) {
    if depth > MAX_SCAN_DEPTH {
        found.missed = true;
        return;
    }
    let Some(key) = dir_key(dir, meta) else {
        found.missed = true;
        return;
    };
    if !visited.insert(key) {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => {
            found.missed = true;
            return;
        }
    };

    for entry in entries {
        let Ok(entry) = entry else {
            found.missed = true;
            continue;
        };
        let name = entry.file_name();
        match entry.file_type() {
            Ok(t) if t.is_dir() => match entry.metadata() {
                Ok(sub) if depth < MAX_SCAN_DEPTH => {
                    let path = entry.path();
                    let child = at.child(&name);
                    scan_dir_recursive(&path, &sub, &child, stat_files, found, depth + 1, visited);
                }
                _ => found.missed = true,
            },
            // Anything else but a symlink is a file, stat'ed relative to
            // the open folder and only once its name reads as an episode.
            Ok(t) if !t.is_symlink() => {
                let stat = || {
                    if stat_files {
                        entry.metadata().ok()
                    } else {
                        None
                    }
                };
                if is_video_file(Path::new(&name)) {
                    found.video(&name, at, stat);
                }
            }
            // A symlink (or a type readdir could not tell) is followed:
            // the one stat says folder or file, and gives a video its
            // target's size.
            _ => {
                let path = entry.path();
                let target = std::fs::metadata(&path).ok();
                match target {
                    Some(sub) if sub.is_dir() => {
                        if depth < MAX_SCAN_DEPTH {
                            let child = at.child(&name);
                            scan_dir_recursive(
                                &path,
                                &sub,
                                &child,
                                stat_files,
                                found,
                                depth + 1,
                                visited,
                            );
                        } else {
                            found.missed = true;
                        }
                    }
                    target => {
                        if is_video_file(Path::new(&name)) {
                            found.video(&name, at, || target.clone().filter(|_| stat_files));
                        } else if target.is_none() {
                            // A link that leads nowhere may be a season on
                            // a mount that dropped.
                            found.missed = true;
                        }
                    }
                }
            }
        }
    }
}

/// The Finder metadata macOS writes beside each file on a share or an exFAT
/// disk: `._Show - 01.mkv`, a few KB under the video's name and extension.
pub(crate) fn is_apple_double(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"._")
}

/// A file the scan counts as an episode: a video, or a `.strm` stub
/// standing in for one.
pub(crate) fn is_library_file(path: &Path) -> bool {
    has_extension(
        path,
        &[
            "mkv", "mp4", "avi", "wmv", "flv", "webm", "m4v", "ts", "strm",
        ],
    )
}

/// A video in any container, the ones the library doesn't take included:
/// a disc image, a Blu-ray's `.m2ts`, an old `.ogm`. It is no episode on
/// the pages, but it is one to whoever put it there, so a delete has to
/// know of it.
pub fn is_video_file(path: &Path) -> bool {
    is_library_file(path)
        || has_extension(
            path,
            &[
                "3gp", "asf", "divx", "dv", "dvr-ms", "evo", "f4v", "img", "iso", "m2t", "m2ts",
                "m2v", "mk3d", "mov", "mpe", "mpeg", "mpg", "mts", "nrg", "ogm", "ogv", "qt", "rm",
                "rmvb", "tp", "trp", "vob", "wtv", "xvid",
            ],
        )
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| extensions.iter().any(|v| ext.eq_ignore_ascii_case(v)))
}

/// True for a `.strm` stub: a small text file holding a stream URL, which
/// Jellyfin, Emby and Kodi play in place of the video, left under the
/// episode's name when media moves off the server. The library counts it
/// as the episode's file. Ryokan never reads or probes one, and never
/// imports one from a download, where the URL would be the uploader's.
pub fn is_stream_stub(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
}

/// What a library scan reads off a file's lower-cased name (and nothing
/// else): its span, its quality label, and whether the series' names settle
/// the span ([`read_by_names`]).
type FileNameReading = Option<(EpisodeSpan, String, bool)>;

/// Scan readings by lower-cased file name, so library-wide pages don't
/// parse every file on every view. The name is the whole input of
/// [`read_file_name`], so the cache can't go stale; size and mtime never
/// come from here. Cleared whole past [`READING_CACHE_CAP`].
static READING_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, FileNameReading>>,
> = std::sync::LazyLock::new(Default::default);

/// About 200 bytes an entry, so at most some 13 MB.
const READING_CACHE_CAP: usize = 65_536;

fn read_file_name(lower: &str) -> FileNameReading {
    let (span, names_settle_it) = parse_library_name(lower)?;
    Some((span, parse_quality(lower), names_settle_it))
}

/// Whether the scan read one of two numbers off this file's name, which the
/// series' names tell apart (`One Piece 151 - 100 Million Man!`).
pub(crate) fn names_settle(file: &EpisodeFile) -> bool {
    cached_reading(&base_name(&file.filename), read_file_name).is_some_and(|(.., settle)| settle)
}

/// Reads those files' episodes again with the series' names.
pub(crate) fn read_by_names(
    files: &mut [EpisodeFile],
    anchors: &crate::services::release_title::SeriesAnchors,
) {
    for file in files.iter_mut().filter(|f| names_settle(f)) {
        if let Some(span) = library_span(&base_name(&file.filename), anchors) {
            file.episode_number = span.first;
            file.episode_last = span.last;
        }
    }
}

/// The scanned file's own name, lower-cased, as the scan read it.
fn base_name(filename: &str) -> String {
    filename
        .rsplit('/')
        .next()
        .unwrap_or(filename)
        .to_lowercase()
}

/// `read(lower)`, memoized in [`READING_CACHE`]. The parser runs outside
/// the lock. `read` is a seam for the tests; production passes
/// [`read_file_name`].
fn cached_reading(lower: &str, read: impl FnOnce(&str) -> FileNameReading) -> FileNameReading {
    if let Some(hit) = READING_CACHE.lock().unwrap().get(lower) {
        return hit.clone();
    }
    let reading = read(lower);
    let mut cache = READING_CACHE.lock().unwrap();
    if cache.len() >= READING_CACHE_CAP {
        cache.clear();
    }
    cache.insert(lower.to_string(), reading.clone());
    reading
}

/// What a scanned file's own name reads as, its folders aside.
pub(crate) fn file_name_span(filename: &str) -> Option<EpisodeSpan> {
    cached_reading(&base_name(filename), read_file_name).map(|(span, ..)| span)
}

/// One file of the folder `at`, named `name`. `stat` gives its metadata
/// (or `None`, for a names-only scan) and runs only for a file that
/// reads as an episode.
fn parse_episode_file(
    name: &std::ffi::OsStr,
    at: &ScanDir,
    stat: impl FnOnce() -> Option<std::fs::Metadata>,
) -> Option<EpisodeFile> {
    let basename = name.to_str()?;
    let lower = basename.to_lowercase();
    // `Show/Extras/Preview 01.mkv` (Plex layout) is no episode. A `\` in a
    // name splits it for `path_names_extras` too.
    if at.rel.is_some() && (at.extras || (basename.contains('\\') && path_names_extras(basename))) {
        return None;
    }

    let (span, quality, _) = cached_reading(&lower, read_file_name)?;
    Some(episode_file(basename, at, span, quality, stat()))
}

/// The file `basename` of the folder `at`, holding `span`.
fn episode_file(
    basename: &str,
    at: &ScanDir,
    span: EpisodeSpan,
    quality: String,
    metadata: Option<std::fs::Metadata>,
) -> EpisodeFile {
    let size_bytes = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
    // A `.strm` stub's size says nothing about the episode ("0 MiB" reads
    // like a broken file).
    let size_display = if is_stream_stub(basename) {
        "Stream link".to_string()
    } else {
        format_size(size_bytes)
    };
    let modified_secs = metadata
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);

    // Relative to the series folder; the delete handler rebuilds the path.
    let filename = match at.rel.as_deref() {
        Some(rel) if !rel.is_empty() => format!("{rel}/{basename}"),
        _ => basename.to_string(),
    };

    // A tag in the name wins over the folder's season.
    let season = span.season.or(at.season);
    let is_special = season == Some(0) || at.specials;
    EpisodeFile {
        filename,
        episode_number: span.first,
        episode_last: span.last,
        season_number: season,
        quality,
        size_bytes,
        size_display,
        modified_secs,
        is_special,
    }
}

/// True when a path inside a download or series folder has a `Specials`
/// directory segment (case-insensitive), such as a BD pack's or Ryokan's
/// own [`SPECIALS_FOLDER`]. The folder wins whatever the file is named.
///
/// [`SPECIALS_FOLDER`]: crate::services::post_processing::SPECIALS_FOLDER
pub fn path_names_specials(path: &Path) -> bool {
    path.parent().is_some_and(|parent| {
        parent.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("specials"))
        })
    })
}

/// Whether a special marker in a file name means "special" for this
/// series: only for a TV entry (`TV`, `TV_SHORT`). For an OVA, ONA,
/// special or movie entry the marker is part of its name and its files
/// are ordinary episodes.
pub fn is_tv_format(format: &str) -> bool {
    matches!(
        format.trim().to_ascii_uppercase().as_str(),
        "TV" | "TV_SHORT"
    )
}

/// Whether one release can be the whole of an AniList entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryShape {
    /// A movie (whatever its episode count says), or an entry AniList
    /// gives exactly one episode.
    Single,
    /// Numbered episodes: a multi-episode entry of any format, or one whose
    /// count is not known yet (an airing series).
    Episodic,
}

impl EntryShape {
    pub fn of(format: &str, episodes: Option<i32>) -> Self {
        if format.trim().eq_ignore_ascii_case("MOVIE") || episodes == Some(1) {
            EntryShape::Single
        } else {
            EntryShape::Episodic
        }
    }

    pub fn is_single(self) -> bool {
        self == EntryShape::Single
    }
}

/// Quality label (`BD-1080p`) read from a lower-cased file name. A
/// classified episode shows its tag's `quality_tag` instead.
fn parse_quality(lower: &str) -> String {
    // Source names match `ClassificationResult::label()`. Remux and BD-RAW
    // can't be told from a name; the classifier's tag covers those.
    let source = if lower.contains("bluray")
        || lower.contains("blu-ray")
        || lower.contains("bdrip")
        || lower.contains("[bd")
        || lower.contains("(bd")
    {
        "BD"
    } else if lower.contains("webrip") || lower.contains("web-rip") {
        "WEBRip"
    } else if lower.contains("webdl")
        || lower.contains("web-dl")
        || lower.contains("web dl")
        || lower.contains("web")
    {
        // WEB-DL and bare WEB share one label, as in the classifier.
        // WebRip, checked first, stays distinct.
        "WEB"
    } else if lower.contains("hdtv") {
        "HDTV"
    } else if lower.contains("dvdrip") || lower.contains("dvd") {
        "DVD"
    } else {
        ""
    };

    let res = if lower.contains("2160p") || lower.contains("4k") || lower.contains("uhd") {
        "2160p"
    } else if lower.contains("1080p") || lower.contains("1080") {
        "1080p"
    } else if lower.contains("720p") || lower.contains("720") {
        "720p"
    } else if lower.contains("480p") || lower.contains("480") {
        "480p"
    } else {
        ""
    };

    match (source, res) {
        ("", "") => String::new(),
        ("", r) => r.to_string(),
        (s, "") => s.to_string(),
        (s, r) => format!("{}-{}", s, r),
    }
}

pub(crate) fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let gb = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gb >= 1.0 {
        format!("{:.1} GiB", gb)
    } else if bytes >= 1024 * 1024 {
        let mb = bytes as f64 / (1024.0 * 1024.0);
        format!("{:.0} MiB", mb)
    } else {
        format!("{:.0} KiB", (bytes as f64 / 1024.0).max(1.0))
    }
}

#[cfg(all(test, unix))]
mod scan_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// A plain reference scan (canonicalize per folder, a full-path stat per
    /// entry, `strip_prefix` per file) the real scan must match exactly on
    /// every layout below.
    fn reference_scan(media_root: &str, folder: &str) -> (Vec<EpisodeFile>, Vec<EpisodeFile>) {
        fn walk(
            dir: &Path,
            root: &Path,
            files: &mut Vec<EpisodeFile>,
            depth: usize,
            seen: &mut HashSet<PathBuf>,
        ) {
            if depth > MAX_SCAN_DEPTH {
                return;
            }
            let Ok(real) = dir.canonicalize() else { return };
            if !seen.insert(real) {
                return;
            }
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, root, files, depth + 1, seen);
                } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(
                        e.to_lowercase().as_str(),
                        "mkv" | "mp4" | "avi" | "wmv" | "flv" | "webm" | "m4v" | "ts" | "strm"
                    )
                }) && let Some(ep) = file(&path, root)
                {
                    files.push(ep);
                }
            }
        }
        fn file(path: &Path, root: &Path) -> Option<EpisodeFile> {
            let basename = path.file_name()?.to_str()?.to_string();
            let lower = basename.to_lowercase();
            let relative = path.strip_prefix(root).ok().and_then(|p| p.to_str());
            if relative.is_some_and(path_names_extras) {
                return None;
            }
            let (span, quality, _) = cached_reading(&lower, read_file_name)?;
            let metadata = std::fs::metadata(path).ok();
            let size_bytes = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
            let size_display = if is_stream_stub(&basename) {
                "Stream link".to_string()
            } else {
                format_size(size_bytes)
            };
            let modified_secs = metadata
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let filename = relative.unwrap_or(&basename).to_string();
            let folder_season = Path::new(&filename).parent().and_then(|dirs| {
                dirs.components()
                    .filter_map(|c| c.as_os_str().to_str())
                    .filter_map(folder_names_season)
                    .next_back()
            });
            let season = span.season.or(folder_season);
            let is_special = season == Some(0) || path_names_specials(Path::new(&filename));
            Some(EpisodeFile {
                filename,
                episode_number: span.first,
                episode_last: span.last,
                season_number: season,
                quality,
                size_bytes,
                size_display,
                modified_secs,
                is_special,
            })
        }
        let series = Path::new(media_root).join(folder);
        if !usable_folder_name(folder) || !series.is_dir() {
            return (Vec::new(), Vec::new());
        }
        let mut files = Vec::new();
        walk(&series, &series, &mut files, 0, &mut HashSet::new());
        let (specials, mut files): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| f.is_special);
        files.sort_by(|a, b| {
            a.season_number
                .unwrap_or(0)
                .cmp(&b.season_number.unwrap_or(0))
                .then(a.episode_number.cmp(&b.episode_number))
        });
        (files, specials)
    }

    fn put(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    type Row = (String, i32, i32, Option<i32>, bool, u64);

    /// `(filename, first, last, season, special, size)` of each file,
    /// sorted by name.
    fn rows(files: &[EpisodeFile]) -> Vec<Row> {
        let mut rows: Vec<Row> = files
            .iter()
            .map(|f| {
                (
                    f.filename.clone(),
                    f.episode_number,
                    f.episode_last,
                    f.season_number,
                    f.is_special,
                    f.size_bytes,
                )
            })
            .collect();
        rows.sort();
        rows
    }

    /// Every layout the scan meets in one series folder: flat files,
    /// season folders, a season linked in from another disk, links back
    /// up the tree, extras and specials folders (nested too), a `.strm`
    /// stub, files that are no video, linked and broken-linked videos, a
    /// folder name that is not UTF-8, a `\` in a name, and folders past
    /// the depth limit.
    fn library() -> (tempfile::TempDir, String) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        let show = root.join("Show");
        let elsewhere = tmp.path().join("disk2");
        for (rel, size) in [
            ("Show - 01.mkv", 1000),
            ("Show - 02.MP4", 2000),
            ("cover.jpg", 10),
            ("tvshow.nfo", 10),
            ("Show - 03.txt", 10),
            ("Show - 04.mkv.part", 10),
            (".mkv", 10),
            ("Season 01/Show - S01E05.mkv", 5000),
            ("Season 01/Show - S01E06-E07.mkv", 6000),
            ("Season 01/Show - S01E08.strm", 30),
            ("Season 01/Show - S01E09.nfo", 10),
            ("Season 01/Extras/Show - 10.mkv", 10),
            ("Season 01/Specials/Show - 03.mkv", 3300),
            ("Season 02/Show - S02E01.mkv", 2100),
            ("Season 2/Show - 05.mkv", 2500),
            ("Season 00/Show - 06.mkv", 600),
            ("Show Season 2 (2010)/Show - 22.mkv", 2200),
            ("Show Season 2 (2010)/Disc 1/Show - 23.mkv", 2300),
            ("Season 0 (Specials)/Show - 24.mkv", 2400),
            ("Extras/Show - 11.mkv", 10),
            ("Extras/Show - OVA 01.mkv", 10),
            ("BD Disc 1 Extras/Show - 12.mkv", 10),
            ("Specials/Show - S00E01.mkv", 100),
            ("Specials/Show - 02.mkv", 200),
            ("SPECIALS/Nested/Show - 04.mkv", 400),
            ("Show - S00E05.mkv", 500),
            ("Show - 13.mkv/Show - 14.mkv", 1400),
            ("a/b/c/d/e/f/Show - 15.mkv", 1500),
            ("a/b/c/d/e/f/g/Show - 16.mkv", 1600),
        ] {
            put(&show.join(rel), size);
        }
        // A season on another disk, linked in; a video linked from there.
        put(&elsewhere.join("S3").join("Show - S03E01.mkv"), 3100);
        put(&elsewhere.join("real.mkv"), 4096);
        symlink(elsewhere.join("S3"), show.join("Season 03")).unwrap();
        symlink(elsewhere.join("real.mkv"), show.join("Show - 17.mkv")).unwrap();
        symlink(tmp.path().join("missing.mkv"), show.join("Show - 18.mkv")).unwrap();
        // Links back up the tree, and to a folder that is read anyway.
        symlink(&show, show.join("Season 01").join("loop")).unwrap();
        symlink(".", show.join("Season 02").join("self")).unwrap();
        symlink(show.join("Season 01"), show.join("S1")).unwrap();
        // A folder name that is not UTF-8 (below Specials), and `\`s.
        let raw = show.join("Specials").join(OsStr::from_bytes(b"\xff\xfe"));
        put(&raw.join("Show - 19.mkv"), 1900);
        put(&show.join("Extras\\Show - 20.mkv"), 10);
        put(&show.join("Season 02").join("x\\Show - 21.mkv"), 2121);
        (tmp, root.to_str().unwrap().to_string())
    }

    /// A Mac writes `._<name>` beside each file it copies to a share, and
    /// deleting the video from another machine leaves it behind.
    #[tokio::test]
    async fn finder_metadata_is_no_file_of_the_library() {
        let tmp = tempfile::tempdir().unwrap();
        let show = tmp.path().join("Show");
        put(&show.join("Season 01/Show - S01E01.mkv"), 1000);
        for name in [
            "._Show - 03.mkv",
            "Season 01/._Show - S01E01.mkv",
            "Season 01/._Show - S01E02.mkv",
            "Specials/._Show - S00E01.mkv",
            "._Show - Movie.mkv",
        ] {
            put(&show.join(name), 4096);
        }
        let scan = scan_series_videos(tmp.path().to_str().unwrap(), "Show").await;
        let names = |files: &[EpisodeFile]| -> Vec<String> {
            files.iter().map(|f| f.filename.clone()).collect()
        };
        assert_eq!(names(&scan.episodes), ["Season 01/Show - S01E01.mkv"]);
        assert_eq!(names(&scan.specials), Vec::<String>::new());
        assert_eq!(names(&scan.others), Vec::<String>::new());
    }

    #[tokio::test]
    async fn the_videos_no_page_lists_are_told_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let show = tmp.path().join("Show");
        for (rel, size) in [
            ("Show - 01.mkv", 1000),
            ("Season 02/Show - S02E05.M2TS", 2000),
            ("Season 02/Show - NCOP.mkv", 300),
            ("Season 02/disc.iso", 400),
            ("Extras/Show - 11.mkv", 50),
            ("Season 02/Show - S02E05.nfo", 10),
        ] {
            put(&show.join(rel), size);
        }

        let scan = scan_series_videos(tmp.path().to_str().unwrap(), "Show").await;

        assert!(scan.read_whole && scan.specials.is_empty());
        assert_eq!(scan.episodes.len(), 1);
        let row = |name: &str, number, season, size| -> Row {
            (name.to_string(), number, number, season, false, size)
        };
        assert_eq!(
            rows(&scan.others),
            [
                row("Extras/Show - 11.mkv", 0, None, 50),
                row("Season 02/Show - NCOP.mkv", 0, Some(2), 300),
                row("Season 02/Show - S02E05.M2TS", 5, Some(2), 2000),
                row("Season 02/disc.iso", 0, Some(2), 400),
            ]
        );
    }

    #[test]
    fn the_scan_finds_exactly_what_the_reference_scan_found() {
        let (_tmp, root) = library();
        let (episodes, specials) = scan_series_folder_split(&root, "Show");
        let (old_episodes, old_specials) = reference_scan(&root, "Show");
        assert_eq!(format!("{episodes:?}"), format!("{old_episodes:?}"));
        assert_eq!(format!("{specials:?}"), format!("{old_specials:?}"));

        // `S1` and `Season 01` are one folder, read once under whichever
        // name readdir lists first.
        let s1 = if episodes.iter().any(|f| f.filename.starts_with("S1/")) {
            "S1"
        } else {
            "Season 01"
        };
        let row = |name: &str, first, last, season, special, size| -> Row {
            (name.to_string(), first, last, season, special, size)
        };
        let mut want = vec![
            row(
                &format!("{s1}/Show - S01E05.mkv"),
                5,
                5,
                Some(1),
                false,
                5000,
            ),
            row(
                &format!("{s1}/Show - S01E06-E07.mkv"),
                6,
                7,
                Some(1),
                false,
                6000,
            ),
            row(
                &format!("{s1}/Show - S01E08.strm"),
                8,
                8,
                Some(1),
                false,
                30,
            ),
            row("Season 02/Show - S02E01.mkv", 1, 1, Some(2), false, 2100),
            // The folder names the season when the name does not.
            row("Season 2/Show - 05.mkv", 5, 5, Some(2), false, 2500),
            row("Season 02/x\\Show - 21.mkv", 21, 21, Some(2), false, 2121),
            row(
                "Show Season 2 (2010)/Show - 22.mkv",
                22,
                22,
                Some(2),
                false,
                2200,
            ),
            row(
                "Show Season 2 (2010)/Disc 1/Show - 23.mkv",
                23,
                23,
                Some(2),
                false,
                2300,
            ),
            row("Season 03/Show - S03E01.mkv", 1, 1, Some(3), false, 3100),
            row("Show - 01.mkv", 1, 1, None, false, 1000),
            row("Show - 02.MP4", 2, 2, None, false, 2000),
            row("Show - 13.mkv/Show - 14.mkv", 14, 14, None, false, 1400),
            // A linked video has its target's size; a broken link none.
            row("Show - 17.mkv", 17, 17, None, false, 4096),
            row("Show - 18.mkv", 18, 18, None, false, 0),
            // Below a folder whose name is not UTF-8, a file goes by its
            // own name and is no special by place.
            row("Show - 19.mkv", 19, 19, None, false, 1900),
            row("a/b/c/d/e/f/Show - 15.mkv", 15, 15, None, false, 1500),
        ];
        want.sort();
        assert_eq!(rows(&episodes), want);
        let mut want = vec![
            row(
                &format!("{s1}/Specials/Show - 03.mkv"),
                3,
                3,
                Some(1),
                true,
                3300,
            ),
            row("Season 00/Show - 06.mkv", 6, 6, Some(0), true, 600),
            row(
                "Season 0 (Specials)/Show - 24.mkv",
                24,
                24,
                Some(0),
                true,
                2400,
            ),
            row("SPECIALS/Nested/Show - 04.mkv", 4, 4, None, true, 400),
            row("Show - S00E05.mkv", 5, 5, Some(0), true, 500),
            row("Specials/Show - 02.mkv", 2, 2, None, true, 200),
            row("Specials/Show - S00E01.mkv", 1, 1, Some(0), true, 100),
        ];
        want.sort();
        assert_eq!(rows(&specials), want);
        let stub = episodes.iter().find(|f| f.filename.ends_with(".strm"));
        assert_eq!(stub.unwrap().size_display, "Stream link");
    }

    /// Folder names from the file lists of real packs
    /// (`tests/fixtures/animetosho-corpus`, and `[ShafinKun] K-On!`).
    #[test]
    fn a_folder_names_its_season_among_other_words() {
        for (name, season) in [
            ("Season 2", 2),
            ("S02", 2),
            ("K-ON! Season 1 (2009)", 1),
            ("K-ON! Season 2 (2010)", 2),
            ("Mob Psycho 100 (Season 3) [2022]", 3),
            ("Shinryaku! Ika Musume S2", 2),
            ("(Hi10) To Aru Majutsu no Index II (BD_720p)", 2),
            ("Love Live! School Idol Project 2nd Season", 2),
            ("Season 02 - Against All Rules [JAP only]", 2),
            ("S03 - Diamond wa Kudakenai", 3),
            ("Re.Zero S2 Pt. 2", 2),
            ("Saison 01", 1),
            ("Season 0 (Specials)", 0),
            (
                "[GapMoe] No Game No Life S00 (2014) (1080p BluRay HEVC Dual-Audio FLAC 2.0)",
                0,
            ),
        ] {
            assert_eq!(folder_names_season(name), Some(season), "{name}");
        }
        for name in [
            "K-On!!",
            "(Hi10) To Aru Majutsu no Index (BD_720p)",
            "Mob Psycho Mini (2016)",
            "Steins;Gate 0",
            "Persona 4 The Animation",
            "The Seven Deadly Sins (2014)",
            "Fullmetal Alchemist Brotherhood (1280x720 HEVC BluRay)[Dual Audio]",
            "BDRip 1080p (2021)",
            "DVD 576p (2003)",
            "Partie 03",
            "Vol 6",
            "Disc 2",
            "Pokemon Episodes 083-118",
            "Show S1-S3",
            "Yu☆Gi☆Oh! [Season 0] [1998]",
        ] {
            assert_eq!(folder_names_season(name), None, "{name}");
        }
    }

    #[tokio::test]
    async fn the_names_only_batch_scan_reads_no_sizes_or_dates() {
        let (_tmp, root) = library();
        let (full, _) = scan_series_folder_split(&root, "Show");
        assert!(full.iter().any(|f| f.size_bytes > 0));
        assert!(full.iter().any(|f| f.modified_secs.is_some()));
        let names = |files: &[EpisodeFile]| -> Vec<_> {
            files
                .iter()
                .map(|f| {
                    let episodes = f.episodes();
                    (
                        f.filename.clone(),
                        episodes,
                        f.season_number,
                        f.quality.clone(),
                    )
                })
                .collect()
        };
        let batch = scan_series_folders_batch(
            &root,
            vec![(7, "Show".to_string()), (8, "Missing".to_string())],
        )
        .await;
        assert_eq!(names(&batch[&7]), names(&full));
        for f in &batch[&7] {
            assert_eq!((f.size_bytes, f.modified_secs), (0, None), "{}", f.filename);
            assert!(!f.size_display.ends_with("iB"), "{}", f.filename);
        }
        assert!(batch[&8].is_empty());
    }

    #[test]
    fn a_linked_series_folder_is_read_and_a_file_or_nothing_is_not() {
        let (_tmp, root) = library();
        let root_path = Path::new(&root);
        symlink(root_path.join("Show"), root_path.join("Linked")).unwrap();
        put(&root_path.join("Plain.mkv"), 10);
        let linked = scan_series_folder_split(&root, "Linked");
        assert_eq!(
            format!("{linked:?}"),
            format!("{:?}", reference_scan(&root, "Linked"))
        );
        assert_eq!(linked.0.len(), 16);
        for name in ["Plain.mkv", "Nothing", ".", ""] {
            let (episodes, specials) = scan_series_folder_split(&root, name);
            assert!(episodes.is_empty() && specials.is_empty(), "{name}");
        }
    }
}

#[cfg(test)]
mod folder_name_tests {
    use super::{sanitize_folder_name, usable_folder_name};

    #[cfg(unix)]
    #[test]
    fn a_symlink_loop_is_read_once_and_never_overflows() {
        // `Show/Season 01/loop -> ..` must not recurse forever. A season
        // linked in from elsewhere still counts.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        let show = root.join("Show");
        let s1 = show.join("Season 01");
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::write(s1.join("Show - S01E01.mkv"), b"x").unwrap();
        std::os::unix::fs::symlink(&show, s1.join("loop")).unwrap();
        let elsewhere = tmp.path().join("disk2").join("Season 02");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("Show - S02E01.mkv"), b"x").unwrap();
        std::os::unix::fs::symlink(&elsewhere, show.join("Season 02")).unwrap();

        let (files, _) = super::scan_series_folder_split(root.to_str().unwrap(), "Show");
        let mut names: Vec<_> = files.iter().map(|f| f.filename.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            ["Season 01/Show - S01E01.mkv", "Season 02/Show - S02E01.mkv"]
        );
    }

    #[test]
    fn a_strm_stub_counts_as_the_episodes_file() {
        // A `.strm` under an episode's name counts like the video.
        let tmp = tempfile::tempdir().unwrap();
        let s1 = tmp.path().join("Show").join("Season 01");
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::write(s1.join("Show - S01E05.mkv"), b"x").unwrap();
        std::fs::write(s1.join("Show - S01E06.STRM"), b"https://example.com/6").unwrap();
        std::fs::write(s1.join("Show - S01E07.txt"), b"x").unwrap();

        let (files, _) = super::scan_series_folder_split(tmp.path().to_str().unwrap(), "Show");
        let found: Vec<_> = files
            .iter()
            .map(|f| (f.filename.as_str(), f.episode_number))
            .collect();
        assert_eq!(
            found,
            [
                ("Season 01/Show - S01E05.mkv", 5),
                ("Season 01/Show - S01E06.STRM", 6)
            ]
        );
        assert_eq!(files[1].size_display, "Stream link");
    }

    #[test]
    fn is_stream_stub_reads_the_extension_only() {
        assert!(super::is_stream_stub("Show - 06.strm"));
        assert!(super::is_stream_stub("Season 01/Show - 06.Strm"));
        assert!(!super::is_stream_stub("Show - 06.mkv"));
        assert!(!super::is_stream_stub("Show.strm - 06.mkv"));
        assert!(!super::is_stream_stub("strm"));
    }

    #[test]
    fn a_huge_token_or_a_nul_never_breaks_the_file_parser() {
        // A ~8,000-character token must not crash the parser.
        let digits = "1".repeat(20_000) + "x";
        let _ = super::parse_episode_span(&digits);
        let wide = "\u{3042}".repeat(10_000);
        let _ = super::parse_episode_span(&wide);
        assert_eq!(
            super::parse_episode_span("[g] show\0 - 01.mkv").map(|s| s.first),
            Some(1)
        );
    }

    #[test]
    fn dots_and_spaces_never_survive_at_the_edges() {
        // Trimming dots and then spaces would leave " .. " as "..".
        for title in [
            " .. ",
            " . .. . ",
            " . . . ",
            "\u{3000}.\u{3000}",
            ". ",
            " .",
            "...",
        ] {
            assert_eq!(sanitize_folder_name(title), "", "{title:?}");
        }
        assert_eq!(sanitize_folder_name(".hack//Sign"), "hack__Sign");
        assert_eq!(sanitize_folder_name(" Show. "), "Show");
        assert_eq!(sanitize_folder_name("Dr. Stone"), "Dr. Stone");
    }

    #[test]
    fn only_a_real_component_is_a_usable_folder_name() {
        for bad in ["", "  ", ".", "..", "...", "a/b", "a\\b", "../x", "a\0b"] {
            assert!(!usable_folder_name(bad), "{bad:?}");
        }
        for good in ["Show", "Dr. Stone", ".hack", "Show (2011)"] {
            assert!(usable_folder_name(good), "{good:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_episode_number;

    #[test]
    fn an_entry_is_one_release_when_it_is_a_movie_or_one_episode() {
        use super::EntryShape::{self, Episodic, Single};
        assert_eq!(EntryShape::of("MOVIE", None), Single);
        assert_eq!(EntryShape::of("MOVIE", Some(2)), Single);
        assert_eq!(EntryShape::of(" movie ", Some(1)), Single);
        assert_eq!(EntryShape::of("OVA", Some(1)), Single);
        assert_eq!(EntryShape::of("TV", Some(1)), Single);
        assert_eq!(EntryShape::of("ONA", Some(11)), Episodic);
        assert_eq!(EntryShape::of("TV", None), Episodic);
        assert_eq!(EntryShape::of("SPECIAL", None), Episodic);
    }

    // Fixtures are real file names, from a library or the corpora under
    // `tests/fixtures/`, kept verbatim as ground truth. Where only a token
    // matters the name has a placeholder group (`[Group]`). Don't invent
    // a real group's naming.

    fn parse(name: &str) -> Option<(Option<i32>, i32)> {
        parse_episode_number(&name.to_lowercase())
    }

    // ── SxxExx ───────────────────────────────────────────────────────

    #[test]
    fn sxxexx_dot_separated_full_title() {
        // smol releases use dot-separated tokens.
        assert_eq!(
            parse("Whisper.Me.a.Love.Song.S01E06.REPACK.1080p.WEBRip.DDP2.0.x265-smol.mkv"),
            Some((Some(1), 6))
        );
        assert_eq!(
            parse("Nisekoi.False.Love.S02E11.1080p.BluRay.Opus2.0.x265-smol.mkv"),
            Some((Some(2), 11))
        );
    }

    #[test]
    fn sxxexx_with_v2_suffix_after_episode() {
        // The `v2` after `S02E10` must not change the episode.
        assert_eq!(parse("[Judas] Frieren - S02E10v2.mkv"), Some((Some(2), 10)));
        assert_eq!(parse("[Judas] Overlord - S04E09v2.mkv"), Some((Some(4), 9)));
        assert_eq!(
            parse("JUJUTSU.KAISEN.S03E03.v2.1080p.CR.WEBRip.DUAL.AUDIO.AV1-Sokudo.mkv"),
            Some((Some(3), 3))
        );
    }

    #[test]
    fn sxxexx_minimal_bracketed_group() {
        assert_eq!(parse("[Judas] Kaiki-gumi - S01E01.mkv"), Some((Some(1), 1)));
    }

    #[test]
    fn sxxexx_dot_separated_with_long_subtitle() {
        // VARYG-style: long descriptive sentence between SxxExx and quality.
        assert_eq!(
            parse(
                "You.and.I.Are.Polar.Opposites.S01E05.Someone.Who.Thinks.and.Someone.Who.Doesnt.1080p.CR.WEB-DL.DUAL.AAC2.0.H.264-VARYG.mkv"
            ),
            Some((Some(1), 5))
        );
    }

    #[test]
    fn sxxexx_space_separated_with_quality_bracket() {
        assert_eq!(
            parse("Ping Pong the Animation - S01E10 (BD 1080p HEVC) [Vodes].mkv"),
            Some((Some(1), 10))
        );
        assert_eq!(
            parse(
                "[LostYears] The Apothecary Diaries - S01E23 (WEB 1080p x264 E-AC-3 AAC) [CE73DF5A].mkv"
            ),
            Some((Some(1), 23))
        );
        assert_eq!(
            parse(
                "[LostYears] A Condition Called Love - S01E02 (WEB 1080p Hi10P AAC) [6C1D6187].mkv"
            ),
            Some((Some(1), 2))
        );
    }

    // ── ` - NN ` dash-delimited ──────────────────────────────────────

    #[test]
    fn dash_ep_with_quality_and_hash_brackets() {
        assert_eq!(
            parse("[MTBB] Mob Psycho 100 S2 - 10 (BD 1080p) [BED02FC5].mkv"),
            Some((None, 10))
        );
        assert_eq!(
            parse("[Salieri] Mob Psycho 100 - S3 - 06 (1080p) (HDR) [Dual Audio].mkv"),
            Some((None, 6))
        );
        assert_eq!(
            parse("[Kaizoku] Jujutsu Kaisen - 35 (BD 1080p) [3311E835].mkv"),
            Some((None, 35))
        );
        assert_eq!(
            parse("[Kaizoku] Jujutsu Kaisen - 47 (BD 1080p) [3D93127E].mkv"),
            Some((None, 47))
        );
    }

    #[test]
    fn dash_ep_with_square_quality_bracket() {
        // sam / SallySubs use `[BD 1080p FLAC]` instead of `(...)`.
        assert_eq!(
            parse("[sam] Hunter x Hunter (2011) - 059 [BD 1080p FLAC] [F6240800].mkv"),
            Some((None, 59))
        );
        assert_eq!(
            parse("[SallySubs] Heavy Object - 22 [BD 1080p FLAC] [C5E9E017].mkv"),
            Some((None, 22))
        );
    }

    #[test]
    fn dash_ep_with_end_marker_after_number() {
        // NanakoRaws appends ` END` to the final episode of a season.
        assert_eq!(
            parse("[NanakoRaws] Maou Gakuin no Futekigousha II - 12 END (1080p).mkv"),
            Some((None, 12))
        );
    }

    #[test]
    fn dash_ep_with_v2_suffix_glued_to_number() {
        // ` - 16v2 `: the version suffix is not part of the number.
        assert_eq!(
            parse("[NanakoRaws] Rurouni Kenshin (2023) - 16v2 (1080p).mkv"),
            Some((None, 16))
        );
    }

    // ── Bare number before ` - subtitle` ─────────────────────────────

    #[test]
    fn bare_number_before_dash_subtitle_no_group_prefix() {
        // No group bracket, no leading ` - `, just `<title> NN - <subtitle>`.
        assert_eq!(
            parse("Koyomimonogatari 01 - Koyomi Stone.mkv"),
            Some((None, 1))
        );
        assert_eq!(
            parse("Owarimonogatari 2nd Season 03 - Hitagi Rendezvous, Part 1.mkv"),
            Some((None, 3))
        );
        assert_eq!(
            parse("Nisemonogatari 06 - Karen Bee, Part 6.mkv"),
            Some((None, 6))
        );
    }

    #[test]
    fn sxxexx_with_subtitle_and_quality_brackets() {
        // `[Group] Title - SxxExx - Episode Subtitle (quality) [hash].mkv`:
        // the SxxExx tag wins over a bare number in the subtitle.
        assert_eq!(
            parse(
                "[shroudyrowdy] Witch Hat Atelier - S01E04 - Meetings in Kalhn (BD 1080p HEVC Opus) [032C6545].mkv"
            ),
            Some((Some(1), 4))
        );
        assert_eq!(
            parse(
                "[smol] Masamune-kun no Revenge - S00E01 - 13 (OVA) (BD 1080p HEVC Opus) [DF02B841].mkv"
            ),
            Some((Some(0), 1))
        );
    }

    // ── "Episode N" ──────────────────────────────────────────────────

    #[test]
    fn episode_word_prefix_with_three_digit_number() {
        // Long-runner with no other tokens in the filename.
        assert_eq!(parse("Episode 039.mkv"), Some((None, 39)));
    }

    // ── NCOP/NCED non-episodic guard ─────────────────────────────────

    #[test]
    fn nced_non_episode_returns_none() {
        // Without the guard, ` 1 [` would read as episode 1 and replace the
        // real one on import.
        assert_eq!(
            parse("[SallySubs] Heavy Object - NCED 1 [BD 1080p FLAC] [0E18F661].mkv"),
            None
        );
    }

    #[test]
    fn ncop_non_episode_returns_none() {
        assert_eq!(
            parse("[SallySubs] Heavy Object - NCOP 1 [BD 1080p FLAC] [6A2E6817].mkv"),
            None
        );
    }

    // ── Non-episode files that have no number anywhere ───────────────

    #[test]
    fn ova_with_no_episode_number_returns_none() {
        // A single OVA file with no episode number.
        assert_eq!(
            parse(
                "[Beatrice-Raws] Yahari Ore no Seishun LoveCome wa Machigatte Iru. Zoku OVA [BDRip 1920x1080 HEVC TrueHD].mkv"
            ),
            None
        );
    }

    #[test]
    fn pv_promo_video_returns_none() {
        assert_eq!(parse("PV.mkv"), None);
    }

    #[test]
    fn bd_stream_file_with_only_zero_padded_index_returns_none() {
        // A raw BD stream file: `00000` is a playlist index, not an episode.
        assert_eq!(parse("00000.m2ts"), None);
    }

    #[test]
    fn folder_icon_with_arc_number_in_title_returns_none() {
        // The `Arc 5 Sasuke` title token is not episode 5 (a guard on the
        // bare-number readings; `is_media_filename` keeps a .png out anyway).
        assert_eq!(
            parse("Naruto Arc 5 Sasuke Recovery Mission Arc Folder Icon.mkv"),
            None
        );
    }

    // ── OVA episode marker ───────────────────────────────────────────

    #[test]
    fn ova_numbered_after_dash_resolves_to_episode() {
        // Multi-episode OVA releases with an explicit `OVA NN`: each file
        // must keep its own number, not collapse onto episode 1.
        assert_eq!(
            parse("[BlurayDesuYo] Kekkai Sensen - OVA 01 (1024x576 10bit AAC) [AB08C5BC].mkv"),
            Some((None, 1))
        );
        assert_eq!(
            parse("[SubsPlease] Yuukoku no Moriarty - OVA2 (1080p) [ED12C76F].mkv"),
            Some((None, 2))
        );
    }

    #[test]
    fn bare_ova_with_no_trailing_digit_returns_none() {
        // Single-OVA entries name a bare `OVA` with no digit: no episode,
        // and the `100` of Mob Psycho 100 is the title's.
        assert_eq!(parse("[Judas] Mob Psycho 100 - OVA.mkv"), None);
        assert_eq!(
            parse("[YuushaNi] Love Live! - OVA (BD AV1 1920x1080 OPUS).mkv"),
            None
        );
    }

    #[test]
    fn s00_ova_subtitle_does_not_shadow_sxxexx() {
        // `<title> - S00E09 OVA <subtitle>`: the SxxExx tag wins and the
        // `OVA` in the subtitle is no marker.
        assert_eq!(
            parse(
                "[Metal] Otoboku Maidens are Falling for Me! - S00E01 OVA (DVDRip 852x480 HEVC AC3).mkv"
            ),
            Some((Some(0), 1))
        );
    }

    // ── Non-episodic marker guard on a bare number before ` - ` ──────

    #[test]
    fn season_number_before_ova_marker_is_not_episode() {
        // `<title> N - OVA - <subtitle>.mkv`: the `N` is a season label
        // (Chihayafuru 2), not episode 2.
        assert_eq!(
            parse("[FAV] Chihayafuru 2 - OVA [BD 540p x264 AAC] [B49BB826].mkv"),
            None
        );
    }

    #[test]
    fn title_side_season_digit_does_not_shadow_dash_ep() {
        // `<Title> <season-digit> - NN.mkv`: the ` - NN` episode must win
        // over the title's season number. Pins the rule order.
        assert_eq!(parse("show 2 - 01.mkv"), Some((None, 1)));
        assert_eq!(parse("[group] show 2 - 01 [1080p].mkv"), Some((None, 1)));
        assert_eq!(
            parse("[group] show 2 - 05 - subtitle [1080p].mkv"),
            Some((None, 5))
        );
    }

    // ── NCED/NCOP with glued digits (token-boundary guard) ───────────

    #[test]
    fn nced_glued_to_number_returns_none() {
        // `NCED01a` / `NCOP01`: a number glued to the marker still trips
        // the guard.
        assert_eq!(parse("show-nced01a.mkv"), None);
        assert_eq!(parse("show-ncop01.mkv"), None);
    }

    #[test]
    fn synced_substring_does_not_false_positive_as_nced() {
        // Words containing the letters (`synced`, `announced`) don't trip
        // it: the marker needs a non-letter or the start before it.
        assert_eq!(
            parse("[group] synced title - 05 [1080p].mkv"),
            Some((None, 5))
        );
        assert_eq!(
            parse("[group] announced show - 12 [1080p].mkv"),
            Some((None, 12))
        );
    }

    // ── A special's tag with its season ──────────────────────────────

    #[test]
    fn a_special_tagged_with_its_season_is_a_special() {
        for (name, number) in [
            ("[Judas] Seitsu - S01SP01.mkv", 1),
            ("[Judas] Clannad - S02OVA02.mkv", 2),
        ] {
            let span = super::parse_episode_span(&name.to_lowercase()).unwrap();
            assert_eq!((span.season, span.first), (None, number), "{name}");
            assert!(span.special, "{name}");
        }
        let unnumbered = "[Judas] Sora no Otoshimono - S01OVA.mkv".to_lowercase();
        assert_eq!(super::parse_episode_span(&unnumbered), None);
        assert!(super::has_special_marker(&unnumbered));
    }

    // ── Underscore-delimited filenames (normalization) ───────────────

    #[test]
    fn underscore_delimited_dash_ep_normalizes_to_space() {
        // `_-_02_-_` reads as ` - 02 - `.
        assert_eq!(
            parse("[DeadFish]_Steins;Gate_0_-_02_[720p][AAC].mp4"),
            Some((None, 2))
        );
    }

    #[test]
    fn dot_delimited_bare_episode_number_from_complete_series_pack() {
        // A bare dot-delimited episode token must read, or every file of
        // the pack falls back to the grab's first episode.
        assert_eq!(
            parse("[SoM] Dragon.Ball.001.V2.DVD.480p.AC3.x264.mkv"),
            Some((None, 1))
        );
        assert_eq!(
            parse("[SoM] Dragon.Ball.023.V2.DVD.480p.AC3.x264.mkv"),
            Some((None, 23))
        );
        assert_eq!(
            parse("[SoM] Dragon.Ball.153.DVD.480p.AC3.x264.mkv"),
            Some((None, 153))
        );
    }

    #[test]
    fn dot_delimited_parser_ignores_audio_year_and_resolution_tokens() {
        assert_eq!(parse("Show.1996.1080p.DDP5.1.x265.mkv"), None);
        assert_eq!(
            parse("Show.S01E07.1080p.DDP5.1.x265.mkv"),
            Some((Some(1), 7))
        );
    }

    #[test]
    fn dot_delimited_parser_uses_episode_after_numeric_title_token() {
        assert_eq!(
            parse("86.Eighty.Six.023.1080p.WEB-DL.DDP2.0.x264.mkv"),
            Some((None, 23))
        );
        assert_eq!(
            parse("86.Eighty.Six.023v2.1080p.WEB-DL.mkv"),
            Some((None, 23))
        );
    }

    #[test]
    fn dot_delimited_parser_skips_dotted_codec_tokens() {
        // `H.264` / `x.265` / `MPEG.2` split into a bare digit token that
        // the rightmost scan would otherwise return as the episode.
        assert_eq!(
            parse("Dragon.Ball.023.DVD.480p.H.264.mkv"),
            Some((None, 23))
        );
        assert_eq!(parse("Show.023.1080p.H.265.mkv"), Some((None, 23)));
        assert_eq!(parse("Show.023.1080p.x.264.mkv"), Some((None, 23)));
        // Mixed space/dot delimiters keep the guard: the codec marker is
        // the last word of the preceding token, not the whole token. With
        // `264` guarded, the bare-number-before-bracket fallback recovers
        // the real episode.
        assert_eq!(
            parse("[Group] Title 023 (1080p) H.264.mkv"),
            Some((None, 23))
        );
        // A codec-digit token with no other candidate yields no episode
        // rather than 264.
        assert_eq!(parse("Movie.Name.1080p.H.264.mkv"), None);
    }

    #[test]
    fn sxxeyy_outranks_dot_delimited_codec_names() {
        // Real WEB-DL scene names carrying dotted `AAC2.0.H.264` tokens;
        // the explicit season marker must keep winning over any bare
        // dot-delimited number.
        assert_eq!(
            parse(
                "Bleach.S17E45.Thousand-Year.Blood.War.DEFEND.YOU.1080p.DSNP.WEB-DL.AAC2.0.H.264-NTb.mkv"
            ),
            Some((Some(17), 45))
        );
        assert_eq!(
            parse(
                "BLEACH.Thousand-Year.Blood.War.S01E45.DEFEND.YOU.1080p.CR.WEB-DL.JPN.AAC2.0.H.264.MSubs-ToonsHub.mkv"
            ),
            Some((Some(1), 45))
        );
    }

    // ── High School DxD S00E18 (RE_SXEX existing path) ───────────────

    #[test]
    fn s00e18_with_double_subtitle_dashes() {
        // `<title> - S00E18 - <subtitle> (<quality>) [<tag>] [<tag>]`: the
        // SxxExx tag wins over the dash-delimited segments.
        assert_eq!(
            parse(
                "High School DxD - S00E18 - Holiness Behind the Gym (BD 1080p H.264 FLAC) [Dual Audio] [IK].mkv"
            ),
            Some((Some(0), 18))
        );
    }

    // ── Reading cache and parse_quality ──────────────────────────────
    //
    // `parse_quality`'s bare `web` branch would swallow WEBRip if it ran
    // first; the tests pin WebRip before it.

    /// The scan's reading of a name is parsed once and then served from
    /// the cache, equal to a fresh parse. Names unique to this test keep
    /// other tests' scans from filling the entries first.
    #[test]
    fn a_file_name_is_read_once_and_then_served_from_the_cache() {
        use super::{cached_reading, read_file_name};
        use std::cell::Cell;
        let runs = Cell::new(0);
        let counted = |lower: &str| {
            runs.set(runs.get() + 1);
            read_file_name(lower)
        };
        let name = "[cachetest] read once - 05 (1080p) [web-dl].mkv";
        let first = cached_reading(name, counted);
        let second = cached_reading(name, counted);
        assert_eq!(runs.get(), 1, "the second call is a cache hit");
        assert_eq!(first, second);
        assert_eq!(first, read_file_name(name));
        let (span, quality, _) = first.expect("an episode name");
        assert_eq!((span.first, span.last), (5, 5));
        assert_eq!(quality, read_file_name(name).unwrap().1);
    }

    /// Names that differ only in the episode, the span, the season or
    /// the quality are separate entries, and a name with no episode is
    /// cached as no reading.
    #[test]
    fn file_names_that_read_differently_do_not_share_an_entry() {
        use super::{cached_reading, read_file_name};
        let names = [
            "[cachetest2] differ - 05 (1080p).mkv",
            "[cachetest2] differ - 06 (1080p).mkv",
            "[cachetest2] differ - s01e05-e06 (1080p).mkv",
            "[cachetest2] differ - s02e05 (1080p).mkv",
            "[cachetest2] differ - 05 (720p).mkv",
            "[cachetest2] differ - 05 (1080p).strm",
            "[cachetest2] differ (1080p).mkv",
        ];
        // Fill the cache in one order, then read back in reverse.
        for name in names {
            cached_reading(name, read_file_name);
        }
        for name in names.iter().rev() {
            assert_eq!(
                cached_reading(name, |_| panic!("{name} should be cached")),
                read_file_name(name),
                "{name}"
            );
        }
        let read = |n: &str| read_file_name(n).map(|(s, q, _)| (s.season, s.first, s.last, q));
        let readings: Vec<_> = names[..5].iter().map(|n| read(n)).collect();
        for (i, a) in readings.iter().enumerate() {
            for b in &readings[i + 1..] {
                assert_ne!(a, b, "{readings:?}");
            }
        }
        assert_eq!(cached_reading(names[6], read_file_name), None);
    }

    #[test]
    fn parse_quality_webrip_wins_over_bare_web_branch() {
        use super::parse_quality;
        assert_eq!(
            parse_quality("show.s01e01.web-rip.1080p.group.mkv"),
            "WEBRip-1080p"
        );
        assert_eq!(
            parse_quality("show.s01e01.webrip.1080p.group.mkv"),
            "WEBRip-1080p"
        );
    }

    #[test]
    fn parse_quality_webdl_and_bare_web_both_render_as_web() {
        use super::parse_quality;
        assert_eq!(
            parse_quality("show.s01e01.web-dl.1080p.group.mkv"),
            "WEB-1080p"
        );
        assert_eq!(
            parse_quality("show.s01e01.webdl.1080p.group.mkv"),
            "WEB-1080p"
        );
        // No WEB token in the filename → source stays blank.
        assert_eq!(
            parse_quality("[group] show - 01 (1080p) [abcd].mkv"),
            "1080p"
        );
        // A bare `WEB` token reads as WEB.
        assert_eq!(
            parse_quality("show.s01e01.web.1080p.group.mkv"),
            "WEB-1080p"
        );
    }

    // ── Non-episodic extras ──────────────────────────────────────────

    #[test]
    fn pv_numbered_after_dash_is_not_an_episode() {
        // Corpus: a pack ships `Character PV 1-4` and `PV 1-2` beside
        // E01-E04; they must not take episode slots.
        assert_eq!(
            parse("[npz-Moozzi2] Runway De Waratte - Character PV 1 (US BD, 1080p) [E392C1D3].mkv"),
            None
        );
        assert_eq!(
            parse("[npz-Moozzi2] Runway De Waratte - PV 2 (US BD, 1080p) [ED14DDFE].mkv"),
            None
        );
        // The real episodes of the same pack keep parsing.
        assert_eq!(
            parse("[npz-Moozzi2] Runway De Waratte - 01 (US BD, sub-only, 1080p) [C30B6E41].mkv"),
            Some((None, 1))
        );
    }

    #[test]
    fn creditless_opening_ending_and_preview_are_not_episodes() {
        assert_eq!(parse("[Anime Time] Creditless Opening 1.mkv"), None);
        assert_eq!(
            parse("[Group] Show - Creditless Ending 2 [1080p].mkv"),
            None
        );
        assert_eq!(parse("[Group] Show - Web Preview 01 [1080p].mkv"), None);
    }

    #[test]
    fn title_leading_type_keyword_does_not_gate_a_real_episode() {
        // A leading `Ed` / `OP` is the title's: an extras word counts
        // only past the title's first word.
        assert_eq!(parse("Ed Edd n Eddy - 01.mkv"), Some((None, 1)));
        assert_eq!(
            parse("[Group] OP Rewrite - 03 [1080p].mkv"),
            Some((None, 3))
        );
        assert_eq!(
            parse("[Group]_Ed_Edd_n_Eddy_-_01_[BD1080].mkv"),
            Some((None, 1))
        );
        // A dash-less PV still gates: the keyword is past the title's
        // first word.
        assert_eq!(parse("[Group] Show PV 1 [1080p].mkv"), None);
    }

    #[test]
    fn subtitle_words_that_look_like_type_keywords_do_not_gate() {
        assert_eq!(
            parse("[Group] Show - 05 - Opening Night [1080p].mkv"),
            Some((None, 5))
        );
        assert_eq!(
            parse("[Group] Show - 12 - The ED of the World [1080p].mkv"),
            Some((None, 12))
        );
        assert_eq!(
            parse("[Group] Show - 05 - Preview of Coming Attractions [1080p].mkv"),
            Some((None, 5))
        );
        assert_eq!(
            parse("[Group] Kaguya-sama - 03 - Opening Ceremony [1080p].mkv"),
            Some((None, 3))
        );
    }

    #[test]
    fn wanted_special_types_are_left_to_the_collision_check() {
        // OAD / Special carry wanted content; the gate must not eat them.
        assert_eq!(
            parse("[Anime Time] Attack on Titan OAD - 01.mkv"),
            Some((None, 1))
        );
        assert_eq!(
            parse("[Group] Show - 12 (Special) [1080p].mkv"),
            Some((None, 12))
        );
    }

    #[test]
    fn bare_sp_marker_in_episode_position_suppresses_part_number() {
        // Corpus: `Part 2 - SP` must not read the `2` and collide with E02.
        assert_eq!(
            parse("[Erai-raws] 86 Eighty-Six Part 2 - SP [480p][Multiple Subtitle][FDBE49E5].mkv"),
            None
        );
        assert_eq!(parse("[Group] Show Season 2 - OAD [1080p].mkv"), None);
        // A numbered sibling of the same pack still resolves.
        assert_eq!(
            parse("[Erai-raws] 86 Eighty-Six Part 2 - 02 [480p][Multiple Subtitle][2E7DEB0E].mkv"),
            Some((None, 2))
        );
    }

    #[test]
    fn half_episode_recap_suffix_is_not_an_episode() {
        assert_eq!(
            parse(
                "[Erai-raws] 86 Eighty-Six Part 2 - 07_5 [480p][Multiple Subtitle][3CC7C577].mkv"
            ),
            None
        );
        assert_eq!(parse("[Group] Show - 10.5 [1080p].mkv"), None);
        assert_eq!(parse("Show.S01E07.5.1080p.mkv"), None);
        assert_eq!(parse("[Group]_Show_-_07_5_[BD1080].mkv"), None);
    }

    #[test]
    fn half_episode_guard_leaves_decimal_titles_and_audio_tokens_alone() {
        assert_eq!(
            parse("[Ohys-Raws] 2.5 Jigen no Ririsa - 01 (AT-X 1280x720 x264 AAC).mp4"),
            Some((None, 1))
        );
        assert_eq!(
            parse("[SubsPlease] 2.5-jigen no Ririsa - 12 (1080p) [08505FFF].mkv"),
            Some((None, 12))
        );
        // `5.1` audio after an SxxExx tag is not a half-episode.
        assert_eq!(parse("Show.S01E07.DDP5.1.1080p.mkv"), Some((Some(1), 7)));
    }

    // ── Release version ──────────────────────────────────────────────

    #[test]
    fn release_version_shapes() {
        use super::parse_release_version as v;
        assert_eq!(v("show - 05v2 [1080p].mkv"), Some(2));
        assert_eq!(v("show - 05 (v2) [1080p].mkv"), Some(2));
        assert_eq!(v("show - 05 [v3].mkv"), Some(3));
        assert_eq!(v("[group] dragon.ball.001.v2.dvd.480p.mkv"), Some(2));
        assert_eq!(v("show.s02e10v2.1080p.mkv"), Some(2));
        assert_eq!(
            v("[group] hunter x hunter (2011) - 148v2 [1080p].mkv"),
            Some(2)
        );
        assert_eq!(v("show - 05 [1080p].mkv"), None);
        // Codec / audio tokens never read as a version.
        assert_eq!(
            v("[group] kimetsu no yaiba movie (bdrip 1080p av1 eac3).mkv"),
            None
        );
        assert_eq!(v("show - 05 [1080p][hevc].mkv"), None);
        assert_eq!(v("show - 05 [1080p][ddp5.1].mkv"), None);
    }

    #[test]
    fn release_revision_reads_versions_and_scene_words() {
        use super::{ReleaseRevision, parse_release_revision as r};
        let plain = ReleaseRevision {
            version: 1,
            repack: false,
        };
        assert_eq!(r("[Group] Show - 05 (1080p) [ABCD1234].mkv"), plain);
        assert_eq!(
            r("[Group] Show - 05v2 (1080p) [ABCD1234].mkv"),
            ReleaseRevision {
                version: 2,
                repack: false
            }
        );
        assert_eq!(r("Show.S01E05.PROPER.1080p.WEB.H264-GRP").version, 2);
        assert_eq!(
            r("Show.S01E05.REPACK.1080p.WEB.H264-GRP"),
            ReleaseRevision {
                version: 2,
                repack: true
            }
        );
        assert!(r("Show.S01E05.RERIP.1080p.WEB.H264-GRP").repack);
        // An explicit number wins over the scene word.
        assert_eq!(r("Show.S01E05.REPACK.v3.1080p.WEB-GRP").version, 3);
        // Title Case words are episode titles, not revisions: the
        // library file `Show - S01E05 - A Proper Goodbye.mkv` is v1.
        assert_eq!(r("Show - S01E05 - A Proper Goodbye [WEB 1080p].mkv"), plain);
        assert_eq!(r("Show - S01E05 - The Repack Job.mkv"), plain);
        // Ordering is by version only.
        assert!(
            r("Show - 05v3.mkv").is_newer_than(r("Show.S01E05.REPACK.mkv")),
            "v3 beats a REPACK (v2)"
        );
        assert!(!r("Show - 05.mkv").is_newer_than(plain));
    }

    // ── Specials (Sonarr's Season 0) ──────────────────────────────────

    fn special_of(name: &str) -> Option<bool> {
        super::parse_episode_span(&name.to_lowercase()).map(|s| s.special)
    }

    #[test]
    fn special_marker_shapes() {
        // Marker then number.
        assert_eq!(
            special_of("[Group] Show - OVA 01 (BD 1080p).mkv"),
            Some(true)
        );
        assert_eq!(special_of("[Group] Show - SP01 (1080p).mkv"), Some(true));
        assert_eq!(
            special_of("[Group] Show - Special 2 [1080p].mkv"),
            Some(true)
        );
        assert_eq!(special_of("[Group] Show - OAD 01.mkv"), Some(true));
        assert_eq!(
            special_of("[Group] Show - OVA 01-02 (BD 1080p).mkv"),
            Some(true)
        );
        // Number then marker (Sonarr's shape).
        assert_eq!(special_of("[Group] Show - 01 OVA [1080p].mkv"), Some(true));
        assert_eq!(
            special_of("[Group] Show - 05 Special (BD 1080p).mkv"),
            Some(true)
        );
        // Our own Specials-folder naming.
        assert_eq!(special_of("Show - S00E01 - [BD 1080p].mkv"), Some(true));
        // Ordinary episodes stay ordinary.
        assert_eq!(special_of("[Group] Show - 01 (BD 1080p).mkv"), Some(false));
        assert_eq!(special_of("Show - S01E05 - Title.mkv"), Some(false));
        // An episode title that starts with the word is not a marker,
        // even with a number after it.
        assert_eq!(
            special_of("Show - S01E05 - Special Training Arc [WEB 1080p].mkv"),
            Some(false)
        );
        assert_eq!(
            special_of("[Group] Show - 05 - Special Delivery.mkv"),
            Some(false)
        );
        assert_eq!(
            special_of("Show - S01E05 - Special 2 [1080p].mkv"),
            Some(false)
        );
        // A bracketed `SP` is a subtitle-track tag, not a special.
        assert_eq!(special_of("[Group] Show - 01 [1080p][SP].mkv"), Some(false));
        assert_eq!(
            special_of("[Group] Show - 07 (1080p) (SP).mkv"),
            Some(false)
        );
        // A series whose title starts with the word keeps its name.
        assert_eq!(
            special_of("[Group] Special A - 01 (1080p).mkv"),
            Some(false)
        );
        assert_eq!(special_of("[Group] Special A - S01E01.mkv"), Some(false));
        // Underscores read as spaces.
        assert_eq!(special_of("[Group]_Show_-_OVA_01_[1080p].mkv"), Some(true));
    }

    #[test]
    fn special_release_titles_without_a_number_are_specials_too() {
        use super::is_special_release;
        assert!(is_special_release("[Group] Show - OVA (BD 1080p)"));
        assert!(is_special_release("[Group] Show [OVA] [BD 1080p]"));
        assert!(is_special_release("[Group] Show - SP (1080p)"));
        assert!(is_special_release("[Group] Show - OVA 01 (1080p)"));
        assert!(!is_special_release("[Group] Show - 01 (1080p)"));
        assert!(!is_special_release("[Group] Show - 01 [1080p][SP]"));
        assert!(!is_special_release("[Group] Special A - 01 (1080p)"));
        assert!(!is_special_release("[Group] Show Season 2 Batch (1080p)"));
    }

    #[test]
    fn tv_formats() {
        use super::is_tv_format;
        assert!(is_tv_format("TV"));
        assert!(is_tv_format("tv_short"));
        for f in ["OVA", "ONA", "SPECIAL", "MOVIE", "MUSIC", ""] {
            assert!(!is_tv_format(f), "{f}");
        }
    }

    #[test]
    fn scanner_keeps_specials_apart_by_place_not_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("Show");
        std::fs::create_dir_all(series.join("Season 01")).unwrap();
        std::fs::create_dir_all(series.join("Specials")).unwrap();
        for rel in [
            "Season 01/Show - S01E01 - A.mkv",
            "Season 01/Show - S01E02 - B.mkv",
            // Season 0 and the Specials folder are specials ...
            "Specials/Show - S00E01 - [BD 1080p].mkv",
            "Specials/Show - 03.mkv",
            // ... a name marker on its own is not: an OVA-format series
            // is named this way and its files are its episodes.
            "Show - OVA 04.mkv",
        ] {
            std::fs::write(series.join(rel), b"x").unwrap();
        }
        let root = dir.path().to_str().unwrap();
        let (episodes, specials) = super::scan_series_folder_split(root, "Show");
        let mut eps: Vec<i32> = episodes.iter().map(|f| f.episode_number).collect();
        eps.sort_unstable();
        assert_eq!(eps, vec![1, 2, 4]);
        assert!(episodes.iter().all(|f| !f.is_special));
        assert_eq!(specials.len(), 2);
        assert!(specials.iter().all(|f| f.is_special));
        assert!(super::path_names_specials(std::path::Path::new(
            "pack/Specials/Show - 01.mkv"
        )));
        assert!(super::path_names_specials(std::path::Path::new(
            "SPECIALS/x.mkv"
        )));
        assert!(!super::path_names_specials(std::path::Path::new(
            "Specials.mkv"
        )));
        assert!(!super::path_names_specials(std::path::Path::new(
            "Season 01/Show - S01E01.mkv"
        )));
    }

    // ── Multi-episode spans ──────────────────────────────────────────

    fn span(name: &str) -> Option<(Option<i32>, i32, i32)> {
        super::parse_episode_span(&name.to_lowercase()).map(|s| (s.season, s.first, s.last))
    }

    #[test]
    fn span_sxxexx_tails() {
        assert_eq!(span("Title - S01E05-E06.mkv"), Some((Some(1), 5, 6)));
        assert_eq!(span("Title - S01E05E06.mkv"), Some((Some(1), 5, 6)));
        assert_eq!(span("Title - S01E05-06.mkv"), Some((Some(1), 5, 6)));
        assert_eq!(
            span("Title.S01E10-E12.1080p.BluRay.x265-smol.mkv"),
            Some((Some(1), 10, 12))
        );
        assert_eq!(
            span("Title - S01E05-E06v2 [1080p].mkv"),
            Some((Some(1), 5, 6))
        );
        // Sonarr's extend / duplicate styles: the last number ends the span.
        assert_eq!(span("Title - S01E01-02-03.mkv"), Some((Some(1), 1, 3)));
        assert_eq!(span("Title - S01E01E02E03.mkv"), Some((Some(1), 1, 3)));
        assert_eq!(
            span("Title - S01E01-E02-E03 - Title.mkv"),
            Some((Some(1), 1, 3))
        );
        assert_eq!(
            span("[Group] Title - 01-02-03 [1080p].mkv"),
            Some((None, 1, 3))
        );
        assert_eq!(span("Title E01-E02-E03.mkv"), Some((None, 1, 3)));
        // A run that breaks the shape rules is still no range.
        assert_eq!(span("Title - S01E01-02-1080.mkv"), Some((Some(1), 1, 1)));
        assert_eq!(span("[Group] Title - 01-02-2019 [1080p].mkv"), None);
    }

    #[test]
    fn an_extras_word_in_an_episode_title_keeps_the_episode() {
        // Ryokan's own default template puts the episode title last.
        assert_eq!(
            span("Show - S01E05 - Happy Ending.mkv"),
            Some((Some(1), 5, 5))
        );
        assert_eq!(
            span("Show - S01E05 - The Secret Menu.mkv"),
            Some((Some(1), 5, 5))
        );
        assert_eq!(
            span("Show - S01E03 - The Ending.mkv"),
            Some((Some(1), 3, 3))
        );
        assert_eq!(
            span("Today's Menu for the Emiya Family - S01E05 - Title.mkv"),
            Some((Some(1), 5, 5))
        );
        // A label is still an extra.
        assert_eq!(span("[Group] Show - NCOP [1080p].mkv"), None);
        assert_eq!(span("[Group] Show - 12 - Preview [1080p].mkv"), None);
        // A BD menu.
        assert_eq!(span("[Group] Show Menu 01 [BD].mkv"), None);
        // `Opening Theme`, `Ending Song`, `Preview Clip` are labels.
        assert_eq!(span("Show Opening Theme 01.mkv"), None);
        assert_eq!(span("[G] Show Ending Song 02 [BD].mkv"), None);
        assert_eq!(span("Show - 01 Opening Theme.mkv"), None);
    }

    #[test]
    fn a_decimal_in_an_episode_title_is_no_half_episode() {
        assert_eq!(
            span("Show - S01E05 - Chapter 7.5.mkv"),
            Some((Some(1), 5, 5))
        );
        assert_eq!(span("[Group] Show - 07.5 [1080p].mkv"), None);
    }

    #[test]
    fn a_one_digit_nxn_running_into_the_name_is_the_name() {
        assert_eq!(span("[Group] 3x3 Eyes - 05 [DVD].mkv"), Some((None, 5, 5)));
        assert_eq!(span("3x3 Eyes - S01E05 - Title.mkv"), Some((Some(1), 5, 5)));
        assert_eq!(
            span("Series - 2x4 - New Car Smell.mkv"),
            Some((Some(2), 4, 4))
        );
    }

    #[test]
    fn a_padded_title_number_before_the_dash_leaves_the_dash_episode() {
        assert_eq!(span("[Group] Show 02 - 05 [1080p].mkv"), Some((None, 5, 5)));
        assert_eq!(span("Cyborg 009 - 012 - Title.mkv"), Some((None, 12, 12)));
        assert_eq!(span("Cyborg 009 - 12 - Title.mkv"), Some((None, 12, 12)));
    }

    #[test]
    fn a_season_marker_or_title_special_leaves_the_residual_dash() {
        assert_eq!(
            span("[Group] Show S2 - 05 The Beginning.mkv"),
            Some((None, 5, 5))
        );
        assert_eq!(span("Show Part 2 - 05 Title.mkv"), Some((None, 5, 5)));
        assert_eq!(
            span("[Group] Attack on Titan OAD - 01 The Title.mkv"),
            Some((None, 1, 1))
        );
        assert_eq!(span("Show S2 - 05 PROPER.mkv"), Some((None, 5, 5)));
        // A dotted season folder still names no episode.
        assert_eq!(span("30.Series.Season.04.HDTV.XviD-DIMENSION.mkv"), None);
    }

    #[test]
    fn a_number_before_an_episode_title_dash_is_final() {
        assert_eq!(
            span("[Group] Show 05 - Ghost 13 [1080p].mkv"),
            Some((None, 5, 5))
        );
        assert_eq!(span("Show 03 - Title 4 - Coda.mkv"), Some((None, 3, 3)));
        // Only `H.264` / `x.265` are codecs.
        assert_eq!(span("After.War.Gundam.X.05.1080p.mkv"), Some((None, 5, 5)));
    }

    #[test]
    fn the_last_bare_number_before_metadata_is_the_episode() {
        assert_eq!(span("Show 99 (extra) 12 (1080p).mkv"), Some((None, 12, 12)));
        assert_eq!(
            span("[Group] Cyborg 009 (2001) 05 [DVD].mkv"),
            Some((None, 5, 5))
        );
        assert_eq!(
            span("[Group] Show 2 (2023) - 05 The Title.mkv"),
            Some((None, 5, 5))
        );
        assert_eq!(
            span("[HnY] Beyblade X 136 - The 88th Prince v2.mkv"),
            Some((None, 136, 136))
        );
    }

    /// A name ending in its own number, a bracketed year, then the episode
    /// and nothing else (a real BD rip's files, and the way many kept
    /// libraries are named): the episode is the number after the year.
    #[test]
    fn the_number_after_a_bracketed_year_ending_the_name_is_the_episode() {
        assert_eq!(span("Cyborg 009 (1979) 31.mkv"), Some((None, 31, 31)));
        assert_eq!(span("Golgo 13 (2008) 14.mkv"), Some((None, 14, 14)));
        assert_eq!(span("Golgo_13_(2008)_14.mkv"), Some((None, 14, 14)));
        assert_eq!(span("Eyeshield 21 (2005) 001.mkv"), Some((None, 1, 1)));
        assert_eq!(span("Kaiju No. 8 (2024) 01.mkv"), Some((None, 1, 1)));
    }

    #[test]
    fn glued_and_titled_dash_shapes() {
        assert_eq!(
            span("[Group] Show Episode05 [1080p].mkv"),
            Some((None, 5, 5))
        );
        assert_eq!(span("Show - 05-06 The Title.mkv"), Some((None, 5, 6)));
        assert_eq!(span("Show - 1-5 - 07 Title.mkv"), Some((None, 7, 7)));
        let ova = super::parse_episode_span("show ova-01.mkv").expect("a special");
        assert!(ova.special && ova.first == 1);
    }

    #[test]
    fn span_dash_slot_tails() {
        // A real release, with and without the Japanese parenthetical whose
        // `# 5 - 6` must not supply E05.
        assert_eq!(
            span("[SakuraCircle] Saimin Seishidou - 05-06 (OVA催眠性指導 # 5 - 6).mkv"),
            Some((None, 5, 6))
        );
        assert_eq!(
            span("[Group] Saimin Seishidou - 05-06 (DVD 720x480 h264 AAC) [ABCD1234].mkv"),
            Some((None, 5, 6))
        );
        assert_eq!(
            span("[Group] Title - 01-02 [1080p].mkv"),
            Some((None, 1, 2))
        );
        assert_eq!(
            span("[Group] Title - 10-12 [1080p].mkv"),
            Some((None, 10, 12))
        );
        assert_eq!(
            span("[Group] Title - 05-06v2 [1080p].mkv"),
            Some((None, 5, 6))
        );
        assert_eq!(
            span("[Group] Title - 05~06 [1080p].mkv"),
            Some((None, 5, 6))
        );
        assert_eq!(
            span("[Group] Title_-_05-06_[1080p].mkv"),
            Some((None, 5, 6))
        );
    }

    #[test]
    fn span_e_prefix_episode_word_and_ova_tails() {
        assert_eq!(span("Title E05-E06 [1080p].mkv"), Some((None, 5, 6)));
        assert_eq!(span("Title Ep05-06 [1080p].mkv"), Some((None, 5, 6)));
        assert_eq!(span("Title Episode 05-06.mkv"), Some((None, 5, 6)));
        // Unpadded single digits are not a range; the Episode branch has
        // no follow-set, so the first number stands.
        assert_eq!(span("Title Episode 5-6.mkv"), Some((None, 5, 5)));
        assert_eq!(span("Title - OVA 01-02.mkv"), Some((None, 1, 2)));
    }

    #[test]
    fn span_single_files_are_unchanged() {
        assert_eq!(
            span("[Group] Title - 05 (1080p) [ABCD1234].mkv"),
            Some((None, 5, 5))
        );
        assert_eq!(span("Title.S01E06.1080p.mkv"), Some((Some(1), 6, 6)));
        // The scalar parser reports the first episode of a span.
        assert_eq!(parse("Title - S01E05-E06.mkv"), Some((Some(1), 5)));
        assert_eq!(parse("[Group] Title - 05-06 [1080p].mkv"), Some((None, 5)));
    }

    #[test]
    fn span_rejects_spaced_and_unpadded_pairs() {
        // Whitespace around the dash is never a range: the dash slot reads
        // its own number.
        assert_eq!(span("Title 5 - 6.mkv"), Some((None, 6, 6)));
        assert_eq!(
            span("[Group] Title - 05 - 06 [1080p].mkv"),
            Some((None, 5, 5))
        );
        // A single-digit number on either side is not a range; SxxExx
        // has no follow-set, so the branch still fires with the first.
        assert_eq!(span("Title - S01E5-10.mkv"), Some((Some(1), 5, 5)));
        assert_eq!(span("Title - S01E5-6.mkv"), Some((Some(1), 5, 5)));
        // In the dash slot the same pair leaves the branch as it was:
        // nothing else in the name parses.
        assert_eq!(span("[Group] Title - 5-10 [1080p].mkv"), None);
        // Reversed pairs are not ranges.
        assert_eq!(span("[Group] Title - 06-05 [1080p].mkv"), None);
        assert_eq!(span("Title - S01E06-E05.mkv"), Some((Some(1), 6, 6)));
    }

    #[test]
    fn span_rejects_non_episode_digit_pairs() {
        // Resolution glued to the tail.
        assert_eq!(span("Title - S01E05-1080p.mkv"), Some((Some(1), 5, 5)));
        // A pack range in parentheses beside a real episode marker.
        assert_eq!(
            span("[Group] Title (01-12) [BD] - 05.mkv"),
            Some((None, 5, 5))
        );
        // A digit pair inside the episode title.
        assert_eq!(
            span("[Group] Title - 03 - 1-2 Punch [1080p].mkv"),
            Some((None, 3, 3))
        );
        // Longer than `MAX_FILE_SPAN` is not a file span.
        assert_eq!(span("[Group] Title - 01-24 [BD 1080p].mkv"), None);
        assert_eq!(span("[Group] Title - 01-12 [BD 1080p].mkv"), None);
        assert_eq!(
            span("[Group] Title - 01-06 [BD 1080p].mkv"),
            Some((None, 1, 6))
        );
        assert_eq!(span("Title - S01E01-E24.mkv"), Some((Some(1), 1, 1)));
        assert_eq!(span("Title - S01E01-E12.mkv"), Some((Some(1), 1, 1)));
        // The half-episode guard still wins.
        assert_eq!(span("Title - 07.5 [1080p].mkv"), None);
        // Years beside the episode.
        assert_eq!(
            span("Title - 05 (2019-2020) [1080p].mkv"),
            Some((None, 5, 5))
        );
    }

    #[test]
    fn span_rescans_after_a_rejected_tail() {
        // A digit pair in the first dash slot that fails the shape rules
        // must not hide the real episode marker after it: the scan
        // restarts inside the rejected number, not after the match.
        assert_eq!(
            span("[Group] Show - 1-2 Punch - 05 [1080p].mkv"),
            Some((None, 5, 5))
        );
        assert_eq!(
            span("Show - 2019-2020 - 05 [1080p].mkv"),
            Some((None, 5, 5))
        );
        assert_eq!(
            span("[Group] Show - 1-5 - 07 [1080p].mkv"),
            Some((None, 7, 7))
        );
        assert_eq!(span("Show - 2024-01-15 - 05.mkv"), Some((None, 5, 5)));
        assert_eq!(span("Show - 5-10 - 07 - Title.mkv"), Some((None, 7, 7)));
        assert_eq!(span("Show E1-2 - 07.mkv"), Some((None, 7, 7)));
        // A year pair beside a real range leaves the range alone.
        assert_eq!(
            span("Title - 05-06 (2019-2020) [1080p].mkv"),
            Some((None, 5, 6))
        );
    }

    #[test]
    fn span_helpers() {
        let s = super::EpisodeSpan {
            season: Some(1),
            first: 5,
            last: 6,
            special: false,
            marked_season: None,
        };
        assert!(s.is_multi());
        assert_eq!(s.count(), 2);
        assert_eq!(s.episodes().collect::<Vec<_>>(), vec![5, 6]);
        assert_eq!(s.label(), "E05-E06");
        assert_eq!(super::EpisodeSpan::single(None, 7).label(), "E07");
    }
}
