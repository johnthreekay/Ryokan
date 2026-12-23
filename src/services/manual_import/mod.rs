//! Manual import for existing libraries.
//!
//! The wizard at `/library/import` walks a folder the user already has
//! ([`walk`]), reads each file's series and episode ([`parse`]), matches
//! every series to AniList ([`matching`]), and shows a per-series preview
//! ([`preview`]) the user corrects before anything is written. Decisions
//! live in an in-memory [`ImportSession`] ([`session`]).
//!
//! This module runs the background preview job under a `ProgressRegistry`
//! handle (the page polls the same id) and the re-search and re-pick steps
//! the review's controls call.
//!
//! Once AniList has answered, matching is by id: the parsed title only
//! seeds the search, and a library series is found by `anilist_id` /
//! `mal_id`, never by title.
//!
//! Only [`import`] changes the library, and only from a confirmed `Ready`
//! session.

pub mod browse;
pub mod import;
pub mod mapping;
pub mod matching;
pub mod parse;
pub mod preview;
pub mod replace;
pub mod session;
pub mod specials;
pub mod walk;

pub use import::{GroupReport, ImportOptions, ImportReport};
pub use session::ImportSessionStore;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use futures_util::{FutureExt, StreamExt, stream};
use sqlx::SqlitePool;

use crate::AppState;
use crate::models::{config, episode_tags, log::LogCategory, series};
use crate::services::anilist::{self, AnimeEntry};
use crate::services::post_processing::{self, single_entry};
use crate::services::release_title::{self, ExtraNumber, SeriesAnchors};
use crate::services::source::{self, ClassificationResult, WebKind};
use crate::services::{library_add, library_root, logger, media, own_season, progress};

/// AniList lookups in flight at once during matching. Every call still
/// goes through the AniList throttle; this only stops a large library
/// queuing all its requests at once.
pub const MATCH_CONCURRENCY: usize = 4;

/// How many next-best candidates the preview offers per series.
pub const MAX_ALTERNATIVES: usize = 4;

/// The monitor choice an imported series gets unless the review says
/// otherwise: Future Episodes, so importing a library does not start
/// downloads for everything it is missing.
pub const DEFAULT_MONITOR: &str = "future";

/// How files reach the media root (`post_processing::do_file_op` modes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImportMode {
    /// Default. Seed-safe: the original stays for the client. Falls
    /// back to copy across filesystems (the preview warns).
    Hardlink,
    Copy,
    Move,
}

impl ImportMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hardlink" => Some(Self::Hardlink),
            "copy" => Some(Self::Copy),
            "move" => Some(Self::Move),
            _ => None,
        }
    }

    /// The `do_file_op` mode string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hardlink => "hardlink",
            Self::Copy => "copy",
            Self::Move => "move",
        }
    }

    /// "hardlinked" / "copied" / "moved", for text about the finished action.
    pub fn past_tense(self) -> &'static str {
        match self {
            Self::Hardlink => "hardlinked",
            Self::Copy => "copied",
            Self::Move => "moved",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    Scanning,
    Ready,
    Importing,
    /// The import job finished (or was cancelled part-way).
    Done(Box<ImportReport>),
    /// The scan ended with an error. A sentence for the page.
    ScanFailed(String),
    /// The import did, or was refused.
    ImportFailed(String),
}

/// One video file under the walk root, as parsed.
#[derive(Clone, Debug)]
pub struct CandidateFile {
    pub path: PathBuf,
    /// Relative to the walk root, forward slashes.
    pub rel_path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub parsed_title: Option<String>,
    pub title_source: parse::TitleSource,
    pub season: Option<i32>,
    /// The first (usually only) episode the file holds, after any
    /// renumbering.
    pub episode: Option<i32>,
    /// How many episodes the file holds: 1 usually, 2 for `S01E05-E06`.
    pub episode_count: i32,
    /// See `parse::ParsedFile::special`. Read anew for each pick by
    /// [`reread_with_pick`].
    pub special: bool,
    /// See `parse::ParsedFile::special_by_place`. Settled anew for each
    /// pick by [`specials::settle`].
    pub special_by_place: bool,
    pub year: Option<i32>,
    pub group: Option<String>,
    /// Classification label from the file name alone (`BD-1080p`,
    /// `Unknown`). The import step runs the full ffprobe pipeline.
    pub quality_label: String,
    /// Unticked in the preview means "leave this file alone".
    pub selected: bool,
    /// The match the scan unticked the file for ([`untick_unsure`],
    /// [`untick_a_weak_mal_match`], `mapping::untick_unplaced`), dropped
    /// once the user ticks or unticks it by hand.
    pub unticked_for: Option<Unticked>,
    /// The episode number as parsed, when `episode` was renumbered.
    pub source_episode: Option<i32>,
}

/// A match that left a file out, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unticked {
    /// The entry's id.
    pub entry: i64,
    pub why: Doubt,
}

/// Why the scan unticked a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doubt {
    /// Its number is higher than the entry has episodes.
    PastTheEnd,
    /// A group whose match is sure holds the episode.
    SurerFile,
    /// It can be an episode of the season before or after.
    WhichSeason,
    /// The match itself is one to check.
    Match,
}

impl Doubt {
    /// The line on the file's row.
    pub fn reason(self) -> &'static str {
        match self {
            Self::PastTheEnd => "Past the last episode.",
            Self::SurerFile => "A surer file has this episode.",
            Self::WhichSeason => "May be from another season.",
            Self::Match => "Check the match first.",
        }
    }
}

impl CandidateFile {
    /// Tick or untick the file as the user asked.
    pub fn set_selected(&mut self, selected: bool) {
        self.selected = selected;
        self.unticked_for = None;
    }

    /// Untick the file because of its match with `entry`. Another pick
    /// ticks it again (`store_group`).
    fn untick_for(&mut self, entry: &AnimeEntry, why: Doubt) {
        self.selected = false;
        self.unticked_for = Some(Unticked {
            entry: entry.id,
            why,
        });
    }

    /// Every episode number the file holds.
    pub fn episodes(&self) -> std::ops::Range<i32> {
        match self.episode {
            Some(first) => first..first + self.episode_count.max(1),
            None => 0..0,
        }
    }

    /// Whether the file goes to the Specials folder of the series `entry`,
    /// its number being no episode's. A special of a TV series does, and
    /// for any other format one kept as a special, since there a marker in
    /// the name alone is the series' own (`OVA 01`). An entry called the
    /// show's specials (`Lord of Mysteries Specials`) has them as its
    /// episodes.
    pub fn is_special_of(&self, entry: &AnimeEntry) -> bool {
        self.special && media::is_tv_format(&entry.format)
            || self.special_by_place && !matching::is_the_specials(entry)
    }
}

/// What Ryokan already holds for one episode of a matched series.
#[derive(Clone, Debug)]
pub struct ExistingTag {
    pub quality_label: String,
    /// The grab's release title, read for the revision (`v2`) on disk.
    pub release_title: String,
    /// `grabbed` (download in flight) / `completed` / `failed`.
    pub state: String,
    pub manual_override: bool,
    pub classification: ClassificationResult,
}

/// The library row a group resolved to.
#[derive(Clone, Debug)]
pub struct ExistingSeries {
    pub id: i64,
    pub anilist_id: i64,
    /// Display title in the preferred language.
    pub title: String,
    /// The stored titles and premiere year, so the preview's season folder
    /// renders from the same `SeriesNames` the import builds.
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub season_year: Option<i32>,
    pub episodes: Option<i32>,
    pub folder_name: String,
    pub tags: HashMap<i32, ExistingTag>,
    /// What importing each better file does with the library's, by the
    /// file's path ([`replace::decide_all`]).
    pub replaces: HashMap<PathBuf, replace::Replacement>,
}

impl ExistingSeries {
    /// The episodes with a quality on record for a file on disk.
    pub fn on_record(&self) -> HashSet<i32> {
        self.tags
            .iter()
            .filter(|(_, t)| t.state == "completed")
            .map(|(ep, _)| *ep)
            .collect()
    }
}

/// Files that parsed to the same series title (and season).
#[derive(Clone, Debug)]
pub struct SeriesGroup {
    pub key: String,
    pub parsed_title: String,
    /// Season the files carry, when 2 or more (season 1 and none are the
    /// same to AniList's naming).
    pub season: Option<i32>,
    /// Season the files carry, season 1 included, as TMDB or TVDB counts
    /// it (`mapping`). `None` when they carry none.
    pub tmdb_season: Option<i32>,
    pub year: Option<i32>,
    /// Current search string: `build_query(...)` until the re-search box
    /// replaces it.
    pub query: String,
    pub files: Vec<CandidateFile>,
    /// Ranked candidates, best first.
    pub candidates: Vec<AnimeEntry>,
    /// Index into `candidates`. `None` when nothing matched (or the
    /// user picked "none of these").
    pub pick: Option<usize>,
    /// A person chose `pick`. Its files are then the series' whatever their
    /// names say (`episode_tags::record_picked_by_hand`).
    pub picked_by_hand: bool,
    pub low_confidence: bool,
    pub search_error: Option<String>,
    pub skipped: bool,
    pub existing: Option<ExistingSeries>,
    /// Set once the TMDB-mapping or sequel-chain resolver shaped the group,
    /// so the other leaves it alone. A hand pick clears it.
    pub resolved_by_id: bool,
    /// How a resolver shaped this group (diagnostic; not rendered).
    pub mapping_note: Option<String>,
    /// Results of the picker's last live search, so a "Use" click can
    /// promote one into `candidates` without a second lookup.
    pub search_results: Vec<AnimeEntry>,
    /// The monitor choice (a `MonitorMode` slug, or `SYNC_CHOICE`) for a
    /// series the import creates. A series already in the library keeps
    /// its monitoring.
    pub monitor: String,
}

impl SeriesGroup {
    pub fn picked(&self) -> Option<&AnimeEntry> {
        self.pick.and_then(|i| self.candidates.get(i))
    }

    /// The title as the files have it, with the `(TV)` that tells the show
    /// from another of the name. `parsed_title` is what is searched.
    pub fn name(&self) -> String {
        match show_note(self) {
            Some(note) => format!("{} {note}", self.parsed_title),
            None => self.parsed_title.clone(),
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size_bytes).sum()
    }

    /// Candidates other than the pick, in rank order, capped at
    /// [`MAX_ALTERNATIVES`]. `(index, entry)` so the picker can post
    /// the index back.
    pub fn alternatives(&self) -> Vec<(usize, &AnimeEntry)> {
        self.candidates
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != self.pick)
            .take(MAX_ALTERNATIVES)
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct ImportSession {
    pub id: String,
    pub created_at: Instant,
    pub last_touched: Instant,
    /// The path as typed.
    pub root: PathBuf,
    /// The path as walked (canonicalized when it resolved).
    pub walked_root: PathBuf,
    pub mode: ImportMode,
    pub follow_symlinks: bool,
    pub include_hidden: bool,
    pub status: SessionStatus,
    pub stats: walk::WalkStats,
    /// The source and the media root are on different filesystems or mounts,
    /// so hardlink mode would copy (a preview warning). `None` when unknown.
    pub cross_fs: Option<bool>,
    /// Files with no title hint from the filename or any folder.
    pub unmatched_files: Vec<CandidateFile>,
    pub groups: Vec<SeriesGroup>,
    /// Set by Cancel while an import runs; the job checks it between
    /// files. Shared through the `Arc`, so every clone sees it.
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The monitor choice the review's bar shows: what "Apply to
    /// selected" last applied, `DEFAULT_MONITOR` until then.
    pub monitor_default: String,
}

impl ImportSession {
    pub fn new(
        id: String,
        root: PathBuf,
        mode: ImportMode,
        follow_symlinks: bool,
        include_hidden: bool,
    ) -> Self {
        let now = Instant::now();
        Self {
            id,
            created_at: now,
            last_touched: now,
            walked_root: root.clone(),
            root,
            mode,
            follow_symlinks,
            include_hidden,
            status: SessionStatus::Scanning,
            stats: walk::WalkStats::default(),
            cross_fs: None,
            unmatched_files: Vec::new(),
            groups: Vec::new(),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            monitor_default: DEFAULT_MONITOR.to_string(),
        }
    }
}

/// Register the session as `Scanning`, bind a progress handle to its id,
/// and run the preview job in the background. The wizard page polls
/// `/api/progress/{id}`.
pub async fn start_preview(state: &AppState, session: ImportSession) {
    let id = session.id.clone();
    session::insert(&state.import_sessions, session);
    let handle = state.progress.register(id.clone()).await;
    let state = state.clone();
    tokio::spawn(async move {
        // Boxed with owned args: `catch_unwind` over a borrowing `async fn`
        // trips a higher-ranked `Send` inference error.
        let fut: std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>> =
            Box::pin(run_preview(state.clone(), id.clone()));
        let result = progress::scope(
            handle.clone(),
            std::panic::AssertUnwindSafe(fut).catch_unwind(),
        )
        .await;
        let outcome: Result<(), String> = match result {
            Ok(r) => r,
            Err(_) => Err("The scan crashed. See the server log.".to_string()),
        };
        if let Err(msg) = outcome {
            session::update(&state.import_sessions, &id, |s| {
                s.status = SessionStatus::ScanFailed(msg.clone());
            });
            logger::warn(
                &state.db,
                LogCategory::Library,
                "Manual import preview failed",
                &msg,
            )
            .await;
            handle
                .emit("error", "error", "Scan failed", Some(msg), true)
                .await;
        }
    });
}

/// The preview pipeline, run under the progress scope.
async fn run_preview(state: AppState, id: String) -> Result<(), String> {
    let state = &state;
    let id = id.as_str();
    let Some(session) = session::get(&state.import_sessions, id) else {
        return Err("The preview has expired.".to_string());
    };
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| format!("Settings could not be read: {e}"))?
        .unwrap_or_default();

