//! Outcome projection for the manual-import preview: what the import would
//! do to each file of a matched [`SeriesGroup`], given the library's state.
//!
//! The wizard renders one card per group from a [`GroupView`]; override
//! controls change the group and project again. The only disk access is
//! the destination-collision check on existing folders.

use std::collections::{HashMap, HashSet};

use super::replace::Replacement;
use super::{CandidateFile, ExistingSeries, ExistingTag, ImportSession, SeriesGroup};
use crate::services::library_link::pick_title;
use crate::services::recycle::human_bytes;
use crate::services::{media, naming, post_processing, source};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupKind {
    /// AniList match, not in the library: the import creates the series.
    New,
    /// AniList match that resolves to a tracked series.
    Merge,
    /// No match (or the search failed).
    NoMatch,
    /// The user excluded the whole group.
    Skipped,
}

impl GroupKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Merge => "merge",
            Self::NoMatch => "nomatch",
            Self::Skipped => "skipped",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::New => "New series",
            Self::Merge => "Already in library",
            Self::NoMatch => "No match",
            Self::Skipped => "Skipped",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    /// Would be imported.
    Import,
    /// Would be imported, and nothing replaced, though the tags have a
    /// lower quality for the episode: no file there is known to be the
    /// episode ([`Replacement::Adds`]).
    ImportBeside,
    /// Ryokan already has this episode at equal or better quality.
    AlreadyPresent,
    /// A grab for this episode is in flight.
    Downloading,
    /// Ryokan has it at lower quality; the import would replace it.
    WouldReplace,
    /// The existing tag is a manual override; never touched.
    Pinned,
    /// No episode number could be read from the filename.
    NoEpisodeNumber,
    /// Unticked by the user.
    Deselected,
    /// The group has no match.
    Unmatched,
    /// The group is skipped.
    Skipped,
    /// An untagged file already sits at the destination. Never overwritten:
    /// that would bypass the recycle bin.
    AlreadyOnDisk,
    /// A special of the series ([`CandidateFile::is_special_of`]): it goes
    /// to the Specials folder under its own name, with no episode row.
    Special,
    /// Another file in this group lands on the same destination name.
    DuplicateName,
    /// Another file, of this group or of another for the same series, holds
    /// the same episode and is the one the import takes
    /// ([`episode_losers`]).
    DuplicateEpisode,
}

impl FileStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Import | Self::ImportBeside => "import",
            Self::AlreadyPresent => "present",
            Self::Downloading => "downloading",
            Self::WouldReplace => "replace",
            Self::Pinned => "pinned",
            Self::NoEpisodeNumber => "no-episode",
            Self::Deselected => "deselected",
            Self::Unmatched => "unmatched",
            Self::Skipped => "skipped",
            Self::AlreadyOnDisk => "on-disk",
            Self::DuplicateName | Self::DuplicateEpisode => "duplicate",
            Self::Special => "special",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Import | Self::ImportBeside => "Import",
            Self::AlreadyPresent => "Already have",
            Self::Downloading => "Downloading",
            Self::WouldReplace => "Replace",
            Self::Pinned => "Pinned",
            Self::NoEpisodeNumber => "No episode number",
            Self::Deselected => "Excluded",
            Self::Unmatched => "No match",
            Self::Skipped => "Skipped",
            Self::AlreadyOnDisk => "Already on disk",
            Self::DuplicateName => "Duplicate name",
            Self::DuplicateEpisode => "Duplicate episode",
            Self::Special => "Special",
        }
    }

    /// Counts toward "will be written".
    pub fn writes(self) -> bool {
        matches!(
            self,
            Self::Import | Self::ImportBeside | Self::WouldReplace | Self::Special
        )
    }
}

#[derive(Clone, Debug)]
pub struct FileView {
    pub idx: usize,
    pub rel_path: String,
    pub file_name: String,
    /// `E07`, or `-` when no episode number parsed.
    pub episode_label: String,
    /// `was E18` when the file was renumbered, else empty.
    pub episode_note: String,
    pub quality_label: String,
    /// What Ryokan already holds, for the Replace and Already-have rows
    /// and for an Import that leaves a file beside the new one.
    pub existing_quality: String,
    pub status: FileStatus,
    pub status_class: &'static str,
    pub status_label: &'static str,
    /// Why Ryokan leaves the file out, empty for one the user excluded.
    pub reason: &'static str,
    /// Destination under the media root, empty when nothing is written.
    pub dest: String,
    /// The library's files a Replace takes away ([`super::replace`]).
    pub removes: Vec<RemovedFile>,
    pub selected: bool,
    pub size: String,
    pub size_bytes: u64,
    pub title_from_folder: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedFile {
    pub name: String,
    pub path: String,
}

impl RemovedFile {
    fn new(path: &std::path::Path) -> Self {
        let name = path.file_name().unwrap_or(path.as_os_str());
        Self {
            name: name.to_string_lossy().into_owned(),
            path: path.to_string_lossy().into_owned(),
        }
    }
}

impl FileView {
    /// `have WEB-1080p`, or `keeps WEB-1080p` where the import leaves that
    /// file beside the new one. Empty when the library has none.
    pub fn existing_label(&self) -> String {
        if self.existing_quality.is_empty() {
            return String::new();
        }
        let verb = if self.status == FileStatus::ImportBeside {
            "keeps"
        } else {
            "have"
        };
        format!("{verb} {}", self.existing_quality)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupCounts {
    pub import: usize,
    pub present: usize,
    pub downloading: usize,
    pub replace: usize,
    pub pinned: usize,
    pub no_episode: usize,
    pub deselected: usize,
    /// Specials, bound for the Specials folder.
    pub special: usize,
    /// Untagged file already at the destination, left alone.
    pub on_disk: usize,
    /// Files left out for another copy of their episode or another file
    /// with the same destination name.
    pub duplicate: usize,
    /// Bytes across the files that would be written.
    pub write_bytes: u64,
}

impl GroupCounts {
    /// Files that will be written (imports, replacements, specials), by
    /// `FileStatus::writes` like the byte total.
    pub fn writes(&self) -> usize {
        self.import + self.replace + self.special
    }
}

#[derive(Clone, Debug)]
pub struct GroupView {
    pub kind: GroupKind,
    /// Folder under the media root the files land in (for a new series,
    /// the generated name, suffixed on collision).
    pub folder_name: String,
    /// The plain name is taken (by another series row or an unowned folder),
    /// so the import suffixes it.
    pub folder_collision: bool,
    pub files: Vec<FileView>,
    pub counts: GroupCounts,
}

/// Library state the projection needs, gathered once per render.
pub struct ProjectionContext<'a> {
    pub media_root: &'a str,
    /// `series.folder_name` for every tracked series.
    pub owned_folders: &'a HashSet<String>,
    /// Top-level directories currently under the media root.
    pub disk_folders: &'a HashSet<String>,
    /// `config.title_language`.
    pub title_pref: &'a str,
    /// Naming templates: a new series' folder and the season folder.
    pub series_folder_format: &'a str,
    pub season_folder_format: &'a str,
    /// The episode-file template, for a file renamed on import
    /// ([`import_file_name`]).
    pub episode_file_format: &'a str,
}

impl ProjectionContext<'_> {
    /// Whether a tracked series has the folder `name`, in any case.
    fn owns_folder(&self, name: &str) -> bool {
        self.owned_folders
            .iter()
            .any(|f| f.eq_ignore_ascii_case(name))
    }
}

/// The folder name `series::upsert` would generate for an entry: the
/// series-folder template in the preferred title language.
pub fn default_folder_name(
    entry: &crate::services::anilist::AnimeEntry,
    ctx: &ProjectionContext<'_>,
) -> String {
    naming::series_folder(
        ctx.series_folder_format,
        ctx.title_pref,
        &naming::SeriesNames::from_entry(entry),
    )
}

/// The names of the series a group lands in: the library row's, else
/// the picked entry's.
fn group_names(group: &SeriesGroup) -> naming::SeriesNames<'_> {
    match (&group.existing, group.picked()) {
        (Some(existing), _) => naming::SeriesNames {
            title: &existing.title,
            romaji: &existing.title_romaji,
            english: &existing.title_english,
            native: &existing.title_native,
            year: existing.season_year,
        },
        (None, Some(entry)) => naming::SeriesNames::from_entry(entry),
        (None, None) => naming::SeriesNames::default(),
    }
}