    progress::emit(
        "walk",
        "info",
        "Scanning folders",
        Some(session.root.display().to_string()),
        false,
    )
    .await;

    let mut opts = walk::WalkOptions::new(session.root.clone());
    opts.follow_symlinks = session.follow_symlinks;
    opts.include_hidden = session.include_hidden;
    if !cfg.media_root.trim().is_empty() {
        opts.excludes.push(PathBuf::from(cfg.media_root.trim()));
    }
    if !cfg.recycle_bin_path.trim().is_empty() {
        opts.excludes
            .push(PathBuf::from(cfg.recycle_bin_path.trim()));
    }
    let walked = walk::walk(opts).await?;
    let stats = walked.stats.clone();
    let walked_root = walked.root.clone();
    if !walked.not_utf8.is_empty() {
        let names: Vec<String> = walked
            .not_utf8
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        logger::warn(
            &state.db,
            LogCategory::Library,
            &format!(
                "Library Import left out {} file{} whose name is not valid UTF-8",
                stats.skipped_not_utf8,
                if stats.skipped_not_utf8 == 1 { "" } else { "s" },
            ),
            &format!(
                "root={}; rename them and scan again: {}",
                walked_root.display(),
                names.join(", ")
            ),
        )
        .await;
    }
    progress::emit(
        "walk",
        "info",
        "Reading filenames",
        Some(format!(
            "{} video file{} in {} folder{}",
            stats.files,
            if stats.files == 1 { "" } else { "s" },
            stats.dirs,
            if stats.dirs == 1 { "" } else { "s" },
        )),
        false,
    )
    .await;

    // CPU-only, but 50k parses add up: keep it off the runtime threads.
    let (mut groups, unmatched) = tokio::task::spawn_blocking(move || {
        let root = walked.root;
        group_files(
            walked
                .files
                .into_iter()
                .map(|f| candidate_from_raw(&root, f))
                .collect(),
        )
    })
    .await
    .map_err(|e| format!("The file names could not be read: {e}"))?;
    progress::emit(
        "match",
        "info",
        "Matching series",
        Some(format!("0 of {}", groups.len())),
        false,
    )
    .await;
    // The scanning page's Cancel discards the session. Stop searching
    // then, rather than spend the shared AniList budget on a dead scan.
    let discarded = || !session::exists(&state.import_sessions, id);
    anilist::patiently(match_groups(&state.db, &mut groups, &discarded)).await;
    if discarded() {
        scan_canceled(state, &session.root).await;
        return Ok(());
    }
    resolve_existing_all(&state.db, &mut groups).await;
    for g in &mut groups {
        mapping::doubt_a_mal_match(g);
    }
    let sure = sure_episodes(&groups);
    for g in &mut groups {
        untick_unsure(g, &sure);
    }

    let cross_fs = if cfg.media_root.trim().is_empty() {
        None
    } else {
        crate::services::recycle::same_filesystem(&walked_root, Path::new(cfg.media_root.trim()))
            .map(|same| !same)
    };

    let group_count = groups.len();
    let file_count = stats.files;
    let unmatched_count = unmatched.len();
    let stored = session::update(&state.import_sessions, id, |s| {
        s.walked_root = walked_root;
        s.stats = stats;
        s.cross_fs = cross_fs;
        s.groups = groups;
        s.unmatched_files = unmatched;
        s.status = SessionStatus::Ready;
    });
    if stored.is_none() {
        scan_canceled(state, &session.root).await;
        return Ok(());
    }

    logger::info(
        &state.db,
        LogCategory::Library,
        "Manual import preview ready",
        &format!(
            "root={}, files={}, groups={}, unmatched_files={}",
            session.root.display(),
            file_count,
            group_count,
            unmatched_count
        ),
    )
    .await;
    progress::emit(
        "done",
        "success",
        "Preview ready",
        Some(format!(
            "{} series, {} file{}",
            group_count,
            file_count,
            if file_count == 1 { "" } else { "s" }
        )),
        true,
    )
    .await;
    Ok(())
}

/// A scan whose session was discarded while it ran: a cancel, not a
/// failure. A running session is never evicted (`session::evict`), so
/// one that is gone was discarded by the user.
async fn scan_canceled(state: &AppState, root: &Path) {
    logger::info(
        &state.db,
        LogCategory::Library,
        "Manual import scan canceled",
        &format!("root={}", root.display()),
    )
    .await;
}

fn candidate_from_raw(root: &Path, f: walk::RawFile) -> CandidateFile {
    let parsed = parse::parse_file_under(root, &f.rel_path);
    let file_name = f
        .rel_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    let quality_label = source::classify_release_sync(&file_name, None).label();
    CandidateFile {
        path: f.path,
        rel_path: f.rel_path.to_string_lossy().replace('\\', "/"),
        file_name,
        size_bytes: f.size_bytes,
        parsed_title: parsed.title,
        title_source: parsed.title_source,
        season: parsed.season,
        episode: parsed.episode,
        episode_count: parsed.episode_count,
        special: parsed.special,
        special_by_place: parsed.special_by_place,
        year: parsed.year,
        group: parsed.group,
        quality_label,
        selected: true,
        unticked_for: None,
        source_episode: None,
    }
}

/// Bucket files by series name and season, groups sorted by title. Names
/// that differ only by punctuation, by the show's year or by a `(TV)` are
/// groups of their own, which [`join_spellings`] puts together again when one
/// series is behind them. Files with no title hint come back separately.
pub fn group_files(files: Vec<CandidateFile>) -> (Vec<SeriesGroup>, Vec<CandidateFile>) {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, SeriesGroup> = HashMap::new();
    let mut unmatched = Vec::new();
    let years = folder_years(&files);
    for mut f in files {
        let Some(title) = f.parsed_title.as_deref() else {
            unmatched.push(f);
            continue;
        };
        let rel_path = Path::new(&f.rel_path);
        let title = parse::spelled_as_folder(rel_path, title);
        let year = parse::show_year(rel_path, &title).or_else(|| {
            let (folder, _) = parse::series_folder(rel_path, &title)?;
            *years.get(folder)?
        });
        let season = f.season.filter(|s| *s > 1);
        let mut key = matching::group_key(&title, season);
        let marks = matching::title_marks(&title);
        if !marks.is_empty() {
            key.push_str(&format!("|{}", marks.concat()));
        }
        if let Some(y) = year {
            key.push_str(&format!("|{y}"));
            f.year = year;
        }
        // The file's own or its folder's, not one beside it: a series often has
        // its `(Movie)` in the same folder.
        if let Some(note) = parse::show_note(rel_path, &title) {
            key.push_str(&format!("|{}", matching::normalize_title(&note)));
        }
        let g = by_key.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            SeriesGroup {
                key,
                query: matching::build_query(&title, season),
                parsed_title: title,
                season,
                tmdb_season: None,
                year: None,
                files: Vec::new(),
                candidates: Vec::new(),
                pick: None,
                picked_by_hand: false,
                low_confidence: false,
                search_error: None,
                skipped: false,
                existing: None,
                resolved_by_id: false,
                mapping_note: None,
                search_results: Vec::new(),
                monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
            }
        });
        g.files.push(f);
    }
    let mut groups: Vec<SeriesGroup> = order
        .into_iter()
        .filter_map(|k| by_key.remove(&k))
        .collect();
    groups.iter_mut().for_each(settle_files);
    groups.sort_by_key(|g| (g.parsed_title.to_lowercase(), g.season.unwrap_or(1), g.year));
    (groups, unmatched)
}

/// The show's year each series folder's files agree on, for a file beside
/// them that does not repeat it. `None` where they name several.
fn folder_years(files: &[CandidateFile]) -> HashMap<PathBuf, Option<i32>> {
    let mut years: HashMap<PathBuf, Option<i32>> = HashMap::new();
    for f in files {
        let rel_path = Path::new(&f.rel_path);
        if let Some(title) = f.parsed_title.as_deref()
            && let Some(year) = parse::show_year(rel_path, title)
            && let Some((folder, _)) = parse::series_folder(rel_path, title)
        {
            years
                .entry(folder.to_path_buf())
                .and_modify(|y| *y = y.filter(|y| *y == year))
                .or_insert(Some(year));
        }
    }
    years
}

/// The year the group's files give the show, as opposed to one that turned
/// up in an episode's title.
fn show_year(g: &SeriesGroup) -> Option<i32> {
    g.files
        .iter()
        .find_map(|f| parse::show_year(Path::new(&f.rel_path), &g.parsed_title))
}

/// The `(TV)` or `(1985 Movie)` the group's files have behind the title.
fn show_note(g: &SeriesGroup) -> Option<String> {
    g.files
        .iter()
        .find_map(|f| parse::show_note(Path::new(&f.rel_path), &g.parsed_title))
}

/// Whether the group's own `(TV)` or `(1985 Movie)` says it is not `entry`. A
/// later season is left out: TMDB files an OVA as one.
fn is_unlike_its_note(g: &SeriesGroup, entry: &AnimeEntry) -> bool {
    g.season.is_none() && show_note(g).is_some_and(|note| matching::is_unlike_note(&note, entry))
}