/// The season folder a group's files land in.
pub fn season_folder_name(group: &SeriesGroup, ctx: &ProjectionContext<'_>) -> String {
    naming::season_folder(
        ctx.season_folder_format,
        ctx.title_pref,
        &group_names(group),
        1,
    )
}

/// The name an episode file is imported under: its own, unless that no
/// longer reads as the episode it is filed as. A renumbered file (Part 2's
/// `SPY x FAMILY - 13` is its episode 1) gets the episode template's name,
/// because every later disk check reads the name, and an upgrade or delete
/// of episode 13 would otherwise take this file.
pub fn import_file_name(
    f: &CandidateFile,
    names: &naming::SeriesNames<'_>,
    title_pref: &str,
    episode_file_format: &str,
) -> String {
    let Some(ep) = f.episode else {
        return f.file_name.clone();
    };
    let last = ep + f.episode_count.max(1) - 1;
    let reads_right = media::parse_episode_span(&f.file_name.to_lowercase()).is_some_and(|s| {
        s.first == ep && s.last.max(s.first) == last && s.season.is_none_or(|n| n == 1)
    });
    if reads_right {
        return f.file_name.clone();
    }
    let ext = std::path::Path::new(&f.file_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_string();
    let (quality_resolution, quality_source, release_group) =
        post_processing::quality_from_name(&f.file_name);
    let ctx = naming::NameContext {
        series_title: names.preferred_title(title_pref),
        series_year: names.year,
        season_number: 1,
        episode_number: ep,
        episode_last: last,
        episode_absolute: None,
        episode_title: String::new(),
        quality_resolution,
        quality_source,
        release_group,
        ext,
    };
    naming::episode_file(episode_file_format, &ctx).file_name
}

/// The folder of a series that has none yet: the plain name when no folder
/// on disk and no other series has it, else ` (2)`, ` (3)`, ... Another
/// series' folder is never free, since two series in one folder read each
/// other's files. Returns whether a suffix was needed.
pub fn unique_folder_name(base: &str, ctx: &ProjectionContext<'_>) -> (String, bool) {
    let name = crate::models::series::unique_folder_among(base.to_string(), None, |n| {
        ctx.disk_folders.contains(n) || ctx.owns_folder(n)
    });
    let suffixed = name != base;
    (name, suffixed)
}

/// The folder a new series' files land in, picked as the import picks it:
/// `series::upsert`'s name no other row has (`base (year)`, `base (2)`,
/// ...), then [`unique_folder_name`] around a stranger folder on disk.
/// Returns whether either step suffixed.
fn new_series_folder_name(
    entry: &crate::services::anilist::AnimeEntry,
    ctx: &ProjectionContext<'_>,
) -> (String, bool) {
    let base = default_folder_name(entry, ctx);
    let row_name =
        crate::models::series::unique_folder_among(base.clone(), entry.season_year, |n| {
            ctx.owns_folder(n)
        });
    let (folder, disk_suffixed) = unique_folder_name(&row_name, ctx);
    let suffixed = disk_suffixed || row_name != base;
    (folder, suffixed)
}

/// `E18`, `E05-E06` for several episodes, or `-`. No season: each AniList
/// season is its own series, and the card's chip names it.
pub fn episode_label(episode: Option<i32>, count: i32) -> String {
    match episode {
        Some(e) if count > 1 => format!("E{:02}-E{:02}", e, e + count - 1),
        Some(e) => format!("E{:02}", e),
        None => "-".to_string(),
    }
}

/// Destination for the preview, relative to the media root.
fn dest_for(media_root: &str, folder: &str, season_folder: &str, file_name: &str) -> String {
    if media_root.is_empty() || folder.is_empty() {
        return String::new();
    }
    format!("{folder}/{season_folder}/{file_name}")
}

/// The series a group's files go to, by AniList id: the library row's, else
/// the match's. Two folders of one show (its English name and its Japanese
/// one) are two groups of one series. `None` for a group that imports
/// nothing.
pub fn series_of(group: &SeriesGroup) -> Option<i64> {
    let picked = group.picked().filter(|_| !group.skipped)?;
    Some(group.existing.as_ref().map_or(picked.id, |e| e.anilist_id))
}

/// Per group, the files that hold an episode another file is taken for, so
/// two copies of one episode (720p and 1080p, `05` and `05v2`) don't both
/// import, in one group or in two for the same series. The better copy wins
/// (quality, then revision), then one whose own name gives the number over
/// one renumbered to it, then the larger file, since a cut-down clip carries
/// the episode's name and quality, else the first; a file loses when any
/// episode it holds is taken by one it does not beat.
pub fn episode_losers(groups: &[SeriesGroup]) -> Vec<HashSet<usize>> {
    let mut candidates: Vec<(i64, usize, usize)> = Vec::new();
    for (g, group) in groups.iter().enumerate() {
        let (Some(series), Some(entry)) = (series_of(group), group.picked()) else {
            continue;
        };
        candidates.extend(
            group
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| f.selected && !f.is_special_of(entry))
                .map(|(idx, _)| (series, g, idx)),
        );
    }
    candidates.sort_by_key(|(_, g, idx)| groups[*g].files[*idx].source_episode.is_some());

    let mut holder: HashMap<(i64, i32), (usize, usize)> = HashMap::new();
    let mut losers: Vec<HashSet<usize>> = vec![HashSet::new(); groups.len()];
    for (series, g, idx) in candidates {
        let f = &groups[g].files[idx];
        let rivals: HashSet<(usize, usize)> = f
            .episodes()
            .filter_map(|n| holder.get(&(series, n)).copied())
            .collect();
        let beats_all = rivals.iter().all(|(rival_group, rival)| {
            let held = &groups[*rival_group].files[*rival];
            let held_class = source::classify_release_sync(&held.file_name, None);
            let incoming = source::classify_release_sync(&f.file_name, None);
            // Only between two copies of the same episodes: a file of two is
            // larger than either alone.
            let larger_copy = held.episodes() == f.episodes()
                && held.source_episode.is_some() == f.source_episode.is_some()
                && held_class.rank() == incoming.rank()
                && f.size_bytes > held.size_bytes
                && !source::upgrade_policy::is_revision_upgrade(
                    &incoming,
                    &f.file_name,
                    &held_class,
                    &held.file_name,
                );
            larger_copy
                || source::is_valid_upgrade(&held_class, &incoming)
                || source::upgrade_policy::is_revision_upgrade(
                    &held_class,
                    &held.file_name,
                    &incoming,
                    &f.file_name,
                )
        });
        if !beats_all {
            losers[g].insert(idx);
            continue;
        }
        if !rivals.is_empty() {
            holder.retain(|_, held| !rivals.contains(held));
        }
        for (rival_group, rival) in rivals {
            losers[rival_group].insert(rival);
        }
        for n in f.episodes() {
            holder.insert((series, n), (g, idx));
        }
    }
    losers
}