/// What a group reads off all its files together, and their order.
fn settle_files(g: &mut SeriesGroup) {
    // Majority year across the files, if any carried one.
    let mut counts: HashMap<i32, usize> = HashMap::new();
    for y in g.files.iter().filter_map(|f| f.year) {
        *counts.entry(y).or_default() += 1;
    }
    g.year = counts
        .into_iter()
        .max_by_key(|(y, c)| (*c, -*y))
        .map(|(y, _)| y);
    // Majority parsed season, season 1 included, for the TMDB
    // mapping (`season` folds 1 into none). Season 0 never
    // counts: one `S00E01` would send every episode of a seasonless
    // folder through TMDB's Specials numbering.
    let mut seasons: HashMap<i32, usize> = HashMap::new();
    for sn in g.files.iter().filter_map(|f| f.season).filter(|sn| *sn > 0) {
        *seasons.entry(sn).or_default() += 1;
    }
    g.tmdb_season = seasons
        .into_iter()
        .max_by_key(|(sn, c)| (*c, -*sn))
        .map(|(sn, _)| sn);
    g.files.sort_by(|a, b| {
        a.season
            .unwrap_or(1)
            .cmp(&b.season.unwrap_or(1))
            .then(
                a.episode
                    .unwrap_or(i32::MAX)
                    .cmp(&b.episode.unwrap_or(i32::MAX)),
            )
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
}

/// Whether two groups are one title and season, spelled two ways, that the
/// search gave the same entry.
///
/// Not for a later season when the years differ: `Hunter x Hunter season 2`
/// has one answer for both shows, and the season mapping still asks for each
/// by its year.
fn same_match(a: &SeriesGroup, b: &SeriesGroup) -> bool {
    a.key != b.key
        && (a.season.is_none() || show_year(a) == show_year(b))
        && matching::group_key(&a.parsed_title, a.season)
            == matching::group_key(&b.parsed_title, b.season)
        && a.picked().is_some()
        && a.picked().map(|e| e.id) == b.picked().map(|e| e.id)
}

/// Whether `g`'s own name says it is not the entry it shares with `other`.
/// By its punctuation: the entry has none like it, and `other` has the
/// entry's spelling or a third one. By its `(TV)`, which neither `other` nor
/// the entry has. By its year: neither `other`'s nor the entry's. Or `other`
/// gives a year, `g` none, and the search knows a second show of the name.
fn is_another_series(g: &SeriesGroup, other: &SeriesGroup) -> bool {
    let Some(entry) = g.picked() else {
        return false;
    };
    let marks = matching::title_marks(&g.parsed_title);
    let others = matching::title_marks(&other.parsed_title);
    if matching::marked_unlike(&g.parsed_title, entry)
        && (matching::named_exactly(&other.parsed_title, entry)
            || !others.is_empty() && others != marks)
    {
        return true;
    }
    if is_unlike_its_note(g, entry) && show_note(g) != show_note(other) {
        return true;
    }
    match (show_year(g), show_year(other)) {
        (Some(year), Some(others)) => {
            !matching::same_year(year, others)
                && entry
                    .season_year
                    .is_none_or(|y| !matching::same_year(year, y))
        }
        (None, Some(_)) => matching::has_namesake(&g.parsed_title, entry, &g.candidates),
        _ => false,
    }
}

/// Put the spellings of one series back in one group (`Haikyuu` beside
/// `Haikyuu!!`, `Naruto (2002)` beside `Naruto`), now that the search has
/// named the entry behind each. A group that is another series although the
/// search found no other entry for it stays apart and unticked: its files
/// would take the episodes of the series that is.
fn join_spellings(groups: Vec<SeriesGroup>) -> Vec<SeriesGroup> {
    let strays: Vec<bool> = groups
        .iter()
        .map(|g| {
            groups
                .iter()
                .any(|other| same_match(g, other) && is_another_series(g, other))
        })
        .collect();
    let mut out: Vec<SeriesGroup> = Vec::with_capacity(groups.len());
    for (mut g, stray) in groups.into_iter().zip(strays) {
        if stray {
            g.low_confidence = true;
            g.skipped = true;
            out.push(g);
            continue;
        }
        match out.iter_mut().find(|o| !o.skipped && same_match(o, &g)) {
            Some(kept) => {
                if g.files.len() > kept.files.len() {
                    std::mem::swap(kept, &mut g);
                }
                kept.files.append(&mut g.files);
                settle_files(kept);
            }
            None => out.push(g),
        }
    }
    out
}

/// The first of `query` and, `with_fallbacks`, its
/// [`matching::fallback_queries`] that finds something, with what it found.
/// `query` itself when none does. An error ends it, rather than spend more
/// of the budget.
async fn first_answer(
    title: &str,
    query: &str,
    with_fallbacks: bool,
) -> Result<(String, Vec<AnimeEntry>), String> {
    let mut queries = vec![query.to_string()];
    if with_fallbacks {
        queries.extend(matching::fallback_queries(title, query));
    }
    for q in queries {
        let hits = anilist::search_anime(&q).await?;
        if !hits.is_empty() {
            return Ok((q, hits));
        }
    }
    Ok((query.to_string(), Vec::new()))
}

/// `hits` in the order they fit the group's files, of `season`.
fn ranked(group: &SeriesGroup, season: Option<i32>, hits: Vec<AnimeEntry>) -> Vec<AnimeEntry> {
    let input = matching::RankInput {
        title: &group.parsed_title,
        season,
        year: group.year,
        file_count: group.files.len(),
    };
    matching::rank_noted(&input, show_note(group).as_deref(), hits)
}

/// Search and rank one group. A failed search leaves `candidates` empty
/// and sets `search_error`, so the preview can say why.
///
/// `with_fallbacks` (the automatic pass) retries an empty result with
/// [`matching::fallback_queries`] and reads a franchise's bare name as the
/// show ([`matching::put_the_show_first`]); a typed query is searched as
/// typed. The query that produced the hits becomes `group.query`.
pub async fn search_and_rank(group: &mut SeriesGroup, with_fallbacks: bool) {
    group.search_error = None;
    match first_answer(&group.parsed_title, &group.query, with_fallbacks).await {
        Ok((query, hits)) => {
            group.query = query;
            group.candidates = ranked(group, group.season, hits);
            // A `(TV)` that found its entry says which of them it is.
            let told = show_note(group)
                .zip(group.candidates.first())
                .is_some_and(|(note, e)| matching::is_noted(&group.parsed_title, &note, e));
            if with_fallbacks && !told {
                let input = matching::RankInput {
                    title: &group.parsed_title,
                    season: group.season,
                    year: group.year,
                    file_count: group.files.len(),
                };
                let numbered = group.files.iter().any(|f| f.episode.is_some());
                matching::put_the_show_first(&input, numbered, &mut group.candidates);
            }
            group.pick = if group.candidates.is_empty() {
                None
            } else {
                Some(0)
            };
            // Judge confidence against what was searched: after a user
            // re-search the parsed title is stale.
            group.low_confidence = group.picked().is_some_and(|e| {
                matching::is_low_confidence(&group.query, e)
                    || (with_fallbacks && matching::lacks_stated_season(&group.parsed_title, e))
            });
        }
        Err(e) => {
            group.candidates.clear();
            group.pick = None;
            group.low_confidence = false;
            group.search_error = Some(e);
        }
    }
}

/// Run the searches at [`MATCH_CONCURRENCY`], reporting progress per
/// title. The groups of one title go through together, since
/// [`join_spellings`] compares what the search found for each. They move
/// through the stream by value (an `async` block over `&mut` trips a
/// higher-ranked lifetime error under `buffer_unordered`) and are put back
/// in order afterwards.
///
/// Once `canceled` says yes, groups not yet started come back unsearched.
pub async fn match_groups(
    db: &SqlitePool,
    groups: &mut Vec<SeriesGroup>,
    canceled: &(dyn Fn() -> bool + Sync),
) {
    let total = groups.len();
    let mut titles: Vec<Vec<SeriesGroup>> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for g in std::mem::take(groups) {
        let title = matching::normalize_title(&g.parsed_title);
        let i = *at.entry(title).or_insert_with(|| {
            titles.push(Vec::new());
            titles.len() - 1
        });
        titles[i].push(g);
    }
    let mut results = stream::iter(titles.into_iter().enumerate())
        .map(|(i, of_title)| async move {
            let size = of_title.len();
            let mut searched = Vec::with_capacity(size);
            let mut left = of_title.into_iter();
            while let Some(mut g) = left.next() {
                if canceled() {
                    searched.push(g);
                    searched.extend(left);
                    return (i, size, searched);
                }
                search_and_rank(&mut g, true).await;
                for mut g in split_off_marked_names(g)
                    .into_iter()
                    .flat_map(split_off_numbered_names)
                {
                    reread_with_pick(&mut g).await;
                    searched.push(g);
                }
            }
            // The resolvers may split a group into several.
            let mut resolved = Vec::new();
            for g in mapping::apply_season_mapping(db, join_spellings(searched)).await {
                resolved.extend(mapping::apply_absolute_numbering(g).await);
            }
            // After the resolvers, which vouch for what they map: a
            // resolved season says nothing about a subtitle no name holds.
            for g in &mut resolved {
                let took_it = take_the_only_file(g);
                g.low_confidence |= names_do_not_fit(g)
                    || took_it
                        && g.picked()
                            .is_some_and(|e| matching::says_more(&g.parsed_title, e))
                    || is_named_over_a_bracket(g)
                    || g.picked().is_some_and(|e| is_unlike_its_note(g, e));
                untick_a_weak_mal_match(g);
                g.low_confidence |= mapping::runs_past_the_end(g);
            }
            (i, size, resolved)
        })
        .buffer_unordered(MATCH_CONCURRENCY);
    let mut done = 0;
    let mut finished: Vec<(usize, Vec<SeriesGroup>)> = Vec::new();
    while let Some((i, size, resolved)) = results.next().await {
        done += size;
        finished.push((i, resolved));
        progress::emit(
            "match",
            "info",
            "Matching series",
            Some(format!("{done} of {total}")),
            false,
        )
        .await;
    }
    finished.sort_by_key(|(i, _)| *i);
    *groups = finished.into_iter().flat_map(|(_, gs)| gs).collect();
}

/// Give the files that name another candidate by a number behind a `#` a
/// group of their own, matched to it. `release_title` ends a title there,
/// since the number mostly is the episode's, so `Marginal #4 - 05` is searched
/// as "Marginal", and another show can come first.
///
/// The number is the name's where a candidate is called so and the path has
/// that name in full (`MARGINAL #4 the Animation - S01E04`). A name that ends
/// in the number, or that the path has less of, needs a file with another
/// number for its episode, and no file with another one behind the `#`:
/// `Show #12 - S01E12` is an episode, whatever a film is called. A special
/// goes along, and its own number says nothing.
fn split_off_marked_names(mut g: SeriesGroup) -> Vec<SeriesGroup> {
    let (Some(pick), None) = (g.pick, g.season) else {
        return vec![g];
    };
    let title = g.parsed_title.clone();
    // From the file, or the folder its title is read from.
    let number_in = |f: &CandidateFile| {
        let own = |name| parse::number_after_title(name, &title).map(|own| own.number.to_string());
        f.rel_path.rsplit('/').find_map(own)
    };
    let other_number = |f: &CandidateFile| {
        if f.special || f.special_by_place {
            return None;
        }
        let own = parse::number_after_title(&f.file_name, &title)?;
        let span = media::parse_episode_span(&own.cut_out().to_lowercase())?;
        (own.number.parse() != Ok(span.first)).then_some(span.first)
    };
    let mut numbers: Vec<String> = g.files.iter().filter_map(number_in).collect();
    numbers.sort_unstable();
    numbers.dedup();
    if numbers.is_empty() {
        return vec![g];
    }

    let only_one = numbers.len() == 1;
    let mut named = Vec::new();
    for number in numbers {
        let bare = format!("{title} #{number}");
        let (files, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut g.files)
            .into_iter()
            .partition(|f| number_in(f).as_ref() == Some(&number));
        let is_in_a_path = |name: &str| {
            let name = format!(" {} ", matching::normalize_title(name));
            files
                .iter()
                .any(|f| format!(" {} ", matching::normalize_title(&f.rel_path)).contains(&name))
        };
        let is_no_episode = |entry: &AnimeEntry| {
            only_one
                && files
                    .iter()
                    .filter_map(other_number)
                    .any(|n| entry.episodes.is_none_or(|count| n <= count))
        };
        let called: Vec<(usize, &str)> = g
            .candidates
            .iter()
            .enumerate()
            .flat_map(|(at, entry)| matching::title_slots(entry).map(move |name| (at, name)))
            .filter(|(_, name)| {
                parse::number_after_title(name, &title).is_some_and(|own| own.number == number)
            })
            .collect();
        let found = called
            .iter()
            .find(|(_, name)| !matching::same_name(name, &bare) && is_in_a_path(name))
            .map(|(at, name)| (*at, name.to_string()))
            .or_else(|| {
                let (at, _) = called
                    .iter()
                    .find(|(at, _)| is_no_episode(&g.candidates[*at]))?;
                Some((*at, bare))
            })
            .filter(|(at, _)| *at != pick);
        g.files = rest;
        match found {
            Some((at, name)) => named.push((at, name, files)),
            None => g.files.extend(files),
        }
    }

    let mut out: Vec<SeriesGroup> = named
        .into_iter()
        .map(|(at, name, files)| SeriesGroup {
            key: matching::group_key(&name, None),
            query: name.clone(),
            parsed_title: name,
            files,
            pick: Some(at),
            picked_by_hand: false,
            low_confidence: false,
            ..g.clone()
        })
        .collect();
    if !g.files.is_empty() {
        out.insert(0, g);
    }
    out.iter_mut().for_each(settle_files);
    out
}

/// Give each file whose bare number ends another candidate's name a group of
/// its own, matched to that candidate. `Jujutsu Kaisen 0 (2021).mkv` is the
/// film of that name, but its title is read as "Jujutsu Kaisen" with a 0
/// that could be an episode, and the search puts the TV series first.
///
/// Only a film or another one-episode entry takes files this way, and only
/// one called exactly that. A number beside others in the same folder is
/// counting episodes (`Show 1.mkv`, `Show 2.mkv`), and so is any under a
/// season. A lone 0 that is no candidate's is flagged and unticked: a series
/// has an episode 0 far less often than a name ends in one. The same goes for
/// a lone `#0`.
fn split_off_numbered_names(mut g: SeriesGroup) -> Vec<SeriesGroup> {
    let Some(pick) = g.pick else {
        return vec![g];
    };
    let folder = |f: &CandidateFile| {
        let path = f.rel_path.rsplit_once('/');
        path.map_or(String::new(), |(folder, _)| folder.to_string())
    };
    // `Show #0`, where no file has another number behind the `#`.
    let marked = |f: &CandidateFile| {
        parse::number_after_title(&f.file_name, &g.parsed_title)
            .map(|own| (own.number == "0", own.cut_out().to_lowercase()))
    };
    let only_zeros = g.files.iter().filter_map(marked).all(|(zero, _)| zero);
    let is_marked_zero = |f: &CandidateFile| {
        only_zeros && marked(f).is_some_and(|(_, rest)| media::parse_episode_span(&rest).is_none())
    };
    let bare: Vec<(String, Option<i32>)> = g
        .files
        .iter()
        .map(|f| {
            let title = release_title::parse(&f.file_name);
            let number = if is_marked_zero(f) {
                Some(0)
            } else {
                title.ambiguous_number.filter(|_| title.episodes.is_none())
            };
            let number = number.filter(|_| f.season.is_none() && !f.special);
            (folder(f), number)
        })
        .collect();
    let alone = |at: usize| {
        bare.iter()
            .all(|(folder, n)| *folder != bare[at].0 || n.is_none() || *n == bare[at].1)
    };

    let mut named: Vec<(usize, i32, Vec<CandidateFile>)> = Vec::new();
    let mut rest: Vec<CandidateFile> = Vec::new();
    let entry = g.candidates[pick].clone();
    let mut a_lone_zero = false;
    for (at, mut f) in std::mem::take(&mut g.files).into_iter().enumerate() {
        let Some(number) = bare[at].1.filter(|_| alone(at)) else {
            rest.push(f);
            continue;
        };
        let name = format!("{} {number}", g.parsed_title);
        let called = g.candidates.iter().position(|c| {
            (c.format == "MOVIE" || c.episodes == Some(1))
                && matching::is_called(&name, matching::title_slots(c))
        });
        match called {
            Some(called) if called != pick => {
                match named.iter_mut().find(|(c, _, _)| *c == called) {
                    Some((_, _, files)) => files.push(f),
                    None => named.push((called, number, vec![f])),
                }
            }
            _ => {
                let reads_zero = number == 0
                    && span_for(&f, &entry, &entry_anchors(&entry))
                        .is_some_and(|span| span.first == 0);
                if reads_zero {
                    a_lone_zero = true;
                    f.untick_for(&entry, Doubt::Match);
                }
                rest.push(f);
            }
        }
    }

    let mut out = Vec::new();
    for (called, number, files) in named {
        let title = format!("{} {number}", g.parsed_title);
        out.push(SeriesGroup {
            key: matching::group_key(&title, None),
            query: title.clone(),
            parsed_title: title,
            season: None,
            tmdb_season: None,
            year: files.iter().find_map(|f| f.year),
            files,
            pick: Some(called),
            picked_by_hand: false,
            low_confidence: false,
            ..g.clone()
        });
    }
    if !rest.is_empty() {
        g.files = rest;
        g.low_confidence |= a_lone_zero;
        out.insert(0, g);
    }
    out
}

/// The one video of a group matched to a film or another one-episode entry,
/// when its name says nothing against being that: `Movie Title (2010).mkv`
/// has no number to go by. A season, an extra, a commentary, a half episode
/// and a special of the entry say so. Extras beside the video don't count.
fn the_only_file(g: &SeriesGroup) -> Option<usize> {
    let entry = g
        .picked()
        .filter(|e| single_entry::one_slot(&e.format, e.episodes))?;
    let anchors = entry_anchors(entry);
    let mut videos = g.files.iter().enumerate().filter(|(_, f)| {
        !media::path_names_extras(&f.rel_path)
            && !post_processing::name_is_an_extra(&f.rel_path, &anchors)
    });
    let (at, f) = videos.next().filter(|_| videos.next().is_none())?;
    let name = release_title::parse(&f.file_name);
    let is_something_else = span_for(f, entry, &anchors).is_some()
        || name.half_episode
        || !name.seasons.numbers.is_empty()
        || f.season.is_some_and(|n| n > 1)
        || name.names_only_an_extra()
        || name.extra_number(&anchors) != ExtraNumber::No
        || media::names_a_commentary(&f.file_name)
        || f.is_special_of(entry);
    (!is_something_else).then_some(at)
}

/// The episodes a file's name says, for `entry`, which `anchors` name. A
/// number that `entry` has behind a `#` in its own name is none:
/// `Marginal#4 - 07 Title` is episode 7.
fn span_for(
    f: &CandidateFile,
    entry: &AnimeEntry,
    anchors: &SeriesAnchors,
) -> Option<media::EpisodeSpan> {
    let without_its_number = matching::title_slots(entry)
        .find_map(|name| parse::without_number_of(&f.file_name, name))
        .map(|name| Path::new(&f.rel_path).with_file_name(name));
    let rel_path = without_its_number
        .as_deref()
        .map_or(f.rel_path.as_str().into(), Path::to_string_lossy);
    media::parse_file_path_for(&rel_path, anchors)
}

/// Make [`the_only_file`] the entry's one episode. Says whether there is one.
fn take_the_only_file(g: &mut SeriesGroup) -> bool {
    let Some(at) = the_only_file(g) else {
        return false;
    };
    g.files[at].episode = Some(1);
    g.files[at].episode_count = 1;
    true
}

/// Whether a group's files name something its pick's names do not hold: a
/// part of the title, or an extras label before the number. The label
/// alone is a TV entry's extra for certain ([`reread_with_pick`]); another
/// entry may be the extras themselves, so there it is only a doubt. A
/// movie is left out, since `Movie 1` is what files call one.
fn names_do_not_fit(g: &SeriesGroup) -> bool {
    let Some(entry) = g.picked() else {
        return false;
    };
    let mut numbered = g.files.iter().filter(|f| f.episode.is_some()).peekable();
    if numbered.peek().is_none() {
        return false;
    }
    let anchors = entry_anchors(entry);
    matching::names_something_else(&g.parsed_title, entry)
        || !entry.format.eq_ignore_ascii_case("MOVIE")
            && numbered.any(|f| {
                !f.is_special_of(entry)
                    && release_title::parse(&f.file_name).extra_number(&anchors) != ExtraNumber::No
            })
}

/// Untick the files of a flagged match from the MAL fallback. No resolver
/// checks one, so where the names leave it in doubt nothing else vouches for
/// it, and an import would make the wrong series.
///
/// Numbers past the last episode are no such doubt: only those files are
/// unticked ([`mapping::doubt_a_mal_match`]). An unticked row imports nothing
/// as it is, and ticking it has to be enough to take its files.
fn untick_a_weak_mal_match(g: &mut SeriesGroup) {
    let weak = g
        .picked()
        .filter(|e| e.id <= 0 && g.low_confidence && !g.skipped);
    if let Some(entry) = weak.cloned() {
        for f in &mut g.files {
            f.untick_for(&entry, Doubt::Match);
        }
    }
}

/// Whether a group's files have no more for a name than a folder above a
/// bracket that could be the name ([`parse::ParsedFile::over_bracket`]).
fn is_named_over_a_bracket(g: &SeriesGroup) -> bool {
    g.pick.is_some()
        && !g.files.is_empty()
        && g.files
            .iter()
            .all(|f| parse::parse_file(Path::new(&f.rel_path)).over_bracket)
}

fn entry_anchors(entry: &AnimeEntry) -> SeriesAnchors {
    SeriesAnchors::new(&[
        entry.title_romaji.as_str(),
        entry.title_english.as_str(),
        entry.title_native.as_str(),
    ])
    .with_specials_as_episodes(!media::is_tv_format(&entry.format))
}

/// Whether a group may be wrong about whose episodes its files are: its
/// match is one to check, or it is part of a season reached through the
/// sequel chain ([`mapping::is_part_of_a_run`]).
fn is_unsure(g: &SeriesGroup) -> bool {
    g.low_confidence || mapping::is_part_of_a_run(g)
}

/// Every episode, by entry id, that a group whose match is sure holds.
fn sure_episodes(groups: &[SeriesGroup]) -> HashSet<(i64, i32)> {
    groups
        .iter()
        .filter(|g| !is_unsure(g))
        .filter_map(|g| g.picked().map(|e| (g, e)))
        .flat_map(|(g, e)| {
            g.files
                .iter()
                .filter(|f| !f.is_special_of(e))
                .flat_map(CandidateFile::episodes)
                .map(|n| (e.id, n))
        })
        .collect()
}

/// Untick the files of an unsure match that would take an episode from a
/// file the library holds or from one in a group whose match is sure, and
/// flag the card. A wrong match may add a stray file, but it never removes
/// a real one unless the user ticks it.
///
/// A file that is the entry's only for being the one there
/// ([`take_the_only_file`]) has nothing but the match to say so, and waits
/// with it.
fn untick_unsure(g: &mut SeriesGroup, sure: &HashSet<(i64, i32)>) {
    if !is_unsure(g) {
        return;
    }
    let Some(entry) = g.picked().cloned() else {
        return;
    };
    let taken = the_only_file(g).filter(|_| g.low_confidence);
    let doubt = if g.low_confidence {
        Doubt::Match
    } else {
        Doubt::WhichSeason
    };
    let files = g.files.iter_mut().enumerate();
    for (at, f) in files.filter(|(_, f)| !f.is_special_of(&entry)) {
        let is_held = f.episodes().any(|n| sure.contains(&(entry.id, n)));
        if is_held || taken == Some(at) || preview::would_replace(f, g.existing.as_ref()) {
            g.low_confidence = true;
            // One the user unticked stays theirs.
            if f.selected {
                f.untick_for(&entry, if is_held { Doubt::SurerFile } else { doubt });
            }
        }
    }
}

/// Read each file's episode again for the group's current pick: a number
/// in the series' own name is no episode (`Mob Psycho 100 (BD).mkv`), and
/// after the name a bare number is. A disc extra's number (`Show -
/// Interview 4.mkv`) is none either, and only the name can tell it from a
/// show called that. So can only the name tell the marker of a TV series'
/// special (`Show OAD - 08`) from the end of a show's own name. With no pick
/// the plain reading returns. Whether a file in a specials folder is a
/// special depends on the pick too.
async fn reread_with_pick(g: &mut SeriesGroup) {
    let entry = g.picked().cloned();
    let anchors = entry.as_ref().map(entry_anchors);
    for f in &mut g.files {
        let Some(plain) = media::parse_file_path(&f.rel_path) else {
            // The last pick may have taken it as its only one.
            f.episode = None;
            continue;
        };
        let read = match entry.as_ref().zip(anchors.as_ref()) {
            Some((entry, anchors)) => span_for(f, entry, anchors).filter(|_| {
                release_title::parse(&f.file_name).extra_number(anchors) != ExtraNumber::Certain
            }),
            None => Some(plain),
        };
        f.episode = read.map(|s| s.first);
        f.episode_count = read.map_or(1, |s| s.count());
        f.special =
            read.unwrap_or(plain).special || media::path_names_specials(Path::new(&f.rel_path));
    }
    specials::settle(g).await;
}

/// Snapshot of a tracked series' episode tags, for the merge preview.
/// `title` follows `config.title_language`, not `series.title`.
async fn existing_from_row(db: &SqlitePool, row: &series::Series) -> ExistingSeries {
    let pref = crate::services::library_link::title_language(db).await;
    let title = crate::services::nfo::title_for_preference(row, &pref);
    let mut tags = episode_tags::get_for_series(db, row.id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(ep, t)| {
            let classification = source::classification_from_stored_full(
                &t.source,
                &t.resolution,
                t.is_remux,
                t.is_bdmv,
                WebKind::from_str(&t.web_kind),
                t.classification_confidence,
                t.needs_review,
                &t.classification_evidence,
            );
            (
                ep,
                ExistingTag {
                    quality_label: t.quality_tag,
                    release_title: t.release_title,
                    state: t.state,
                    manual_override: t.manual_override,
                    classification,
                },
            )
        })
        .collect();
    drop_pins_with_no_file(db, row, &mut tags).await;
    ExistingSeries {
        id: row.id,
        title_romaji: row.title_romaji.clone(),
        title_english: row.title_english.clone(),
        title_native: row.title_native.clone(),
        season_year: row.season_year,
        episodes: row.episodes,
        anilist_id: row.anilist_id,
        title,
        folder_name: row.folder_name.clone(),
        tags,
        replaces: HashMap::new(),
    }
}

/// Leave out the pins of episodes with no file on disk. A quality set by
/// hand stays when its file is deleted, for the file that comes next, but
/// until one does it is not a file the library holds. Asked of the disk,
/// not of the tag's state, which a restored or re-imported file leaves
/// blank. A library or a folder that can't be read shows nothing, and its
/// pins hold.
async fn drop_pins_with_no_file(
    db: &SqlitePool,
    row: &series::Series,
    tags: &mut HashMap<i32, ExistingTag>,
) {
    if !tags.values().any(|t| t.manual_override) {
        return;
    }
    let Some(cfg) = config::get_config(db).await.ok().flatten() else {
        return;
    };
    let on_disk = own_season::read_files(
        db,
        row.id,
        i64::from(row.episodes.unwrap_or(0)),
        media::scan_series_folder(&cfg.media_root, &row.folder_name).await,
    )
    .await
    .present_episodes();
    let gone = |ep: &i32, t: &ExistingTag| t.manual_override && !on_disk.contains(ep);
    if !tags.iter().any(|(ep, t)| gone(ep, t)) {
        return;
    }
    let folder =
        (!row.folder_name.is_empty()).then(|| Path::new(&cfg.media_root).join(&row.folder_name));
    if !library_root::media_root_is_there(db, &cfg).await
        || !post_processing::folder_is_known(&cfg.media_root, folder.as_deref()).await
    {
        return;
    }
    // A grab leaves a pinned row as it is, so the row does not say that one
    // is under way.
    let downloading = episode_tags::downloading_episodes(db, row.id).await;
    tags.retain(|ep, t| {
        if !gone(ep, t) {
            return true;
        }
        t.manual_override = false;
        t.quality_label = String::new();
        t.state = "grabbed".to_string();
        downloading.contains(ep)
    });
}

/// Library row for the group's current pick: by AniList id, and by MAL id
/// only between a MAL-fallback entry and one row, since AniList splits some
/// MAL entries in two. Never by title.
pub async fn resolve_existing(db: &SqlitePool, group: &mut SeriesGroup) {
    let Some(entry) = group.picked().cloned() else {
        group.existing = None;
        return;
    };
    let row = series::get_by_anilist_id(db, entry.id).await.ok().flatten();
    resolve_to(db, group, &entry, row).await;
}

/// Set the group's library row: `row`, the one with the pick's own id, else
/// the one its MAL id names. When that names several, which of them the
/// files are is not known, and the group is left for the user to match.
async fn resolve_to(
    db: &SqlitePool,
    group: &mut SeriesGroup,
    entry: &AnimeEntry,
    row: Option<series::Series>,
) {
    group.existing = None;
    let row = match (row, entry.id_mal) {
        (Some(row), _) => Some(row),
        (None, Some(mal)) if entry.id > 0 => library_add::mal_row_for_entry(db, entry.id, mal)
            .await
            .ok()
            .flatten(),
        (None, Some(mal)) => {
            let mut rows = series::get_all_by_mal_id(db, mal).await.unwrap_or_default();
            if rows.len() > 1 {
                leave_between(group, rows);
                return;
            }
            rows.pop()
        }
        (None, None) => None,
    };
    if let Some(row) = row {
        let mut existing = existing_from_row(db, &row).await;
        existing.replaces = replace::decide_all(db, &row, &group.files, &existing).await;
        group.existing = Some(existing);
    }
}

/// Take back a match from the MAL fallback that is several library series,
/// and offer those instead. Even a hand pick of the MAL entry does not say
/// which one, and the import would add to the oldest.
fn leave_between(group: &mut SeriesGroup, rows: Vec<series::Series>) {
    let count = rows.len();
    let taken = group.pick.take();
    let ids: HashSet<i64> = rows.iter().map(|row| row.anilist_id).collect();
    let others = std::mem::take(&mut group.candidates)
        .into_iter()
        .enumerate()
        .filter(|(at, e)| Some(*at) != taken && !ids.contains(&e.id))
        .map(|(_, e)| e);
    group.candidates = rows.into_iter().map(entry_from_row).chain(others).collect();
    group.low_confidence = false;
    group.search_error = Some(format!(
        "AniList did not answer, and MyAnimeList has one entry for {count} series in your library. Pick the right one below, or scan again later."
    ));
}

/// A library series as a match to pick.
fn entry_from_row(row: series::Series) -> AnimeEntry {
    AnimeEntry {
        id: row.anilist_id,
        id_mal: row.mal_id,
        status_display: String::new(),
        title_romaji: row.title_romaji,
        title_english: row.title_english,
        title_native: row.title_native,
        cover_url: row.cover_url,
        format: row.format,
        status: row.status,
        episodes: row.episodes,
        season_year: row.season_year,
        source: "anilist".to_string(),
        average_score: None,
    }
}

/// Batch variant for the initial preview: one `IN (...)` lookup for every
/// picked AniList id, then the MAL fallback for the misses.
pub async fn resolve_existing_all(db: &SqlitePool, groups: &mut [SeriesGroup]) {
    let ids: Vec<i64> = groups
        .iter()
        .filter_map(|g| g.picked().map(|e| e.id))
        .collect();
    let by_al = series::get_by_anilist_ids(db, &ids)
        .await
        .unwrap_or_default();
    for g in groups.iter_mut() {
        let Some(entry) = g.picked().cloned() else {
            g.existing = None;
            continue;
        };
        // A lookup, not a `remove`: two groups can pick the same entry
        // (a `Season 01` folder and a loose file of one show).
        let row = by_al.get(&entry.id).cloned();
        resolve_to(db, g, &entry, row).await;
    }
}

/// One group of a live session, cloned out for an action to work on.
/// Says which of the two lookups missed.
fn group_or_err(state: &AppState, session_id: &str, idx: usize) -> Result<SeriesGroup, String> {
    let session = session::get(&state.import_sessions, session_id)
        .ok_or_else(|| "Preview session not found".to_string())?;
    session
        .groups
        .get(idx)
        .cloned()
        .ok_or_else(|| "Unknown series in this preview".to_string())
}

/// Undo resolver renumbering on a group's files: a hand pick overrides
/// the resolvers, so the numbers start from the names again.
fn revert_renumbering(group: &mut SeriesGroup) {
    for f in &mut group.files {
        if let Some(src) = f.source_episode.take() {
            f.episode = Some(src);
        }
    }
    group.resolved_by_id = false;
    group.mapping_note = None;
}

/// Write a re-resolved group back into its slot, keeping the slot's
/// current per-file ticks: a checkbox toggled while the action awaited a
/// provider must survive. Only the ticks carry over; copying the files
/// whole would undo a renumbering revert.
///
/// The ticks the scan took for a match are off only while its match is the
/// pick: another one brings them back, less those it is unsure of itself.
fn store_group(
    state: &AppState,
    session_id: &str,
    idx: usize,
    mut group: SeriesGroup,
) -> Result<(), String> {
    session::update(&state.import_sessions, session_id, |s| {
        let Some(slot) = s.groups.get_mut(idx) else {
            return Err("Unknown series in this preview".to_string());
        };
        let pick = group.picked().map(|e| e.id);
        let new_pick = pick != slot.picked().map(|e| e.id);
        for (f, current) in group.files.iter_mut().zip(slot.files.iter()) {
            f.selected = current.selected;
            f.unticked_for = current.unticked_for;
            if let Some(unticked) = f.unticked_for {
                f.selected = Some(unticked.entry) != pick;
            }
        }
        *slot = group;
        if new_pick {
            let sure = sure_episodes(&s.groups);
            untick_unsure(&mut s.groups[idx], &sure);
        }
        Ok(())
    })
    .unwrap_or_else(|| Err("Preview session not found".to_string()))
}

/// The picker's live search: rank the hits for `query` against the group's
/// files and remember them so a pick can promote one. The current pick is
/// kept.
pub async fn live_search(
    state: &AppState,
    session_id: &str,
    idx: usize,
    query: &str,
) -> Result<Vec<AnimeEntry>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("Type a title to search for".to_string());
    }
    let group = group_or_err(state, session_id, idx)?;
    let hits = anilist::search_anime(query).await?;
    let ranked = ranked(&group, group.season, hits);
    session::update(&state.import_sessions, session_id, |s| {
        if let Some(slot) = s.groups.get_mut(idx) {
            slot.search_results = ranked.clone();
        }
    });
    Ok(ranked)
}