/// What the library's tags say about importing one numbered file, with the
/// quality it holds for the file's episodes (empty when it holds none).
///
/// Every episode the file holds is asked about: a Replace retires the
/// library's file of each, so the new one has to beat them all.
fn episode_status(f: &CandidateFile, existing: Option<&ExistingSeries>) -> (FileStatus, String) {
    let tags: Vec<&ExistingTag> = existing
        .map(|e| f.episodes().filter_map(|n| e.tags.get(&n)).collect())
        .unwrap_or_default();
    // A failed or cleared tag holds no file.
    let on_disk: Vec<&ExistingTag> = tags
        .iter()
        .copied()
        .filter(|t| t.state == "completed")
        .collect();
    let status = if tags.iter().any(|t| t.manual_override) {
        FileStatus::Pinned
    } else if tags.iter().any(|t| t.state == "grabbed") {
        FileStatus::Downloading
    } else if on_disk.is_empty() {
        FileStatus::Import
    } else {
        let incoming = source::classify_release_sync(&f.file_name, None);
        // Quality, or the same quality in a newer revision. No group rule:
        // the user reviews the preview.
        let beats = |t: &ExistingTag| {
            source::is_valid_upgrade(&t.classification, &incoming)
                || source::upgrade_policy::is_revision_upgrade(
                    &t.classification,
                    &t.release_title,
                    &incoming,
                    &f.file_name,
                )
        };
        if on_disk.iter().all(|t| beats(t)) {
            FileStatus::WouldReplace
        } else {
            FileStatus::AlreadyPresent
        }
    };
    let mut held: Vec<&str> = Vec::new();
    for t in if on_disk.is_empty() { &tags } else { &on_disk } {
        if !held.contains(&t.quality_label.as_str()) {
            held.push(&t.quality_label);
        }
    }
    (status, held.join(", "))
}

/// The status of a file the tags say is better than the library's, once the
/// files on disk have been asked ([`super::replace`]).
fn settle_replace(replacement: &Replacement, held: &mut String) -> FileStatus {
    match replacement {
        Replacement::Retires(_) => FileStatus::WouldReplace,
        Replacement::Adds { keeps_old } => {
            if !keeps_old {
                held.clear();
            }
            FileStatus::ImportBeside
        }
        Replacement::SameFile => FileStatus::AlreadyPresent,
        Replacement::HoldsMore(episodes) => {
            held.push_str(&format!(" as {episodes}"));
            FileStatus::AlreadyPresent
        }
        Replacement::NotJudged(episodes) => {
            held.push_str(&format!(", {episodes} not classified yet"));
            FileStatus::AlreadyPresent
        }
    }
}

/// Whether the tags say `f` is better than what the library has for its
/// episodes.
pub(super) fn would_replace(f: &CandidateFile, existing: Option<&ExistingSeries>) -> bool {
    f.episode.is_some() && episode_status(f, existing).0 == FileStatus::WouldReplace
}

/// Every group's projection, for a whole review.
///
/// As the import goes group by group, a new series' folder is another
/// series' for the groups after it, and a second group of the same series
/// shares it.
pub fn project_groups(groups: &[SeriesGroup], ctx: &ProjectionContext<'_>) -> Vec<GroupView> {
    let mut owned = ctx.owned_folders.clone();
    let mut given: HashMap<i64, String> = HashMap::new();
    groups
        .iter()
        .zip(&episode_losers(groups))
        .map(|(g, losers)| {
            let series = series_of(g);
            if let Some(own) = series.and_then(|id| given.get(&id)) {
                owned.remove(own);
            }
            let ctx = ProjectionContext {
                owned_folders: &owned,
                ..*ctx
            };
            let view = project_group_among(g, losers, &ctx);
            if let Some(id) = series
                && view.kind == GroupKind::New
                && view.counts.writes() > 0
            {
                given.insert(id, view.folder_name.clone());
            }
            if let Some(own) = series.and_then(|id| given.get(&id)) {
                owned.insert(own.clone());
            }
            view
        })
        .collect()
}

/// The order a group's files land in: by episode. An old library file can be
/// numbered from the parts before the series, so a second part's episode 12
/// gets the name its old episode 1 has, and lands once that one is replaced.
pub(super) fn landing_order(files: &[CandidateFile]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by_key(|at| files[*at].episode);
    order
}

/// One group's projection when it is the only one.
#[cfg(test)]
pub fn project_group(group: &SeriesGroup, ctx: &ProjectionContext<'_>) -> GroupView {
    project_groups(std::slice::from_ref(group), ctx).remove(0)
}