/// Pick a candidate by provider id (positive AniList, negative MAL):
/// from the ranked candidates, or promoted from the last live search.
/// A hand pick clears the resolver's renumbering and notes, and a later
/// season's numbers are read again as that entry's.
pub async fn pick_by_id(
    state: &AppState,
    session_id: &str,
    idx: usize,
    id: i64,
) -> Result<(), String> {
    let mut group = group_or_err(state, session_id, idx)?;
    let pick = match group.candidates.iter().position(|e| e.id == id) {
        Some(i) => i,
        None => {
            let Some(entry) = group.search_results.iter().find(|e| e.id == id).cloned() else {
                return Err("Unknown candidate".to_string());
            };
            group.candidates.push(entry);
            group.candidates.len() - 1
        }
    };
    group.pick = Some(pick);
    group.picked_by_hand = true;
    group.skipped = false;
    group.low_confidence = false;
    group.search_error = None;
    revert_renumbering(&mut group);
    reread_with_pick(&mut group).await;
    mapping::number_for_pick(&mut group).await;
    take_the_only_file(&mut group);
    resolve_existing(&state.db, &mut group).await;
    store_group(state, session_id, idx, group)
}

/// Re-search one group with a typed query and re-resolve the library row.
/// The search runs outside the store lock.
pub async fn research_group(
    state: &AppState,
    session_id: &str,
    idx: usize,
    query: &str,
) -> Result<(), String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("Type a title to search for".to_string());
    }
    let mut group = group_or_err(state, session_id, idx)?;
    group.query = query.to_string();
    group.skipped = false;
    revert_renumbering(&mut group);
    search_and_rank(&mut group, false).await;
    // The person named the show, where the hit is what they typed.
    group.picked_by_hand = group.pick.is_some() && !group.low_confidence;
    reread_with_pick(&mut group).await;
    mapping::number_for_pick(&mut group).await;
    take_the_only_file(&mut group);
    resolve_existing(&state.db, &mut group).await;
    mapping::doubt_a_mal_match(&mut group);
    store_group(state, session_id, idx, group)
}