/// One group's projection. `losers` is its entry of [`episode_losers`] over
/// the whole session.
pub fn project_group_among(
    group: &SeriesGroup,
    losers: &HashSet<usize>,
    ctx: &ProjectionContext<'_>,
) -> GroupView {
    let picked = group.picked();
    let kind = if group.skipped {
        GroupKind::Skipped
    } else if picked.is_none() {
        GroupKind::NoMatch
    } else if group.existing.is_some() {
        GroupKind::Merge
    } else {
        GroupKind::New
    };

    let (folder_name, folder_collision) = match (&group.existing, picked) {
        (Some(existing), _) => (existing.folder_name.clone(), false),
        (None, Some(entry)) => new_series_folder_name(entry, ctx),
        (None, None) => (String::new(), false),
    };
    let season_folder = season_folder_name(group, ctx);

    // Only a folder that exists can hold a stranger at a destination
    // path; a new series' folder doesn't, so no stat calls for those.
    let folder_on_disk = !folder_name.is_empty() && ctx.disk_folders.contains(&folder_name);
    // Destination-keyed: a special goes to the Specials folder and an
    // episode to the season folder, and one name is free in each.
    let mut names_taken: HashSet<(&str, String)> = HashSet::new();
    // What the rows so far replace: names that are free by the time the
    // rows after them land.
    let mut freed: HashSet<&std::path::Path> = HashSet::new();
    let series_names = group_names(group);
    let mut counts = GroupCounts::default();
    let mut files: Vec<FileView> = landing_order(&group.files)
        .into_iter()
        .map(|idx| {
            let f = &group.files[idx];
            let mut existing_quality = String::new();
            let replacement = group
                .existing
                .as_ref()
                .and_then(|e| e.replaces.get(&f.path));
            let mut status = match kind {
                GroupKind::Skipped => FileStatus::Skipped,
                GroupKind::NoMatch => FileStatus::Unmatched,
                GroupKind::New | GroupKind::Merge => {
                    if !f.selected {
                        FileStatus::Deselected
                    } else if f.episode.is_none() {
                        FileStatus::NoEpisodeNumber
                    } else if picked.is_some_and(|e| f.is_special_of(e)) {
                        // No tag lookup or replace decision, it goes to the
                        // Specials folder.
                        FileStatus::Special
                    } else {
                        let (status, held) = episode_status(f, group.existing.as_ref());
                        existing_quality = held;
                        match replacement {
                            Some(r) if status == FileStatus::WouldReplace => {
                                settle_replace(r, &mut existing_quality)
                            }
                            _ => status,
                        }
                    }
                }
            };
            let dest_sub = if status == FileStatus::Special {
                post_processing::SPECIALS_FOLDER
            } else {
                season_folder.as_str()
            };
            // Specials keep their own name; an episode may be renamed.
            let dest_name = if status == FileStatus::Special {
                f.file_name.clone()
            } else {
                import_file_name(f, &series_names, ctx.title_pref, ctx.episode_file_format)
            };
            // A file the Replace retires is gone when the new one lands.
            let retired: &[std::path::PathBuf] = match replacement {
                Some(Replacement::Retires(old)) => old,
                _ => &[],
            };
            let may_be_taken = match status {
                FileStatus::WouldReplace => !retired.is_empty(),
                _ => status.writes(),
            };
            if may_be_taken && folder_on_disk {
                let dest = std::path::Path::new(ctx.media_root)
                    .join(&folder_name)
                    .join(dest_sub)
                    .join(&dest_name);
                if post_processing::name_is_taken(&dest)
                    && !post_processing::files_share_inode(&f.path, &dest)
                    && !freed.contains(dest.as_path())
                    && !retired
                        .iter()
                        .any(|old| *old == dest || post_processing::files_share_inode(old, &dest))
                {
                    status = FileStatus::AlreadyOnDisk;
                }
            }
            // The losing copy is settled first: it can carry the winner's
            // name, and must not take it.
            if status.writes() && status != FileStatus::Special && losers.contains(&idx) {
                status = FileStatus::DuplicateEpisode;
            } else if status.writes() && !names_taken.insert((dest_sub, dest_name.clone())) {
                status = FileStatus::DuplicateName;
            }
            match status {
                FileStatus::Import | FileStatus::ImportBeside => counts.import += 1,
                FileStatus::AlreadyPresent => counts.present += 1,
                FileStatus::Downloading => counts.downloading += 1,
                FileStatus::WouldReplace => {
                    counts.replace += 1;
                    freed.extend(retired.iter().map(|old| old.as_path()));
                }
                FileStatus::Pinned => counts.pinned += 1,
                FileStatus::NoEpisodeNumber => counts.no_episode += 1,
                FileStatus::Deselected => counts.deselected += 1,
                FileStatus::AlreadyOnDisk => counts.on_disk += 1,
                FileStatus::DuplicateName | FileStatus::DuplicateEpisode => counts.duplicate += 1,
                FileStatus::Special => counts.special += 1,
                FileStatus::Unmatched | FileStatus::Skipped => {}
            }
            if status.writes() {
                counts.write_bytes += f.size_bytes;
            }
            let dest = if status == FileStatus::Special {
                dest_for(
                    ctx.media_root,
                    &folder_name,
                    post_processing::SPECIALS_FOLDER,
                    &dest_name,
                )
            } else if status.writes() {
                dest_for(ctx.media_root, &folder_name, &season_folder, &dest_name)
            } else {
                String::new()
            };
            FileView {
                idx,
                rel_path: f.rel_path.clone(),
                file_name: f.file_name.clone(),
                episode_label: episode_label(f.episode, f.episode_count),
                episode_note: f
                    .source_episode
                    .map(|e| format!("was E{e:02}"))
                    .unwrap_or_default(),
                quality_label: f.quality_label.clone(),
                existing_quality,
                status,
                status_class: status.as_str(),
                status_label: status.label(),
                reason: match status {
                    FileStatus::Deselected => f.unticked_for.map_or("", |u| u.why.reason()),
                    FileStatus::DuplicateEpisode => "Another copy is used.",
                    _ => "",
                },
                dest,
                removes: retired
                    .iter()
                    .filter(|_| status == FileStatus::WouldReplace)
                    .map(|old| RemovedFile::new(old))
                    .collect(),
                selected: f.selected,
                size: human_bytes(f.size_bytes),
                size_bytes: f.size_bytes,
                title_from_folder: f.title_source == super::parse::TitleSource::ParentFolder,
            }
        })
        .collect();
    files.sort_by_key(|view| view.idx);

    GroupView {
        kind,
        folder_name,
        folder_collision,
        files,
        counts,
    }
}

/// Display title for an entry in the user's preferred language.
pub fn entry_title<'a>(entry: &'a crate::services::anilist::AnimeEntry, pref: &str) -> &'a str {
    pick_title(
        pref,
        &entry.title_english,
        &entry.title_romaji,
        &entry.title_native,
    )
}

/// Roll-up across the whole preview for the summary strip.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSummary {
    pub groups: usize,
    /// Series the import would create.
    pub new_series: usize,
    pub merge: usize,
    pub no_match: usize,
    /// Unticked series, and new ones with no file to import.
    pub skipped: usize,
    pub files: usize,
    pub writes: usize,
    pub present: usize,
    pub replace: usize,
    pub no_episode: usize,
    pub unmatched_files: usize,
    pub write_bytes: u64,
    /// Series that need the user's eye: low-confidence matches and
    /// search errors on non-skipped groups.
    pub needs_attention: usize,
}