/// Switch a group's pick to another ranked candidate (or `None` for
/// "none of these") and re-resolve the library row.
pub async fn pick_candidate(
    state: &AppState,
    session_id: &str,
    idx: usize,
    pick: Option<usize>,
) -> Result<(), String> {
    let mut group = group_or_err(state, session_id, idx)?;
    if let Some(p) = pick
        && p >= group.candidates.len()
    {
        return Err("Unknown candidate".to_string());
    }
    group.pick = pick;
    group.picked_by_hand = pick.is_some();
    group.skipped = false;
    group.low_confidence = false;
    group.search_error = None;
    revert_renumbering(&mut group);
    reread_with_pick(&mut group).await;
    mapping::number_for_pick(&mut group).await;
    take_the_only_file(&mut group);
    resolve_existing(&state.db, &mut group).await;
    store_group(state, session_id, idx, group)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cf(
        rel: &str,
        title: Option<&str>,
        season: Option<i32>,
        ep: Option<i32>,
        year: Option<i32>,
    ) -> CandidateFile {
        CandidateFile {
            path: PathBuf::from(rel),
            rel_path: rel.to_string(),
            file_name: Path::new(rel)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            size_bytes: 10,
            parsed_title: title.map(|t| t.to_string()),
            title_source: parse::TitleSource::Filename,
            season,
            episode: ep,
            year,
            group: None,
            quality_label: "Unknown".into(),
            selected: true,
            unticked_for: None,
            episode_count: 1,
            special: false,
            special_by_place: false,
            source_episode: None,
        }
    }

    #[tokio::test]
    async fn the_picked_series_name_vetoes_its_own_number() {
        let entry = AnimeEntry {
            id: 1,
            id_mal: None,
            title_romaji: "Mob Psycho 100".into(),
            title_english: "Mob Psycho 100".into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: Some(2016),
            source: "anilist".into(),
            average_score: None,
        };
        let mut g = SeriesGroup {
            key: "mob psycho 100".into(),
            parsed_title: "Mob Psycho 100".into(),
            season: None,
            tmdb_season: None,
            year: None,
            query: "Mob Psycho 100".into(),
            files: vec![
                cf(
                    "Mob/[G] Mob Psycho 100 (BD 1080p).mkv",
                    Some("Mob Psycho 100"),
                    None,
                    Some(100),
                    None,
                ),
                cf(
                    "Mob/[G] Mob Psycho 100 - 05 (BD 1080p).mkv",
                    Some("Mob Psycho 100"),
                    None,
                    Some(5),
                    None,
                ),
            ],
            candidates: vec![entry],
            pick: Some(0),
            picked_by_hand: false,
            low_confidence: false,
            search_error: None,
            skipped: false,
            existing: None,
            resolved_by_id: false,
            mapping_note: None,
            search_results: Vec::new(),
            monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
        };
        reread_with_pick(&mut g).await;
        assert_eq!(g.files[0].episode, None);
        assert_eq!(g.files[1].episode, Some(5));
        // "None of these": the plain reading comes back.
        g.pick = None;
        reread_with_pick(&mut g).await;
        assert_eq!(g.files[0].episode, Some(100));
        // Another pick whose names the file does not hold reads it plainly.
        let mut other = g.candidates[0].clone();
        other.title_romaji = "Something Else".into();
        other.title_english = String::new();
        g.candidates.push(other);
        g.pick = Some(1);
        reread_with_pick(&mut g).await;
        assert_eq!(g.files[0].episode, Some(100));
        assert_eq!(g.files[1].episode, Some(5));
    }

    fn tv(id: i64, title: &str) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: title.into(),
            title_english: title.into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: None,
            source: "anilist".into(),
            average_score: None,
        }
    }

    fn picked_group(title: &str, files: Vec<CandidateFile>, entry: AnimeEntry) -> SeriesGroup {
        let files = files
            .into_iter()
            .map(|mut f| {
                f.parsed_title = Some(title.to_string());
                f
            })
            .collect();
        let mut g = group_files(files).0.remove(0);
        g.candidates = vec![entry];
        g.pick = Some(0);
        g
    }

    #[tokio::test]
    async fn a_disc_extra_has_no_episode_until_an_entry_for_it_is_picked() {
        let mut g = picked_group(
            "Kakegurui Picture Drama",
            vec![cf(
                "Kakegurui Picture Drama 01.mkv",
                None,
                None,
                Some(1),
                None,
            )],
            tv(1, "Kakegurui"),
        );
        reread_with_pick(&mut g).await;
        assert_eq!(g.files[0].episode, None);
        g.candidates.push(tv(2, "Kakegurui Picture Drama"));
        g.pick = Some(1);
        reread_with_pick(&mut g).await;
        assert_eq!(g.files[0].episode, Some(1));
    }

    #[tokio::test]
    async fn a_marker_that_ends_the_shows_name_is_a_tv_series_special() {
        let special = async |file: &str, title: &str, name: &str, format: &str| {
            let mut entry = tv(1, name);
            entry.format = format.into();
            let mut g = picked_group(title, vec![cf(file, None, None, Some(8), None)], entry);
            reread_with_pick(&mut g).await;
            assert_eq!(g.files[0].episode, Some(8), "{file}");
            g.files[0].is_special_of(&g.candidates[0])
        };
        let oad = "[Erai-raws] Shingeki no Kyojin OAD - 08 END [1080p][Multiple Subtitle].mkv";
        let title = "Shingeki no Kyojin OAD";
        assert!(special(oad, title, "Shingeki no Kyojin", "TV").await);
        assert!(!special(oad, title, "Shingeki no Kyojin OVA", "OVA").await);
        // The show's own name.
        let show = "A Returner's Magic Should Be Special";
        let weekly = format!("[Group] {show} - 08 (1080p).mkv");
        assert!(!special(&weekly, show, show, "TV").await);
        // The folder says it, whatever the name does.
        let kept = "Show/Specials/Show - 08.mkv";
        assert!(special(kept, "Show", "Show", "TV").await);
    }

    #[tokio::test]
    async fn extras_of_an_entry_that_is_not_tv_are_in_doubt() {
        let doubt = async |file: &str, title: &str, format: &str, name: &str| {
            let mut entry = tv(1, name);
            entry.format = format.into();
            let mut g = picked_group(title, vec![cf(file, None, None, Some(4), None)], entry);
            reread_with_pick(&mut g).await;
            names_do_not_fit(&g)
        };
        let interview = ("Show Interview 04 [BD 1080p].mkv", "Show Interview");
        assert!(doubt(interview.0, interview.1, "ONA", "Show").await);
        // A TV entry's extra has no episode left to doubt.
        assert!(!doubt(interview.0, interview.1, "TV", "Show").await);
        assert!(
            !doubt(
                interview.0,
                interview.1,
                "SPECIAL",
                "Show Interviews: Interview"
            )
            .await
        );
        assert!(!doubt("Show 04 [BD 1080p].mkv", "Show", "ONA", "Show").await);
        assert!(!doubt("Show Movie 04.mkv", "Show Movie", "MOVIE", "Show").await);
    }

    /// Why the scan left out a group's file.
    fn why(g: &SeriesGroup, file: usize) -> Option<Doubt> {
        g.files[file].unticked_for.map(|u| u.why)
    }

    #[test]
    fn an_unsure_match_takes_no_episode_a_sure_one_holds() {
        let show = picked_group(
            "Show",
            vec![
                cf("Show/Show - 01.mkv", None, None, Some(1), None),
                cf("Show/Show - 02.mkv", None, None, Some(2), None),
            ],
            tv(1, "Show"),
        );
        let unsure = |entry: AnimeEntry| {
            let mut g = picked_group(
                "Show - Cast Visit",
                vec![
                    cf("Show/Show - Cast Visit 02.mkv", None, None, Some(2), None),
                    cf("Show/Show - Cast Visit 03.mkv", None, None, Some(3), None),
                ],
                entry,
            );
            g.low_confidence = true;
            g
        };
        let mut groups = vec![show, unsure(tv(1, "Show")), unsure(tv(2, "Other"))];
        let sure = sure_episodes(&groups);
        groups.iter_mut().for_each(|g| untick_unsure(g, &sure));
        let ticks: Vec<Vec<bool>> = groups
            .iter()
            .map(|g| g.files.iter().map(|f| f.selected).collect())
            .collect();
        assert_eq!(
            ticks,
            [vec![true, true], vec![false, true], vec![true, true]]
        );
        assert_eq!(why(&groups[1], 0), Some(Doubt::SurerFile));
    }

    #[tokio::test]
    async fn a_corrected_match_gives_back_the_ticks_the_wrong_one_took() {
        use crate::test_support::{build_test_app_state, in_memory_pool};
        let state = build_test_app_state(in_memory_pool().await, None);
        let numbered = |title: &str, eps: std::ops::RangeInclusive<i32>| -> Vec<CandidateFile> {
            eps.map(|n| cf(&format!("{title} {n:02}.mkv"), None, None, Some(n), None))
                .collect()
        };
        let show = picked_group("Show", numbered("Show -", 1..=4), tv(1, "Show"));
        let other = picked_group("Other", numbered("Other -", 3..=3), tv(3, "Other"));
        let mut unsure = picked_group(
            "Show - Cast Visit",
            numbered("Show - Cast Visit", 3..=5),
            tv(1, "Show"),
        );
        unsure.candidates.push(tv(2, "Visitors"));
        unsure.low_confidence = true;
        let mut groups = vec![show, other, unsure];
        let sure = sure_episodes(&groups);
        untick_unsure(&mut groups[2], &sure);

        let mut s = ImportSession::new(
            session::mint_id(),
            PathBuf::from("/src"),
            ImportMode::Hardlink,
            false,
            false,
        );
        s.status = SessionStatus::Ready;
        s.groups = groups;
        let sid = s.id.clone();
        session::insert(&state.import_sessions, s);
        let group = || session::get(&state.import_sessions, &sid).unwrap().groups[2].clone();
        let ticks = || -> Vec<bool> { group().files.iter().map(|f| f.selected).collect() };
        assert_eq!(ticks(), [false, false, true]);

        // Picking the same series by hand moves none of its episodes.
        assert!(!group().picked_by_hand);
        pick_by_id(&state, &sid, 2, 1).await.unwrap();
        assert_eq!(ticks(), [false, false, true]);
        assert!(group().picked_by_hand);
        // The right series has nothing in the way.
        pick_by_id(&state, &sid, 2, 2).await.unwrap();
        assert_eq!(ticks(), [true, true, true]);
        // Back again, by way of no match at all.
        pick_candidate(&state, &sid, 2, None).await.unwrap();
        assert!(!group().picked_by_hand);
        pick_candidate(&state, &sid, 2, Some(0)).await.unwrap();
        assert!(group().picked_by_hand);
        assert_eq!(ticks(), [false, false, true]);

        // A typed search can land on another unsure match.
        let mut found = group();
        found.candidates = vec![tv(3, "Other")];
        found.pick = Some(0);
        found.low_confidence = true;
        store_group(&state, &sid, 2, found).unwrap();
        assert_eq!(ticks(), [false, true, true]);

        // What the user unticked stays off.
        session::update(&state.import_sessions, &sid, |s| {
            s.groups[2].files[0].set_selected(false);
            s.groups[2].files[2].set_selected(false);
        });
        let mut found = group();
        found.candidates.push(tv(2, "Visitors"));
        store_group(&state, &sid, 2, found).unwrap();
        pick_by_id(&state, &sid, 2, 2).await.unwrap();
        assert_eq!(ticks(), [false, true, false]);
    }

    #[test]
    fn part_of_a_season_counted_on_takes_no_episode_that_is_held() {
        let held = |quality: &str| ExistingTag {
            quality_label: quality.into(),
            release_title: format!("Show 2 - 01 [{quality}].mkv"),
            state: "completed".into(),
            manual_override: false,
            classification: source::classify_release_sync(
                &format!("Show 2 - 01 [{quality}].mkv"),
                None,
            ),
        };
        let library = ExistingSeries {
            episodes: None,
            id: 1,
            anilist_id: 2,
            title: "Show 2".into(),
            title_romaji: "Show 2".into(),
            title_english: "Show 2".into(),
            title_native: String::new(),
            season_year: None,
            folder_name: "Show 2".into(),
            tags: [(1, held("WEB 720p"))].into(),
            replaces: HashMap::new(),
        };
        let mut sequel = tv(2, "Show 2");
        sequel.episodes = Some(3);
        let run = |last: i32| {
            let files = (1..=last)
                .map(|n| {
                    let name = format!("Show/Show - {:02} [BD 1080p].mkv", n + 12);
                    let mut f = cf(&name, Some("Show"), None, Some(n), None);
                    f.source_episode = Some(n + 12);
                    f
                })
                .collect();
            let mut g = group_files(files).0.remove(0);
            g.candidates = vec![sequel.clone()];
            g.pick = Some(0);
            g
        };
        let ticks = |groups: &[SeriesGroup]| -> Vec<(Vec<bool>, bool)> {
            groups
                .iter()
                .map(|g| {
                    let ticked = g.files.iter().map(|f| f.selected).collect();
                    (ticked, g.low_confidence)
                })
                .collect()
        };

        // From the library.
        let mut part = run(2);
        part.existing = Some(library.clone());
        let mut whole = run(3);
        whole.existing = Some(library);
        let mut groups = vec![part, whole];
        groups[1].candidates[0].id = 3;
        let sure = sure_episodes(&groups);
        groups.iter_mut().for_each(|g| untick_unsure(g, &sure));
        assert_eq!(
            ticks(&groups),
            [(vec![false, true], true), (vec![true; 3], false)]
        );
        assert_eq!(why(&groups[0], 0), Some(Doubt::WhichSeason));

        // From a card whose files are numbered as the entry is.
        let mut own = group_files(vec![cf(
            "Show 2/Show 2 - 02.mkv",
            Some("Show 2"),
            None,
            Some(2),
            None,
        )])
        .0
        .remove(0);
        own.candidates = vec![sequel.clone()];
        own.pick = Some(0);
        let mut groups = vec![run(2), own];
        let sure = sure_episodes(&groups);
        groups.iter_mut().for_each(|g| untick_unsure(g, &sure));
        assert_eq!(
            ticks(&groups),
            [(vec![true, false], true), (vec![true], false)]
        );
        assert_eq!(why(&groups[0], 1), Some(Doubt::SurerFile));

        // Nothing held: nothing to ask.
        let mut groups = vec![run(2)];
        let sure = sure_episodes(&groups);
        groups.iter_mut().for_each(|g| untick_unsure(g, &sure));
        assert_eq!(ticks(&groups), [(vec![true, true], false)]);
    }

    /// Files as the scan reads them, matched to the first of `candidates`.
    fn scanned_group(paths: &[&str], candidates: Vec<AnimeEntry>) -> SeriesGroup {
        let files = paths
            .iter()
            .map(|rel| {
                let parsed = parse::parse_file(Path::new(rel));
                let mut f = cf(
                    rel,
                    parsed.title.as_deref(),
                    parsed.season,
                    parsed.episode,
                    parsed.year,
                );
                f.special = parsed.special;
                f
            })
            .collect();
        let (mut groups, _) = group_files(files);
        assert_eq!(groups.len(), 1, "{paths:?}");
        let mut g = groups.remove(0);
        g.candidates = candidates;
        g.pick = Some(0);
        g
    }

    /// Real releases of the film, whose name ends in the number its series'
    /// episodes would have there.
    #[tokio::test]
    async fn a_film_named_with_a_number_is_not_its_series_episode_0() {
        let films = [
            "Jujutsu Kaisen 0 (2021)/Jujutsu Kaisen 0 (2021) [v3] [BD 1080p HEVC Dual-Audio] [Vodes].mkv",
            "Rurōni/[Rurōni] Jujutsu Kaisen 0 (BD 1080p HEVC Opus).mkv",
            "Yameii/[Yameii] Jujutsu Kaisen 0 [English Dub] [CR WEB-RIP 1080p HEVC-10 AAC] [08BA28BB].mkv",
            "[Beatrice-Raws] Jujutsu Kaisen 0 [BDRip 1920x804 HEVC FLAC].mkv",
        ];
        let episode = "Season 01/Jujutsu Kaisen - 01 [1080p].mkv";
        let show = || {
            let mut show = tv(113415, "Jujutsu Kaisen");
            show.episodes = Some(24);
            show
        };
        let film = || {
            let mut film = tv(131573, "Jujutsu Kaisen 0");
            film.format = "MOVIE".into();
            film.episodes = Some(1);
            film
        };
        let paths: Vec<&str> = films.iter().copied().chain([episode]).collect();
        let mut groups = split_off_numbered_names(scanned_group(&paths, vec![show(), film()]));
        for g in &mut groups {
            reread_with_pick(g).await;
        }
        let read: Vec<_> = groups
            .iter()
            .map(|g| {
                let numbers: Vec<_> = g.files.iter().map(|f| (f.episode, f.selected)).collect();
                (g.picked().unwrap().id, g.parsed_title.as_str(), numbers)
            })
            .collect();
        assert_eq!(
            read,
            [
                (113415, "Jujutsu Kaisen", vec![(Some(1), true)]),
                (131573, "Jujutsu Kaisen 0", vec![(None, true); 4]),
            ]
        );
        assert!(groups.iter().all(|g| !g.low_confidence));

        // The film alone leaves no empty card for the series.
        let groups = split_off_numbered_names(scanned_group(&films[..1], vec![show(), film()]));
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].picked().map(|e| e.id), Some(131573));

        // The search did not find the film: the 0 is the user's to judge.
        let groups = split_off_numbered_names(scanned_group(&films[..1], vec![show()]));
        assert_eq!(groups.len(), 1);
        assert!(groups[0].low_confidence);
        assert!(!groups[0].files[0].selected);
    }

    fn film(id: i64, title: &str) -> AnimeEntry {
        let mut film = tv(id, title);
        film.format = "MOVIE".into();
        film.episodes = Some(1);
        film
    }

    /// The episodes of a card's files once `entry` is its match.
    async fn taken(paths: &[&str], entry: AnimeEntry) -> Vec<Option<i32>> {
        let mut g = scanned_group(paths, vec![entry]);
        reread_with_pick(&mut g).await;
        take_the_only_file(&mut g);
        g.files.iter().map(|f| f.episode).collect()
    }

    #[tokio::test]
    async fn a_film_takes_the_only_video_though_it_has_no_number() {
        let movie = "Movie Title (2010)/Movie Title (2010) [BD 1080p].mkv";
        let zero = "Jujutsu Kaisen 0 (2021)/Jujutsu Kaisen 0 (2021) [v3] [BD 1080p HEVC Dual-Audio] [Vodes].mkv";
        assert_eq!(taken(&[movie], film(1, "Movie Title")).await, [Some(1)]);
        assert_eq!(taken(&[zero], film(2, "Jujutsu Kaisen 0")).await, [Some(1)]);
        let mut ova = tv(3, "Movie Title");
        ova.format = "OVA".into();
        ova.episodes = Some(1);
        assert_eq!(taken(&[movie], ova).await, [Some(1)]);
        // The disc's own extras are no other video of the film.
        let ending = "Movie Title (2010)/Movie Title - NCED [BD 1080p].mkv";
        let card = |path| scanned_group(&[path], vec![film(1, "Movie Title")]);
        let mut g = card(ending);
        g.files.extend(card(movie).files);
        assert_eq!(the_only_file(&g), Some(1));

        // A series' file without a number can be any episode.
        assert_eq!(taken(&[movie], tv(4, "Movie Title")).await, [None]);
        // Which of two is the film isn't known.
        let other = "Movie Title (2010)/Movie Title [DVD 480p].mkv";
        let both = taken(&[movie, other], film(1, "Movie Title")).await;
        assert_eq!(both, [None, None]);
        for something_else in [
            "Movie Title/Movie Title S01 [BD 1080p].mkv",
            "Movie Title/Season 2/Movie Title [BD 1080p].mkv",
            "Movie Title/Movie Title - NCOP [BD 1080p].mkv",
            "Movie Title/Movie Title - PV [BD 1080p].mkv",
            "Movie Title/Menu.mkv",
            "Movie Title/Trailer.mkv",
            "Movie Title/Movie Title (2010) (Audio Commentary) [BD 1080p].mkv",
            "Movie Title/Extras/Movie Title [BD 1080p].mkv",
        ] {
            let read = taken(&[something_else], film(1, "Movie Title")).await;
            assert_eq!(read, [None], "{something_else}");
        }
        // One with a number keeps it.
        let numbered = "Movie Title/Movie Title - 03 [BD 1080p].mkv";
        assert_eq!(taken(&[numbered], film(1, "Movie Title")).await, [Some(3)]);
    }

    /// The number comes from the match, so it goes with it.
    #[tokio::test]
    async fn a_file_taken_as_the_film_has_no_number_under_a_series() {
        let candidates = vec![film(1, "Movie Title"), tv(2, "Movie Title")];
        let mut g = scanned_group(&["Movie Title [BD 1080p].mkv"], candidates);
        for (pick, episode) in [(0, Some(1)), (1, None), (0, Some(1))] {
            g.pick = Some(pick);
            reread_with_pick(&mut g).await;
            take_the_only_file(&mut g);
            assert_eq!(g.files[0].episode, episode);
        }
    }

    #[tokio::test]
    async fn a_film_to_check_is_not_ticked() {
        for (check, ticked) in [(false, true), (true, false)] {
            let entry = film(1, "Movie Title");
            let mut g = scanned_group(&["Movie Title [BD 1080p].mkv"], vec![entry]);
            assert!(take_the_only_file(&mut g));
            g.low_confidence = check;
            untick_unsure(&mut g, &HashSet::new());
            assert_eq!(g.files[0].selected, ticked, "{check}");
            assert_eq!(why(&g, 0), check.then_some(Doubt::Match));
        }
    }

    /// The entry id, title and episodes of each card, from the candidates as
    /// AniList orders them.
    async fn cards(
        paths: &[&str],
        candidates: &[AnimeEntry],
    ) -> Vec<(i64, String, Vec<Option<i32>>)> {
        let mut groups = split_off_marked_names(scanned_group(paths, candidates.to_vec()));
        let mut out = Vec::new();
        for g in &mut groups {
            reread_with_pick(g).await;
            assert!(!g.low_confidence, "{paths:?}");
            let numbers = g.files.iter().map(|f| f.episode).collect();
            out.push((g.picked().unwrap().id, g.parsed_title.clone(), numbers));
        }
        out
    }

    fn entry(id: i64, romaji: &str, english: &str, episodes: i32) -> AnimeEntry {
        let mut entry = tv(id, romaji);
        entry.title_english = english.into();
        entry.episodes = Some(episodes);
        if episodes == 1 {
            entry.format = "MOVIE".into();
        }
        entry
    }

    #[tokio::test]
    async fn a_number_behind_a_mark_is_the_name_of_the_candidate_that_has_it() {
        let marginal = [
            entry(
                1912,
                "Marginal Prince: Gekkeiju no Ouji-tachi",
                "Marginal Prince",
                13,
            ),
            entry(156854, "THE MARGINAL SERVICE", "THE MARGINAL SERVICE", 12),
            entry(
                21645,
                "MARGINAL#4: KISS kara Tsukuru Big Bang",
                "MARGINAL #4 the Animation",
                12,
            ),
        ];
        for (paths, title, episodes) in [
            (
                &["MARGINAL #4 the Animation/Season 01/MARGINAL #4 the Animation - S01E04.mkv"][..],
                "MARGINAL #4 the Animation",
                &[4][..],
            ),
            (
                &["MARGINAL#4: KISS kara Tsukuru Big Bang - S01E05 - Title.mkv"],
                "MARGINAL#4: KISS kara Tsukuru Big Bang",
                &[5],
            ),
            (
                &["Marginal #4 - Kiss kara Tsukuru Big Bang - 05.mkv"],
                "MARGINAL#4: KISS kara Tsukuru Big Bang",
                &[5],
            ),
            (&["Marginal#4 - 07 Title.mkv"], "Marginal #4", &[7]),
            // Its specials are the show's too.
            (
                &[
                    "MARGINAL #4 the Animation/Season 01/MARGINAL #4 the Animation - S01E01.mkv",
                    "MARGINAL #4 the Animation/Season 00/MARGINAL #4 the Animation - S00E01.mkv",
                    "MARGINAL #4 the Animation/Specials/MARGINAL #4 the Animation - OVA 01.mkv",
                ],
                "MARGINAL #4 the Animation",
                &[1, 1, 1],
            ),
            // The episode 4 goes with the others.
            (
                &[
                    "Marginal #4/Marginal #4 - 03 Title.mkv",
                    "Marginal #4/Marginal #4 - 04 Title.mkv",
                    "Marginal #4/Marginal #4 - 12 Title.mkv",
                ],
                "Marginal #4",
                &[3, 4, 12],
            ),
        ] {
            let episodes = episodes.iter().map(|n| Some(*n)).collect();
            assert_eq!(
                cards(paths, &marginal).await,
                [(21645, title.to_string(), episodes)],
                "{paths:?}"
            );
        }
    }

    #[tokio::test]
    async fn films_told_apart_by_a_number_behind_a_mark_get_their_own_cards() {
        // As AniList answers "Persona 3 the Movie".
        let films = [
            entry(20737, "PERSONA 3 THE MOVIE: #3 Falling Down", "", 1),
            entry(14407, "PERSONA 3 THE MOVIE: #1 Spring of Birth", "", 1),
            entry(21248, "PERSONA 3 THE MOVIE: #4 Winter of Rebirth", "", 1),
        ];
        let paths = [
            "[Commie] Persona 3 the Movie #4 - Winter of Rebirth [BD 720p AAC] [CE7F9D9E].mkv",
            "[jhuebert95] Persona 3 The Movie #1 - Spring of Birth [BD 1080p][Hi10][7ABBE720].mkv",
        ];
        assert_eq!(
            cards(&paths, &films).await,
            [
                (
                    14407,
                    "PERSONA 3 THE MOVIE: #1 Spring of Birth".to_string(),
                    vec![None]
                ),
                (
                    21248,
                    "PERSONA 3 THE MOVIE: #4 Winter of Rebirth".to_string(),
                    vec![None]
                ),
            ]
        );

        // Ryokan's own library names the film's file `S01E01`.
        let space = [
            entry(12431, "Uchuu Kyoudai", "Space Brothers", 99),
            entry(20559, "Uchuu Kyoudai #0", "Space Brothers #0", 1),
        ];
        let paths = [
            "Uchuu Kyoudai/Season 01/Uchuu Kyoudai - S01E01.mkv",
            "Uchuu Kyoudai #0/Season 01/Uchuu Kyoudai #0 - S01E01.mkv",
        ];
        assert_eq!(
            cards(&paths, &space).await,
            [
                (12431, "Uchuu Kyoudai".to_string(), vec![Some(1)]),
                (20559, "Uchuu Kyoudai #0".to_string(), vec![Some(1)]),
            ]
        );
    }

    /// The matched entry, the episode and whether the file is ticked and its
    /// match sure, for a file by itself.
    async fn alone(path: &str, candidates: &[AnimeEntry]) -> (i64, Option<i32>, bool, bool) {
        let g = scanned_group(&[path], candidates.to_vec());
        let mut groups: Vec<_> = split_off_marked_names(g)
            .into_iter()
            .flat_map(split_off_numbered_names)
            .collect();
        let [g] = &mut groups[..] else {
            panic!("{path}: {} cards", groups.len());
        };
        reread_with_pick(g).await;
        take_the_only_file(g);
        let f = &g.files[0];
        (
            g.picked().unwrap().id,
            f.episode,
            f.selected,
            !g.low_confidence,
        )
    }

    #[tokio::test]
    async fn a_number_behind_a_mark_in_a_films_own_name_is_not_its_episode() {
        let films = [
            entry(20737, "PERSONA 3 THE MOVIE: #3 Falling Down", "", 1),
            entry(14407, "PERSONA 3 THE MOVIE: #1 Spring of Birth", "", 1),
            entry(21248, "PERSONA 3 THE MOVIE: #4 Winter of Rebirth", "", 1),
        ];
        for (path, id) in [
            (
                "[Commie] Persona 3 the Movie #4 - Winter of Rebirth [BD 720p AAC] [CE7F9D9E].mkv",
                21248,
            ),
            (
                "[jhuebert95] Persona 3 The Movie #1 - Spring of Birth [BD 1080p][Hi10][7ABBE720].mkv",
                14407,
            ),
        ] {
            assert_eq!(
                alone(path, &films).await,
                (id, Some(1), true, true),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_lone_zero_behind_a_mark_is_the_films_and_not_an_episode() {
        let tv = entry(12431, "Uchuu Kyoudai", "Space Brothers", 99);
        let film = entry(20559, "Uchuu Kyoudai #0", "Space Brothers #0", 1);
        let both = [tv.clone(), film.clone()];
        for path in [
            "[G] Space Brothers #0 (BD 1080p).mkv",
            "Uchuu Kyoudai #0/Uchuu Kyoudai #0.mkv",
        ] {
            let taken = (20559, Some(1), true, true);
            assert_eq!(alone(path, &both).await, taken, "{path}");
            assert_eq!(
                alone(path, std::slice::from_ref(&film)).await,
                taken,
                "{path}"
            );
            // The search does not have the film.
            let series = alone(path, std::slice::from_ref(&tv)).await;
            assert_eq!(series, (12431, Some(0), false, false), "{path}");
        }
        // One of a run, and one with its season.
        let run = &["Show/Show #0.mkv", "Show/Show #1.mkv"][..];
        for paths in [run, &["Show/Show #0 - S01E00.mkv"]] {
            let g = scanned_group(paths, vec![entry(1, "Show", "", 12)]);
            let groups = split_off_numbered_names(g);
            assert!(groups[0].files.iter().all(|f| f.selected), "{paths:?}");
        }
    }

    #[tokio::test]
    async fn a_number_behind_a_mark_that_counts_episodes_names_no_other_entry() {
        let show = [
            entry(1, "Show", "", 24),
            entry(2, "Show #12", "", 1),
            entry(3, "Show #5: The Road", "", 1),
        ];
        for (path, episode) in [
            ("Show #12 [1080p].mkv", 12),
            ("Show/Show #12 - S01E12 - The Road.mkv", 12),
            // Past what the entry has.
            ("Show #12 - S01E11.mkv", 11),
            ("Show #12 - 7 Title.mkv", 12),
            ("Show #12 - S02E12.mkv", 12),
            ("Show #012 - S01E01.mkv", 1),
            ("Show #5 - S01E05 - Title.mkv", 5),
            ("Show #7 - S01E03.mkv", 3),
        ] {
            assert_eq!(
                cards(&[path], &show).await,
                [(1, "Show".to_string(), vec![Some(episode)])],
                "{path}"
            );
        }
        // The files count on behind the mark.
        let paths = ["Show #12 - S01E01.mkv", "Show #13 - S01E02.mkv"];
        assert_eq!(
            cards(&paths, &show).await,
            [(1, "Show".to_string(), vec![Some(1), Some(2)])]
        );
    }

    #[test]
    fn a_number_counting_episodes_is_not_a_films_name() {
        let film = |title: &str| {
            let mut film = tv(2, title);
            film.format = "MOVIE".into();
            film.episodes = Some(1);
            film
        };
        for (paths, name) in [
            // A run of bare numbers in one folder.
            (&["Show/Show 00.mkv", "Show/Show 01.mkv"][..], "Show 0"),
            (
                &["Show/Show 1.mkv", "Show/Show 2.mkv", "Show/Show 3.mkv"],
                "Show 2",
            ),
            // Under a season, or marked as an episode.
            (&["Show/Season 01/Show 2.mkv"], "Show 2"),
            (&["Show/Show - 2.mkv"], "Show 2"),
            (&["Show/Show - 00.mkv"], "Show 0"),
        ] {
            let g = scanned_group(paths, vec![tv(1, "Show"), film(name)]);
            let groups = split_off_numbered_names(g);
            assert_eq!(groups.len(), 1, "{paths:?}");
            let g = &groups[0];
            assert_eq!(g.picked().map(|e| e.id), Some(1), "{paths:?}");
            assert!(
                g.files.iter().all(|f| f.selected) && !g.low_confidence,
                "{paths:?}"
            );
        }
        // A series of several episodes takes no file by its name's number.
        let g = scanned_group(&["Show/Show 2.mkv"], vec![tv(1, "Show"), tv(2, "Show 2")]);
        assert_eq!(split_off_numbered_names(g).len(), 1);
    }

    /// A library row of MAL entry `mal`, as an add stores it.
    async fn seed_row(db: &SqlitePool, id: i64, title: &str, episodes: i32, mal: i64) -> i64 {
        let row = crate::test_support::seed_series(db, id, title).await;
        sqlx::query("UPDATE series SET mal_id = ?, episodes = ?, format = 'ONA' WHERE id = ?")
            .bind(mal)
            .bind(episodes)
            .bind(row)
            .execute(db)
            .await
            .unwrap();
        row
    }

    /// Steel Ball Run's weeklies during an AniList outage: MAL has one entry
    /// for what AniList lists as two.
    fn steel_ball_run(episodes: Option<i32>) -> SeriesGroup {
        let mut mal = tv(-61469, "JoJo no Kimyou na Bouken: Steel Ball Run");
        mal.id_mal = Some(61469);
        mal.format = "ONA".into();
        mal.episodes = episodes;
        mal.source = "mal".into();
        scanned_group(
            &[
                "[SubsPlease] JoJo no Kimyou na Bouken - Steel Ball Run - 01 (1080p).mkv",
                "[SubsPlease] JoJo no Kimyou na Bouken - Steel Ball Run - 02 (1080p).mkv",
                "[SubsPlease] JoJo no Kimyou na Bouken - Steel Ball Run - 03 (1080p).mkv",
            ],
            vec![mal],
        )
    }

    const FIRST_STAGE: &str = "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE";
    const LATER_STAGES: &str = "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd - 3rd STAGE";

    #[tokio::test]
    async fn a_mal_match_of_several_library_series_is_left_to_the_user() {
        use crate::test_support::{build_test_app_state, in_memory_pool};
        let db = in_memory_pool().await;
        seed_row(&db, 190327, FIRST_STAGE, 1, 61469).await;
        let later = seed_row(&db, 210482, LATER_STAGES, 11, 61469).await;

        let mut groups = vec![steel_ball_run(None)];
        resolve_existing_all(&db, &mut groups).await;
        let g = &groups[0];
        assert!(g.pick.is_none() && g.existing.is_none());
        let offered: Vec<i64> = g.candidates.iter().map(|e| e.id).collect();
        assert_eq!(offered, [190327, 210482]);
        assert!(g.search_error.as_deref().unwrap().contains("2 series"));

        // The one the user picks is the one the files go to.
        let state = build_test_app_state(db.clone(), None);
        let mut s = ImportSession::new("s".into(), "/x".into(), ImportMode::Copy, false, false);
        s.groups = groups;
        session::insert(&state.import_sessions, s);
        pick_by_id(&state, "s", 0, 210482).await.unwrap();
        let s = session::get(&state.import_sessions, "s").unwrap();
        assert_eq!(s.groups[0].existing.as_ref().map(|e| e.id), Some(later));
        assert_eq!(s.groups[0].search_error, None);

        // The import looks the row up again, for a match picked by hand too.
        let mut g = steel_ball_run(None);
        resolve_existing(&db, &mut g).await;
        assert!(g.pick.is_none() && g.existing.is_none());

        // A row added from MAL is the entry itself.
        let whole = seed_row(&db, -61469, "Steel Ball Run", 12, 61469).await;
        let mut g = steel_ball_run(None);
        resolve_existing(&db, &mut g).await;
        assert_eq!(g.existing.as_ref().map(|e| e.id), Some(whole));
    }

    #[tokio::test]
    async fn a_mal_match_is_judged_by_the_part_of_it_the_library_has() {
        let db = crate::test_support::in_memory_pool().await;
        let first = seed_row(&db, 190327, FIRST_STAGE, 1, 61469).await;
        for of_mal in [None, Some(12)] {
            let mut groups = vec![steel_ball_run(of_mal)];
            resolve_existing_all(&db, &mut groups).await;
            let g = &mut groups[0];
            assert_eq!(g.existing.as_ref().map(|e| e.id), Some(first));
            mapping::doubt_a_mal_match(g);
            assert!(g.low_confidence);
            let ticks: Vec<bool> = g.files.iter().map(|f| f.selected).collect();
            assert_eq!(ticks, [true, false, false], "{of_mal:?}");
        }
    }

    #[test]
    fn import_mode_roundtrip() {
        for m in [ImportMode::Hardlink, ImportMode::Copy, ImportMode::Move] {
            assert_eq!(ImportMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(ImportMode::parse("HardLink"), Some(ImportMode::Hardlink));
        assert_eq!(ImportMode::parse("symlink"), None);
    }

    #[tokio::test]
    async fn a_canceled_scan_searches_no_further_series() {
        // Once canceled, no provider is asked and groups come back as they
        // went in.
        let files = vec![
            cf("A/A - 01.mkv", Some("A"), None, Some(1), None),
            cf("B/B - 01.mkv", Some("B"), None, Some(1), None),
        ];
        let (mut groups, _) = group_files(files);
        let db = crate::test_support::in_memory_pool().await;
        match_groups(&db, &mut groups, &|| true).await;
        assert_eq!(groups.len(), 2);
        for g in &groups {
            assert!(g.candidates.is_empty());
            assert_eq!(g.pick, None);
            assert_eq!(g.search_error, None);
        }
    }

    #[test]
    fn a_specials_file_does_not_decide_the_folders_season() {
        // A seasonless fansub folder plus one `S00E01` under `Specials/`:
        // the folder's season must not become 0.
        let mut special = cf(
            "Cowboy Bebop/Specials/[Group] Cowboy Bebop - S00E01 - Session XX.mkv",
            Some("Cowboy Bebop"),
            Some(0),
            Some(1),
            None,
        );
        special.special = true;
        let files = vec![
            cf(
                "Cowboy Bebop/[Group] Cowboy Bebop - 01.mkv",
                Some("Cowboy Bebop"),
                None,
                Some(1),
                None,
            ),
            cf(
                "Cowboy Bebop/[Group] Cowboy Bebop - 02.mkv",
                Some("Cowboy Bebop"),
                None,
                Some(2),
                None,
            ),
            special,
        ];
        let (groups, _) = group_files(files);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].tmdb_season, None);

        // Beside files of a real season the season is that one.
        let mut special = cf(
            "Show/Specials/Show - S00E13.mkv",
            Some("Show"),
            Some(0),
            Some(13),
            None,
        );
        special.special = true;
        let files = vec![
            special.clone(),
            special,
            cf(
                "Show/Season 1/Show - S01E01.mkv",
                Some("Show"),
                Some(1),
                Some(1),
                None,
            ),
        ];
        let (groups, _) = group_files(files);
        assert_eq!(groups[0].tmdb_season, Some(1));
    }

    fn matched(files: Vec<CandidateFile>, entries: &[(i64, &str)]) -> Vec<SeriesGroup> {
        let (mut groups, _) = group_files(files);
        for g in &mut groups {
            g.candidates = entries
                .iter()
                .map(|(id, title)| AnimeEntry {
                    id: *id,
                    id_mal: None,
                    title_romaji: title.to_string(),
                    title_english: String::new(),
                    title_native: String::new(),
                    cover_url: String::new(),
                    format: "TV".into(),
                    status: "FINISHED".into(),
                    status_display: String::new(),
                    episodes: Some(25),
                    season_year: None,
                    source: "anilist".into(),
                    average_score: None,
                })
                .collect();
            g.pick = Some(0);
        }
        groups
    }

    #[test]
    fn spellings_of_one_series_join_and_another_series_stays_out() {
        // A folder without the punctuation is no other show.
        let files = vec![
            cf("a/Show - 02.mkv", Some("Show"), None, Some(2), None),
            cf("b/Show!! - 01.mkv", Some("Show!!"), None, Some(1), None),
            cf("b/Show!! - 03.mkv", Some("Show!!"), None, Some(3), None),
        ];
        let groups = matched(files, &[(1, "Show!!")]);
        assert_eq!(groups.len(), 2);
        let joined = join_spellings(groups);
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].parsed_title, "Show!!");
        let episodes: Vec<_> = joined[0].files.iter().map(|f| f.episode).collect();
        assert_eq!(episodes, vec![Some(1), Some(2), Some(3)]);
        assert!(!joined[0].skipped);

        // The search knew only the first season.
        let files = vec![
            cf("a/Show! - 01.mkv", Some("Show!"), None, Some(1), None),
            cf("b/Show!! - 01.mkv", Some("Show!!"), None, Some(1), None),
        ];
        let apart = join_spellings(matched(files, &[(1, "Show!")]));
        let seen: Vec<_> = apart
            .iter()
            .map(|g| (g.parsed_title.as_str(), g.skipped, g.low_confidence))
            .collect();
        assert_eq!(seen, vec![("Show!", false, false), ("Show!!", true, true)]);
    }

    #[test]
    fn a_shows_year_is_its_folders_or_its_folder_mates() {
        let files = vec![
            // The file does not repeat its folder's year.
            cf(
                "Show (2011)/Season 1/Show - S01E01.mkv",
                Some("Show"),
                Some(1),
                Some(1),
                None,
            ),
            // Nor what the file beside it says.
            cf(
                "Show/Show (1999) - 01.mkv",
                Some("Show"),
                None,
                Some(1),
                Some(1999),
            ),
            cf("Show/Show - 02.mkv", Some("Show"), None, Some(2), None),
            // A year in an episode's title is not the show's.
            cf(
                "Other/Other - S01E01 - Summer of 1984.mkv",
                Some("Other"),
                Some(1),
                Some(1),
                Some(1984),
            ),
            cf(
                "Other/Other - S01E02.mkv",
                Some("Other"),
                Some(1),
                Some(2),
                None,
            ),
        ];
        let (groups, _) = group_files(files);
        let seen: Vec<_> = groups
            .iter()
            .map(|g| (g.parsed_title.as_str(), g.year, g.files.len()))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("Other", Some(1984), 2),
                ("Show", Some(1999), 2),
                ("Show", Some(2011), 1),
            ]
        );
    }

    #[test]
    fn a_note_in_the_name_is_a_group_of_its_own() {
        let files = || {
            vec![
                cf(
                    "Area 88/Area 88 - 01.mkv",
                    Some("Area 88"),
                    None,
                    Some(1),
                    None,
                ),
                cf(
                    "Area 88 (TV)/Area 88 (TV) - 05.mkv",
                    Some("Area 88"),
                    None,
                    Some(5),
                    None,
                ),
                // The folder says it for the file that does not.
                cf(
                    "Area 88 (TV)/Area 88 - 06.mkv",
                    Some("Area 88"),
                    None,
                    Some(6),
                    None,
                ),
            ]
        };
        let (groups, _) = group_files(files());
        let mut names: Vec<_> = groups.iter().map(|g| (g.name(), g.files.len())).collect();
        names.sort();
        assert_eq!(
            names,
            [("Area 88".to_string(), 1), ("Area 88 (TV)".to_string(), 2)]
        );
        assert!(groups.iter().all(|g| g.query == "Area 88"));

        // Both were given one entry. A series is what both mean by it; an OVA
        // is not what the `(TV)` files are.
        let joined = |format: &str| -> Vec<(String, bool)> {
            let mut groups = matched(files(), &[(1, "Area 88")]);
            for g in &mut groups {
                g.candidates[0].format = format.to_string();
            }
            let mut left: Vec<_> = join_spellings(groups)
                .iter()
                .map(|g| (g.name(), g.skipped))
                .collect();
            left.sort();
            left
        };
        assert_eq!(joined("TV").len(), 1);
        assert_eq!(
            joined("OVA"),
            [
                ("Area 88".to_string(), false),
                ("Area 88 (TV)".to_string(), true)
            ]
        );
    }

    #[test]
    fn a_remake_the_search_did_not_find_stays_out_of_the_other_show() {
        let shows = |a: &str, b: &str| {
            vec![
                cf(&format!("{a}/01.mkv"), Some("Show"), None, Some(1), None),
                cf(&format!("{b}/01.mkv"), Some("Show"), None, Some(1), None),
            ]
        };
        let seen = |mut groups: Vec<SeriesGroup>, year: i32| -> Vec<(Option<i32>, bool)> {
            for g in &mut groups {
                g.candidates[0].season_year = Some(year);
            }
            join_spellings(groups)
                .iter()
                .map(|g| (g.year, g.skipped))
                .collect()
        };
        // Both were given the 2011 show.
        assert_eq!(
            seen(
                matched(shows("Show (1999)", "Show (2011)"), &[(1, "Show (2011)")]),
                2011
            ),
            vec![(Some(1999), true), (Some(2011), false)]
        );
        // The plain folder may be the other show of the name.
        assert_eq!(
            seen(
                matched(
                    shows("Show", "Show (1999)"),
                    &[(1, "Show"), (2, "Show (2011)")]
                ),
                1999
            ),
            vec![(None, true), (Some(1999), false)]
        );
        // No other show has the name: the year is one folder's habit. So is
        // a year off by one, which is the season's end.
        assert_eq!(
            seen(matched(shows("Show", "Show (1999)"), &[(1, "Show")]), 1999),
            vec![(Some(1999), false)]
        );
        assert_eq!(
            seen(
                matched(shows("Show (2011)", "Show (2012)"), &[(1, "Show")]),
                2011
            ),
            vec![(Some(2011), false)]
        );
    }

    #[test]
    fn a_folders_punctuation_names_the_files_without_it() {
        let files = vec![
            cf("Show!/Show - 01.mkv", Some("Show"), None, Some(1), None),
            cf("Show!!/Show - 01.mkv", Some("Show"), None, Some(1), None),
        ];
        let (groups, _) = group_files(files);
        let titles: Vec<&str> = groups.iter().map(|g| g.parsed_title.as_str()).collect();
        assert_eq!(titles, vec!["Show!", "Show!!"]);
        assert_eq!(groups[1].query, "Show!!");
    }

    #[test]
    fn group_files_buckets_by_title_and_season_and_sorts() {
        let files = vec![
            cf("Naruto/02.mkv", Some("Naruto"), None, Some(2), None),
            cf(
                "Naruto/01.mkv",
                Some("NARUTO"),
                Some(1),
                Some(1),
                Some(2002),
            ),
            cf(
                "Mob/S02E01.mkv",
                Some("Mob Psycho 100"),
                Some(2),
                Some(1),
                None,
            ),
            cf(
                "Mob/S01E01.mkv",
                Some("Mob Psycho 100"),
                Some(1),
                Some(1),
                Some(2016),
            ),
            cf("loose/01.mkv", None, None, Some(1), None),
        ];
        let (groups, unmatched) = group_files(files);
        assert_eq!(unmatched.len(), 1);
        let keys: Vec<&str> = groups.iter().map(|g| g.key.as_str()).collect();
        assert_eq!(keys, vec!["mob psycho 100", "mob psycho 100|s2", "naruto"]);
        let naruto = &groups[2];
        assert_eq!(naruto.files.len(), 2);
        assert_eq!(naruto.files[0].episode, Some(1), "files sorted by episode");
        assert_eq!(naruto.year, Some(2002));
        assert_eq!(naruto.query, "Naruto");
        assert_eq!(groups[1].query, "Mob Psycho 100 season 2");
        assert_eq!(groups[1].season, Some(2));
        assert_eq!(groups[0].season, None);
    }

    #[tokio::test]
    async fn store_group_keeps_current_ticks_and_the_reverted_numbering() {
        use crate::test_support::{build_test_app_state, in_memory_pool};
        let state = build_test_app_state(in_memory_pool().await, None);
        // The slot as the page sees it: file 1 unticked by the user,
        // renumbered by a resolver.
        let mut slot_files = vec![
            cf("Show/01.mkv", Some("Show"), None, Some(1), None),
            cf("Show/02.mkv", Some("Show"), None, Some(14), None),
        ];
        slot_files[1].selected = false;
        slot_files[1].source_episode = Some(2);
        let mut s = ImportSession::new(
            session::mint_id(),
            PathBuf::from("/src"),
            ImportMode::Hardlink,
            false,
            false,
        );
        s.status = SessionStatus::Ready;
        let (mut groups, _) = group_files(slot_files);
        groups[0].resolved_by_id = true;
        s.groups = groups;
        let sid = s.id.clone();
        session::insert(&state.import_sessions, s);

        // A re-resolved clone: ticks stale (both true), numbering reverted.
        let mut clone = session::get(&state.import_sessions, &sid).unwrap().groups[0].clone();
        clone.files.iter_mut().for_each(|f| f.selected = true);
        revert_renumbering(&mut clone);
        store_group(&state, &sid, 0, clone).unwrap();

        let stored = session::get(&state.import_sessions, &sid).unwrap();
        let g = &stored.groups[0];
        assert!(!g.files[1].selected, "the slot's tick survives");
        assert_eq!(g.files[1].episode, Some(2), "renumbering reverted");
        assert_eq!(g.files[1].source_episode, None);
        assert!(!g.resolved_by_id);
        assert!(
            store_group(&state, &sid, 9, g.clone()).is_err(),
            "out-of-range index errors"
        );
    }

    #[test]
    fn alternatives_exclude_the_pick_and_cap() {
        let mk = |id: i64| AnimeEntry {
            id,
            id_mal: None,
            title_romaji: format!("T{id}"),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: String::new(),
            status_display: String::new(),
            episodes: None,
            season_year: None,
            source: String::new(),
            average_score: None,
        };
        let g = SeriesGroup {
            key: "x".into(),
            parsed_title: "x".into(),
            season: None,
            tmdb_season: None,
            year: None,
            query: "x".into(),
            files: Vec::new(),
            candidates: (1..=7).map(mk).collect(),
            pick: Some(2),
            picked_by_hand: false,
            low_confidence: false,
            search_error: None,
            skipped: false,
            existing: None,
            resolved_by_id: false,
            mapping_note: None,
            search_results: Vec::new(),
            monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
        };
        let alts: Vec<usize> = g.alternatives().into_iter().map(|(i, _)| i).collect();
        assert_eq!(alts, vec![0, 1, 3, 4]);
        assert_eq!(g.picked().unwrap().id, 3);
    }
}