pub fn summarize(session: &ImportSession, views: &[GroupView]) -> SessionSummary {
    let mut s = SessionSummary {
        groups: session.groups.len(),
        files: session.stats.files,
        unmatched_files: session.unmatched_files.len(),
        ..Default::default()
    };
    for (g, v) in session.groups.iter().zip(views) {
        match v.kind {
            // The import creates no series it has no file for.
            GroupKind::New if v.counts.writes() == 0 => s.skipped += 1,
            GroupKind::New => s.new_series += 1,
            GroupKind::Merge => s.merge += 1,
            GroupKind::NoMatch => s.no_match += 1,
            GroupKind::Skipped => s.skipped += 1,
        }
        s.writes += v.counts.writes();
        s.present += v.counts.present;
        s.replace += v.counts.replace;
        s.no_episode += v.counts.no_episode;
        s.write_bytes += v.counts.write_bytes;
        if !g.skipped && (g.low_confidence || g.search_error.is_some()) {
            s.needs_attention += 1;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::anilist::AnimeEntry;
    use crate::services::manual_import::{CandidateFile, ExistingSeries, parse::TitleSource};
    use crate::services::source::{ClassificationResult, Resolution, Source};
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn entry(id: i64, english: &str, romaji: &str) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: romaji.into(),
            title_english: english.into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: Some(2020),
            source: "anilist".into(),
            average_score: None,
        }
    }

    fn file(name: &str, episode: Option<i32>) -> CandidateFile {
        CandidateFile {
            path: PathBuf::from(name),
            rel_path: format!("Show/{name}"),
            file_name: name.into(),
            size_bytes: 100,
            parsed_title: Some("Show".into()),
            title_source: TitleSource::Filename,
            season: None,
            episode,
            year: None,
            group: None,
            quality_label: source::classify_release_sync(name, None).label(),
            selected: true,
            unticked_for: None,
            episode_count: 1,
            special: false,
            special_by_place: false,
            source_episode: None,
        }
    }

    #[test]
    fn a_renumbered_file_is_named_for_its_new_episode() {
        let names = naming::SeriesNames {
            title: "SPY x FAMILY",
            romaji: "SPY x FAMILY",
            english: "SPY x FAMILY",
            native: "",
            year: Some(2022),
        };
        let fmt = naming::DEFAULT_EPISODE_FILE_FORMAT;
        let name_of = |f: &CandidateFile| import_file_name(f, &names, "english", fmt);
        // Absolute numbering: Part 2's episode 1 was `- 13`.
        let mut abs = file("[G] SPY x FAMILY - 13 (1080p) [ABCD1234].mkv", Some(1));
        abs.source_episode = Some(13);
        let renamed = name_of(&abs);
        let span = media::parse_episode_span(&renamed.to_lowercase()).expect("parses");
        assert_eq!((span.first, span.last.max(span.first)), (1, 1), "{renamed}");
        assert!(renamed.ends_with(".mkv"), "{renamed}");
        // A TMDB season whose number matches but isn't season 1.
        let tmdb = file("SPY x FAMILY - S02E05.mkv", Some(5));
        let renamed = name_of(&tmdb);
        let span = media::parse_episode_span(&renamed.to_lowercase()).expect("parses");
        assert_eq!((span.season.unwrap_or(1), span.first), (1, 5), "{renamed}");
        // A name that already reads right keeps it.
        let plain = file("[G] SPY x FAMILY - 05 [1080p].mkv", Some(5));
        assert_eq!(name_of(&plain), plain.file_name);
        let s1 = file("SPY x FAMILY - S01E05.mkv", Some(5));
        assert_eq!(name_of(&s1), s1.file_name);
    }

    fn group(
        files: Vec<CandidateFile>,
        candidates: Vec<AnimeEntry>,
        pick: Option<usize>,
    ) -> SeriesGroup {
        SeriesGroup {
            key: "show".into(),
            parsed_title: "Show".into(),
            season: None,
            tmdb_season: None,
            year: None,
            query: "Show".into(),
            files,
            candidates,
            pick,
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
    }

    fn stored(source: Source, res: Resolution, state: &str, pinned: bool) -> ExistingTag {
        let classification = ClassificationResult {
            source,
            resolution: res,
            ..source::classify_release_sync("", None)
        };
        ExistingTag {
            quality_label: classification.label(),
            release_title: String::new(),
            state: state.into(),
            manual_override: pinned,
            classification,
        }
    }

    fn ctx<'a>(owned: &'a HashSet<String>, disk: &'a HashSet<String>) -> ProjectionContext<'a> {
        ProjectionContext {
            media_root: "/media",
            owned_folders: owned,
            disk_folders: disk,
            title_pref: "english",
            series_folder_format: naming::DEFAULT_SERIES_FOLDER_FORMAT,
            season_folder_format: naming::DEFAULT_SEASON_FOLDER_FORMAT,
            episode_file_format: naming::DEFAULT_EPISODE_FILE_FORMAT,
        }
    }

    #[test]
    fn new_series_projects_import_rows_with_dest_and_folder() {
        let owned = HashSet::new();
        let disk = HashSet::new();
        let g = group(
            vec![
                file("[G] Show - 01 [1080p].mkv", Some(1)),
                file("[G] Show - NCOP.mkv", None),
            ],
            vec![entry(1, "Show: The Series", "Show")],
            Some(0),
        );
        let v = project_group(&g, &ctx(&owned, &disk));
        assert_eq!(v.kind, GroupKind::New);
        assert_eq!(v.folder_name, "Show_ The Series");
        assert!(!v.folder_collision);
        assert_eq!(v.files[0].status, FileStatus::Import);
        assert_eq!(v.files[0].episode_label, "E01");
        assert_eq!(
            v.files[0].dest,
            "Show_ The Series/Season 01/[G] Show - 01 [1080p].mkv"
        );
        assert_eq!(v.files[1].status, FileStatus::NoEpisodeNumber);
        assert!(v.files[1].dest.is_empty());
        assert_eq!(v.counts.import, 1);
        assert_eq!(v.counts.no_episode, 1);
        assert_eq!(v.counts.write_bytes, 100);
    }

    #[test]
    fn folder_collision_suffixes() {
        let mut disk = HashSet::new();
        disk.insert("Show".to_string());
        let owned = HashSet::new();
        let (name, collided) = unique_folder_name("Show", &ctx(&owned, &disk));
        assert_eq!(name, "Show (2)");
        assert!(collided);

        // Another series' folder is no freer than a stranger's, whether it
        // is on disk yet or not.
        let owned: HashSet<String> = ["show (2)".to_string()].into_iter().collect();
        let (name, collided) = unique_folder_name("Show", &ctx(&owned, &disk));
        assert_eq!(name, "Show (3)");
        assert!(collided);

        let (name, collided) = unique_folder_name("Other", &ctx(&owned, &disk));
        assert_eq!(name, "Other");
        assert!(!collided);

        // The suffix fits a name that is as long as a name can be.
        let long = "n".repeat(naming::MAX_COMPONENT_BYTES);
        let disk: HashSet<String> = [long.clone()].into_iter().collect();
        let (name, _) = unique_folder_name(&long, &ctx(&owned, &disk));
        assert!(name.ends_with(" (2)"), "{name}");
        assert!(name.len() <= naming::MAX_COMPONENT_BYTES, "{name}");
    }

    /// Two series called Dororo in English and a stranger's `Dororo` in the
    /// media root: the review gives each a folder of its own, as the import
    /// does. A second folder of the first one is the same series.
    #[test]
    fn new_series_of_one_review_do_not_share_a_folder() {
        let owned = HashSet::new();
        let disk: HashSet<String> = ["Dororo".to_string()].into_iter().collect();
        let of = |name: &str, episode: i32, id: i64, year: i32| {
            let mut e = entry(id, "Dororo", "Dororo");
            e.season_year = Some(year);
            group(vec![file(name, Some(episode))], vec![e], Some(0))
        };
        let groups = [
            of("Dororo - 01.mkv", 1, 101347, 2019),
            of("Dororo (1969) - 01.mkv", 1, 5760, 1969),
            of("Dororo - 02.mkv", 2, 101347, 2019),
        ];
        let views = project_groups(&groups, &ctx(&owned, &disk));
        let folders: Vec<&str> = views.iter().map(|v| v.folder_name.as_str()).collect();
        assert_eq!(folders, vec!["Dororo (2)", "Dororo (3)", "Dororo (2)"]);

        // A group that writes nothing takes no folder.
        let mut left_out = groups.clone();
        left_out[0].files[0].selected = false;
        left_out[2].files[0].selected = false;
        let views = project_groups(&left_out, &ctx(&owned, &disk));
        assert_eq!(views[1].folder_name, "Dororo (2)");
    }

    /// A Replace takes the library's file of every episode the new file
    /// holds, so each of them is judged.
    #[test]
    fn a_file_of_two_episodes_is_judged_against_both() {
        let tag = |release: &str, state: &str| {
            let classification = source::classify_release_sync(release, None);
            ExistingTag {
                quality_label: classification.label(),
                release_title: release.into(),
                state: state.into(),
                manual_override: false,
                classification,
            }
        };
        let dvd = "[Group] Bleach - 014 [DVD 480p].mkv";
        let remux = "[Group] Bleach - 015 [BD 1080p Remux].mkv";
        let status_of = |first: Option<ExistingTag>, second: Option<ExistingTag>| {
            let mut f = file("[Group] Bleach - 014-015 [WEB 720p].mkv", Some(14));
            f.episode_count = 2;
            let mut g = group(vec![f], vec![entry(1, "Show", "Show")], Some(0));
            g.existing = Some(ExistingSeries {
                episodes: None,
                id: 5,
                anilist_id: 1,
                title: "Show".into(),
                title_romaji: "Show".into(),
                title_english: "Show".into(),
                title_native: String::new(),
                folder_name: "Show".into(),
                season_year: Some(2004),
                tags: [(14, first), (15, second)]
                    .into_iter()
                    .filter_map(|(n, t)| Some((n, t?)))
                    .collect(),
                replaces: HashMap::new(),
            });
            let (owned, disk) = (HashSet::new(), HashSet::new());
            let v = project_group(&g, &ctx(&owned, &disk)).files.remove(0);
            (v.status, v.existing_quality)
        };
        let done = |release: &str| Some(tag(release, "completed"));

        let (status, have) = status_of(done(dvd), done(remux));
        assert_eq!(status, FileStatus::AlreadyPresent);
        assert_eq!(have, "DVD-480p, BD-1080p Remux");
        assert_eq!(
            status_of(done(remux), done(dvd)).0,
            FileStatus::AlreadyPresent
        );
        assert_eq!(
            status_of(done(dvd), done(dvd)),
            (FileStatus::WouldReplace, "DVD-480p".to_string())
        );
        // An episode with no file asks for nothing.
        assert_eq!(status_of(done(dvd), None).0, FileStatus::WouldReplace);
        assert_eq!(status_of(None, done(dvd)).0, FileStatus::WouldReplace);
        assert_eq!(status_of(None, done(remux)).0, FileStatus::AlreadyPresent);
        assert_eq!(
            status_of(done(dvd), Some(tag(remux, "failed"))),
            (FileStatus::WouldReplace, "DVD-480p".to_string())
        );
        assert_eq!(status_of(None, None).0, FileStatus::Import);
        // A download on its way for either one is waited for.
        assert_eq!(
            status_of(done(dvd), Some(tag(remux, "grabbed"))).0,
            FileStatus::Downloading
        );
    }

    /// A link at the destination whose target is offline is a file the
    /// import must not take the place of.
    #[cfg(unix)]
    #[test]
    fn a_link_to_an_offline_drive_counts_as_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let name = "[G] Show - 01 [1080p].mkv";
        let season = tmp.path().join("Show/Season 01");
        std::fs::create_dir_all(&season).unwrap();
        std::os::unix::fs::symlink("/mnt/offline-drive/Show - 01.mkv", season.join(name)).unwrap();
        let mut g = group(
            vec![
                file(name, Some(1)),
                file("[G] Show - 02 [1080p].mkv", Some(2)),
            ],
            vec![entry(1, "Show", "Show")],
            Some(0),
        );
        g.existing = Some(ExistingSeries {
            episodes: None,
            id: 5,
            anilist_id: 1,
            title: "Show".into(),
            title_romaji: "Show".into(),
            title_english: "Show".into(),
            title_native: String::new(),
            folder_name: "Show".into(),
            season_year: Some(2020),
            tags: HashMap::new(),
            replaces: HashMap::new(),
        });
        let owned: HashSet<String> = ["Show".to_string()].into_iter().collect();
        let mut c = ctx(&owned, &owned);
        let root = tmp.path().to_string_lossy().into_owned();
        c.media_root = &root;
        let v = project_group(&g, &c);
        assert_eq!(v.files[0].status, FileStatus::AlreadyOnDisk);
        assert_eq!(v.files[1].status, FileStatus::Import);
    }

    #[test]
    fn a_new_series_never_lands_in_another_series_folder() {
        // Another row owns `Show`, so the new row gets `Show (2020)` and
        // "Already on disk" must look there.
        let owned: HashSet<String> = ["show".to_string()].into_iter().collect();
        let disk: HashSet<String> = ["Show".to_string()].into_iter().collect();
        let g = group(
            vec![file("[G] Show - 01 [1080p].mkv", Some(1))],
            vec![entry(1, "Show", "Show")],
            Some(0),
        );
        let v = project_group(&g, &ctx(&owned, &disk));
        assert_eq!(v.kind, GroupKind::New);
        assert_eq!(v.folder_name, "Show (2020)");
        assert!(v.folder_collision);
        assert_eq!(
            v.files[0].dest,
            "Show (2020)/Season 01/[G] Show - 01 [1080p].mkv"
        );
    }

    #[test]
    fn merge_projects_present_replace_pinned_downloading() {
        let owned = HashSet::new();
        let disk = HashSet::new();
        let mut tags = HashMap::new();
        tags.insert(
            1,
            stored(Source::BluRay, Resolution::R1080p, "completed", false),
        );
        tags.insert(
            2,
            stored(Source::Web, Resolution::R720p, "completed", false),
        );
        tags.insert(3, stored(Source::Web, Resolution::R720p, "completed", true));
        tags.insert(4, stored(Source::Web, Resolution::R1080p, "grabbed", false));
        tags.insert(5, stored(Source::Web, Resolution::R1080p, "failed", false));
        let mut g = group(
            vec![
                file("[G] Show - 01 [WEB 1080p].mkv", Some(1)),
                file("[G] Show - 02 [BD 1080p].mkv", Some(2)),
                file("[G] Show - 03 [BD 1080p].mkv", Some(3)),
                file("[G] Show - 04 [BD 1080p].mkv", Some(4)),
                file("[G] Show - 05 [BD 1080p].mkv", Some(5)),
                file("[G] Show - 06 [BD 1080p].mkv", Some(6)),
            ],
            vec![entry(1, "Show", "Show")],
            Some(0),
        );
        g.existing = Some(ExistingSeries {
            episodes: None,
            id: 7,
            anilist_id: 1,
            title: "Show".into(),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            season_year: None,
            folder_name: "Show Folder".into(),
            tags,
            replaces: HashMap::new(),
        });
        let v = project_group(&g, &ctx(&owned, &disk));
        assert_eq!(v.kind, GroupKind::Merge);
        assert_eq!(v.folder_name, "Show Folder");
        let statuses: Vec<FileStatus> = v.files.iter().map(|f| f.status).collect();
        assert_eq!(
            statuses,
            vec![
                FileStatus::AlreadyPresent,
                FileStatus::WouldReplace,
                FileStatus::Pinned,
                FileStatus::Downloading,
                FileStatus::Import,
                FileStatus::Import,
            ]
        );
        assert_eq!(v.files[0].existing_quality, "BD-1080p");
        assert_eq!(
            v.files[1].dest,
            "Show Folder/Season 01/[G] Show - 02 [BD 1080p].mkv"
        );
        assert_eq!(v.counts.present, 1);
        assert_eq!(v.counts.replace, 1);
        assert_eq!(v.counts.pinned, 1);
        assert_eq!(v.counts.downloading, 1);
        assert_eq!(v.counts.import, 2);
        assert_eq!(v.counts.writes(), 3);
    }

    #[test]
    fn stranger_at_the_destination_and_duplicate_names_are_never_written() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        let season = media.join("Show Folder").join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        // An untagged file already at the destination name (a drop-in
        // the classify sweep hasn't seen), and a source file that is
        // a hardlink of its destination (a prior import: fine).
        std::fs::write(season.join("[G] Show - 01 [BD 1080p].mkv"), b"stranger").unwrap();
        let src_linked = tmp.path().join("src").join("[G] Show - 02 [BD 1080p].mkv");
        std::fs::create_dir_all(src_linked.parent().unwrap()).unwrap();
        std::fs::write(&src_linked, b"same").unwrap();
        std::fs::hard_link(&src_linked, season.join("[G] Show - 02 [BD 1080p].mkv")).unwrap();

        let mut f1 = file("[G] Show - 01 [BD 1080p].mkv", Some(1));
        f1.path = tmp.path().join("src").join("[G] Show - 01 [BD 1080p].mkv");
        std::fs::write(&f1.path, b"incoming").unwrap();
        let mut f2 = file("[G] Show - 02 [BD 1080p].mkv", Some(2));
        f2.path = src_linked.clone();
        let mut f3 = file("[G] Show - 03 [BD 1080p].mkv", Some(3));
        f3.path = tmp
            .path()
            .join("src")
            .join("a")
            .join("[G] Show - 03 [BD 1080p].mkv");
        // The same name in another folder of the source: both read as
        // episode 3.
        let mut f3b = file("[G] Show - 03 [BD 1080p].mkv", Some(3));
        f3b.path = tmp
            .path()
            .join("src")
            .join("b")
            .join("[G] Show - 03 [BD 1080p].mkv");

        let mut g = group(
            vec![f1, f2, f3, f3b],
            vec![entry(1, "Show", "Show")],
            Some(0),
        );
        g.existing = Some(ExistingSeries {
            episodes: None,
            id: 7,
            anilist_id: 1,
            title: "Show".into(),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            season_year: None,
            folder_name: "Show Folder".into(),
            tags: HashMap::new(),
            replaces: HashMap::new(),
        });
        let owned: HashSet<String> = ["Show Folder".to_string()].into_iter().collect();
        let disk: HashSet<String> = ["Show Folder".to_string()].into_iter().collect();
        let media_s = media.to_string_lossy().into_owned();
        let ctx = ProjectionContext {
            media_root: &media_s,
            owned_folders: &owned,
            disk_folders: &disk,
            title_pref: "english",
            series_folder_format: naming::DEFAULT_SERIES_FOLDER_FORMAT,
            season_folder_format: naming::DEFAULT_SEASON_FOLDER_FORMAT,
            episode_file_format: naming::DEFAULT_EPISODE_FILE_FORMAT,
        };
        let v = project_group(&g, &ctx);
        let statuses: Vec<FileStatus> = v.files.iter().map(|f| f.status).collect();
        assert_eq!(
            statuses,
            vec![
                FileStatus::AlreadyOnDisk,
                FileStatus::Import,
                FileStatus::Import,
                FileStatus::DuplicateEpisode,
            ]
        );
        assert_eq!(v.counts.on_disk, 1);
        assert_eq!(v.counts.duplicate, 1);
        assert_eq!(v.counts.writes(), 2);
        assert!(v.files[0].dest.is_empty(), "nothing written for a stranger");
    }

    #[test]
    fn two_files_for_one_episode_import_once() {
        // A 720p and a 1080p copy of one episode don't both import.
        let tmp = tempfile::tempdir().unwrap();
        let media_s = tmp.path().to_string_lossy().into_owned();
        let none: HashSet<String> = HashSet::new();
        let ctx = ProjectionContext {
            media_root: &media_s,
            owned_folders: &none,
            disk_folders: &none,
            title_pref: "english",
            series_folder_format: naming::DEFAULT_SERIES_FOLDER_FORMAT,
            season_folder_format: naming::DEFAULT_SEASON_FOLDER_FORMAT,
            episode_file_format: naming::DEFAULT_EPISODE_FILE_FORMAT,
        };
        let mut both = file("[G] Show - 05-06 [WEB 720p].mkv", Some(5));
        both.episode_count = 2;
        let g = group(
            vec![
                file("[G] Show - 04 [WEB 720p].mkv", Some(4)),
                file("[G] Show - 05 [WEB 720p].mkv", Some(5)),
                // The better copy wins the episode, whichever comes first.
                file("[H] Show - 05 [BD 1080p].mkv", Some(5)),
                file("[H] Show - 05v2 [BD 1080p].mkv", Some(5)),
                // A file holding an episode that is taken, and another.
                both,
            ],
            vec![entry(1, "Show", "Show")],
            Some(0),
        );
        let v = project_group(&g, &ctx);
        let statuses: Vec<FileStatus> = v.files.iter().map(|f| f.status).collect();
        assert_eq!(
            statuses,
            vec![
                FileStatus::Import,
                FileStatus::DuplicateEpisode,
                FileStatus::DuplicateEpisode,
                FileStatus::Import,
                FileStatus::DuplicateEpisode,
            ]
        );
        assert_eq!(v.counts.duplicate, 3);
        assert_eq!(v.counts.writes(), 2);
    }

    #[test]
    fn of_two_like_copies_the_larger_one_imports() {
        let none: HashSet<String> = HashSet::new();
        let ctx = ctx(&none, &none);
        let statuses = |files: Vec<(&str, u64)>| -> Vec<FileStatus> {
            let files = files
                .into_iter()
                .map(|(name, size)| {
                    let mut f = file(name, Some(3));
                    f.size_bytes = size;
                    f
                })
                .collect();
            let g = group(files, vec![entry(1, "Show", "Show")], Some(0));
            project_group(&g, &ctx)
                .files
                .iter()
                .map(|f| f.status)
                .collect()
        };
        use FileStatus::{DuplicateEpisode, Import};
        // A renumbered pair gets one name from the template; the clip must
        // not take it from the episode.
        assert_eq!(
            statuses(vec![
                ("Show.S02E03.1080p.WEB.H264.clip.mkv", 7),
                ("Show.S02E03.1080p.WEB.H264.mkv", 376),
            ]),
            [DuplicateEpisode, Import]
        );
        // Size never outweighs quality or a newer revision.
        assert_eq!(
            statuses(vec![
                ("Show - 03 [BD 1080p].mkv", 7),
                ("Show - 03 [WEB 720p].mkv", 376),
            ]),
            [Import, DuplicateEpisode]
        );
        assert_eq!(
            statuses(vec![
                ("Show - 03v2 [BD 1080p].mkv", 7),
                ("Show - 03 [BD 1080p].mkv", 376),
            ]),
            [Import, DuplicateEpisode]
        );
    }

    #[test]
    fn two_groups_of_one_series_import_an_episode_once() {
        let none: HashSet<String> = HashSet::new();
        let ctx = ctx(&none, &none);
        let one = |name: &str, series: i64| {
            let files = vec![file(name, Some(3))];
            group(files, vec![entry(series, "Show", "Show")], Some(0))
        };
        let statuses = |groups: &[SeriesGroup]| -> Vec<FileStatus> {
            project_groups(groups, &ctx)
                .iter()
                .flat_map(|v| v.files.iter().map(|f| f.status))
                .collect()
        };
        use FileStatus::{Deselected, DuplicateEpisode, Import, Skipped};

        // The better copy, whichever card comes first.
        let (bd, web) = ("Show - 03 [BD 1080p].mkv", "Sho - 03 [WEB 720p].mkv");
        let mut groups = [one(bd, 1), one(web, 1)];
        assert_eq!(statuses(&groups), [Import, DuplicateEpisode]);
        assert_eq!(
            statuses(&[one(web, 1), one(bd, 1)]),
            [DuplicateEpisode, Import]
        );
        let reasons = |groups: &[SeriesGroup]| -> Vec<&'static str> {
            let views = project_groups(groups, &ctx);
            views.iter().map(|v| v.files[0].reason).collect()
        };
        assert_eq!(reasons(&groups), ["", "Another copy is used."]);
        // Left out, its file or its card, it makes room for the other.
        groups[0].files[0].selected = false;
        assert_eq!(statuses(&groups), [Deselected, Import]);
        assert_eq!(reasons(&groups), ["", ""], "the user left it out");
        groups[0].files[0].selected = true;
        groups[0].skipped = true;
        assert_eq!(statuses(&groups), [Skipped, Import]);
        // Another series' episode 3 is another episode.
        assert_eq!(statuses(&[one(bd, 1), one(web, 2)]), [Import, Import]);

        // Of two like copies, the one whose own name says 3.
        let mut renumbered = one("Show - 15 [WEB 720p].mkv", 1);
        renumbered.files[0].source_episode = Some(15);
        assert_eq!(
            statuses(&[renumbered, one(web, 1)]),
            [DuplicateEpisode, Import]
        );
    }

    #[test]
    fn a_special_and_an_episode_may_share_a_file_name() {
        // Names are taken per destination folder: a `Specials/` file and a
        // `Season 01/` file with one name both write.
        let owned = HashSet::new();
        let disk = HashSet::new();
        let ctx = ProjectionContext {
            media_root: "/media",
            owned_folders: &owned,
            disk_folders: &disk,
            title_pref: "english",
            series_folder_format: naming::DEFAULT_SERIES_FOLDER_FORMAT,
            season_folder_format: naming::DEFAULT_SEASON_FOLDER_FORMAT,
            episode_file_format: naming::DEFAULT_EPISODE_FILE_FORMAT,
        };
        let episode = file("[G] Show - 01 [BD 1080p].mkv", Some(1));
        let mut special = file("[G] Show - 01 [BD 1080p].mkv", Some(1));
        special.special = true;
        special.rel_path = "Show/Specials/[G] Show - 01 [BD 1080p].mkv".into();
        let mut second_special = special.clone();
        second_special.rel_path = "Show/Extras/[G] Show - 01 [BD 1080p].mkv".into();
        let g = group(
            vec![episode, special, second_special],
            vec![entry(1, "Show", "Show")],
            Some(0),
        );
        let v = project_group(&g, &ctx);
        let statuses: Vec<FileStatus> = v.files.iter().map(|f| f.status).collect();
        assert_eq!(
            statuses,
            vec![
                FileStatus::Import,
                FileStatus::Special,
                FileStatus::DuplicateName,
            ]
        );
        assert_eq!(v.counts.duplicate, 1);
        assert_eq!(v.counts.writes(), 2);
    }

    #[test]
    fn a_special_by_place_is_no_episode_of_any_format() {
        let owned = HashSet::new();
        let disk = HashSet::new();
        let status = |rel: &str, format: &str, title: &str| {
            let parsed = super::super::parse::parse_file(std::path::Path::new(rel));
            let mut f = file(rel.rsplit('/').next().unwrap(), parsed.episode);
            f.special = parsed.special;
            f.special_by_place = parsed.special_by_place;
            let mut picked = entry(1, title, title);
            picked.format = format.into();
            let g = group(vec![f], vec![picked], Some(0));
            project_group(&g, &ctx(&owned, &disk)).files[0].status
        };
        let kept = "Show/Season 00/Show - S00E02.mkv";
        for format in ["TV", "ONA", "OVA", "SPECIAL", "MOVIE"] {
            assert_eq!(status(kept, format, "Show"), FileStatus::Special);
        }
        assert_eq!(
            status("Show/Season 00/Show - 02.mkv", "TV", "Show"),
            FileStatus::Special
        );
        // The entry for the specials, picked by hand.
        assert_eq!(status(kept, "ONA", "Show Specials"), FileStatus::Import);
        // A marker in the name alone is an OVA entry's own.
        let named = "Show/Show - OVA 02.mkv";
        assert_eq!(status(named, "OVA", "Show"), FileStatus::Import);
        assert_eq!(status(named, "TV", "Show"), FileStatus::Special);
    }

    #[test]
    fn deselected_skipped_and_nomatch_rows() {
        let owned = HashSet::new();
        let disk = HashSet::new();
        let mut g = group(
            vec![
                file("Show - 01.mkv", Some(1)),
                file("Show - 02.mkv", Some(2)),
            ],
            vec![entry(1, "Show", "Show")],
            Some(0),
        );
        g.files[1].selected = false;
        let v = project_group(&g, &ctx(&owned, &disk));
        assert_eq!(v.files[1].status, FileStatus::Deselected);
        assert_eq!(v.counts.deselected, 1);
        assert_eq!(v.counts.import, 1);

        g.skipped = true;
        let v = project_group(&g, &ctx(&owned, &disk));
        assert_eq!(v.kind, GroupKind::Skipped);
        assert!(v.files.iter().all(|f| f.status == FileStatus::Skipped));
        assert_eq!(v.counts.writes(), 0);

        g.skipped = false;
        g.pick = None;
        let v = project_group(&g, &ctx(&owned, &disk));
        assert_eq!(v.kind, GroupKind::NoMatch);
        assert!(v.files.iter().all(|f| f.status == FileStatus::Unmatched));
        assert!(v.folder_name.is_empty());
    }
}
