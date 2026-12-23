//! What a Replace does with the library's own files.
//!
//! The quality tags say a file is better than what the library has. Which
//! files on disk that is, and whether any may go, is asked here: by the
//! review before it says Replace, and by the import again before the first
//! file of a card lands.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::{CandidateFile, ExistingSeries, preview};
use crate::models::{config, series};
use crate::services::media::{self, EpisodeFile};
use crate::services::own_season::TakenNames;
use crate::services::post_processing::{self, ReleaseNames};
use crate::services::{library_root, naming};

/// What the library has for the episodes being imported.
#[derive(Clone, Debug, Default)]
pub struct Library {
    files: Vec<LibraryFile>,
    /// The files that have the name an import gives one of its own, in this
    /// container or another, and are something else ([`TakenNames`]).
    something_else: HashSet<PathBuf>,
}

/// A library file that holds an episode being imported.
#[derive(Clone, Debug)]
pub struct LibraryFile {
    pub file: EpisodeFile,
    pub path: PathBuf,
    /// The series' own by its season, as opposed to one whose season is
    /// unclear.
    own: bool,
    /// Its name says it is the episode (`post_processing::split_by_own_name`),
    /// and it is neither `unsure` nor a `commentary`.
    pub named: bool,
    /// It is or may be something else than its name says ([`TakenNames`]).
    pub unsure: bool,
    /// A commentary kept beside its episode
    /// ([`TakenNames::is_commentary_beside`]) or beside a file under the new
    /// one's name. It stays, and says nothing of the other files.
    pub commentary: bool,
}

/// What importing a file that beats the library's quality does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Replacement {
    /// These files go, and the new one takes their place.
    Retires(Vec<PathBuf>),
    /// Nothing goes and the new file is added. `keeps_old`: a file numbered
    /// like the episode is there, and is not known to be the episode.
    Adds { keeps_old: bool },
    /// The library's file is the one being imported.
    SameFile,
    /// The library's file holds these episodes, more than the new one does.
    HoldsMore(String),
    /// The library's file for these episodes has no quality on record, so
    /// nothing compared it with the new one.
    NotJudged(String),
}

impl Replacement {
    /// Whether the import, which asks again, takes what the review `showed`
    /// would go, less what is gone by now. Another card of the series can
    /// have landed files since, which changes how the old ones read.
    pub fn is_as_shown(&self, showed: &Replacement) -> bool {
        let Replacement::Retires(showed) = showed else {
            return !matches!(self, Replacement::Retires(_));
        };
        let taken: &[PathBuf] = match self {
            Replacement::Retires(old) => old,
            Replacement::Adds { .. } => &[],
            _ => return true,
        };
        taken.iter().all(|path| showed.contains(path))
            && showed
                .iter()
                .all(|path| taken.contains(path) || !post_processing::name_is_taken(path))
    }
}

/// The episodes of a file being imported, and where it goes.
pub type Wanted = (Range<i32>, PathBuf);

/// The series' files that hold any of `wanted`, read through the library
/// scanner, so `Show - 07.mkv` is found as well as `S01E07`, and so is `Show
/// Picture Drama 07`. A file known to be another season's, or another
/// series', is not among them (`services::own_season`).
///
/// For all of a card's files at once, before any of them lands: files named
/// alike are read together ([`TakenNames`]), and once a second part's new
/// `S01E01` is there, its old `S01E13` no longer reads as episode 2.
pub async fn library_files(
    db: &SqlitePool,
    media_root: &str,
    row: &series::Series,
    wanted: &[Wanted],
) -> Library {
    let scanned = media::scan_series_folder(media_root, &row.folder_name).await;
    let imports = ReleaseNames::load(db, row.id).await;
    let known = TakenNames::load(db, row, &scanned, &imports).await;
    let root = Path::new(media_root).join(&row.folder_name);
    let mut found = Vec::new();
    let own_files = known.own(&scanned, &imports);
    let is_beside_the_name = |f: &EpisodeFile| {
        f.is_commentary()
            && wanted.iter().any(|(episodes, dest)| {
                holds_any(f, episodes)
                    && *dest != root.join(&f.filename)
                    && post_processing::name_is_taken(dest)
            })
    };
    let unclear = known.unclear().cloned().collect();
    for (files, own) in [(own_files, true), (unclear, false)] {
        let holding = files
            .into_iter()
            .filter(|f| wanted.iter().any(|(episodes, _)| holds_any(f, episodes)))
            .collect();
        let (named, others) = post_processing::split_by_own_name(db, row, holding).await;
        for (files, named) in [(named, true), (others, false)] {
            found.extend(files.into_iter().map(|file| {
                let unsure =
                    known.is_something_else(&file.filename, file.episodes(), &scanned, &imports);
                let commentary = known.is_commentary_beside(&file, &scanned, &imports)
                    || is_beside_the_name(&file);
                LibraryFile {
                    path: root.join(&file.filename),
                    own,
                    named: named && !unsure && !commentary,
                    unsure,
                    commentary,
                    file,
                }
            }));
        }
    }
    let mut new_names: HashMap<PathBuf, Vec<&Range<i32>>> = HashMap::new();
    for (episodes, dest) in wanted {
        let name = dest.with_extension("");
        new_names.entry(name).or_default().push(episodes);
    }
    let something_else = scanned
        .iter()
        .filter(|file| {
            let name = root.join(&file.filename).with_extension("");
            new_names.get(&name).into_iter().flatten().any(|episodes| {
                let episodes = episodes.start..=episodes.end - 1;
                known.is_something_else(&file.filename, episodes, &scanned, &imports)
            })
        })
        .map(|file| root.join(&file.filename))
        .collect();
    Library {
        files: found,
        something_else,
    }
}

fn holds_any(file: &EpisodeFile, episodes: &Range<i32>) -> bool {
    file.episode_number < episodes.end && file.episode_last >= episodes.start
}

impl Library {
    /// The files in the slot of `episodes`. One whose season is unclear
    /// counts only when the series has none of its own there.
    pub fn in_slot(&self, episodes: &Range<i32>) -> Vec<&LibraryFile> {
        let of = |own: bool| -> Vec<&LibraryFile> {
            self.files
                .iter()
                .filter(|f| f.own == own && holds_any(&f.file, episodes))
                .collect()
        };
        let own = of(true);
        if own.is_empty() { of(false) } else { own }
    }
}

/// Where the import puts `f`, a file of the library series `row`.
pub fn destination(
    cfg: &config::Config,
    media_root: &str,
    row: &series::Series,
    f: &CandidateFile,
) -> PathBuf {
    let names = naming::SeriesNames::from_series(row);
    Path::new(media_root)
        .join(&row.folder_name)
        .join(naming::season_folder(
            &cfg.season_folder_format,
            &cfg.title_language,
            &names,
            1,
        ))
        .join(preview::import_file_name(
            f,
            &names,
            &cfg.title_language,
            &cfg.episode_file_format,
        ))
}

/// What importing `f` at `dest` does with the `library`'s files. `on_record`:
/// the episodes the tags have a quality for. Blocking, a few stats.
pub fn decide(
    f: &CandidateFile,
    dest: &Path,
    library: &Library,
    on_record: &HashSet<i32>,
) -> Replacement {
    let episodes = f.episodes();
    let slot = library.in_slot(&episodes);
    // A rescan of a hardlinked import whose tag reads lower than its name.
    if slot
        .iter()
        .map(|l| l.path.as_path())
        .chain([dest])
        .any(|path| post_processing::files_share_inode(&f.path, path))
    {
        return Replacement::SameFile;
    }
    // Only the files whose own names say they are the episode: a special,
    // an extra or another season's file that reads as the same number stays.
    // A name the template gives the new file says it too, as in
    // post-processing: `02.mkv` reads as nothing alone. Not when another
    // file there says it is the episode, which the tag is then about, nor
    // when the file under the name is something else. A name the new file
    // brought along says no more than it does on the old one.
    let gives_the_name = dest.file_name() != Some(OsStr::new(&f.file_name))
        && !slot.iter().any(|l| l.named && l.path != dest);
    let is_given = |path: &Path| {
        gives_the_name
            && path.with_extension("") == dest.with_extension("")
            && !library.something_else.contains(path)
            && !slot.iter().any(|l| l.commentary && l.path == path)
    };
    let mut old: Vec<(&Path, Range<i32>)> = slot
        .iter()
        .filter(|l| l.named || is_given(&l.path))
        .map(|l| {
            let held = l.file.episode_number..l.file.episode_last + 1;
            (l.path.as_path(), held)
        })
        .collect();
    // Not in the slot when the scan reads no episode off the name.
    if is_given(dest)
        && old.iter().all(|(path, _)| *path != dest)
        && std::fs::symlink_metadata(dest).is_ok_and(|there| !there.is_dir())
    {
        old.push((dest, episodes.clone()));
    }
    if old.is_empty() {
        return Replacement::Adds {
            keeps_old: !slot.is_empty(),
        };
    }
    let label = |held: &Range<i32>| preview::episode_label(Some(held.start), held.end - held.start);
    // As in post-processing: the episodes the new file does not hold would
    // go with the old one.
    if let Some((_, held)) = old
        .iter()
        .find(|(_, held)| held.start < episodes.start || held.end > episodes.end)
    {
        return Replacement::HoldsMore(label(held));
    }
    if let Some((_, held)) = old
        .iter()
        .find(|(_, held)| !held.clone().all(|n| on_record.contains(&n)))
    {
        return Replacement::NotJudged(label(held));
    }
    Replacement::Retires(
        old.into_iter()
            .map(|(path, _)| path.to_path_buf())
            .collect(),
    )
}

/// [`decide`] for each of a group's files whose quality beats the library's,
/// by the file's path. One that is left out was not settled: the library
/// could not be read, and the tags' word stands until the import asks.
pub(super) async fn decide_all(
    db: &SqlitePool,
    row: &series::Series,
    files: &[CandidateFile],
    existing: &ExistingSeries,
) -> HashMap<PathBuf, Replacement> {
    let better: Vec<&CandidateFile> = files
        .iter()
        .filter(|f| preview::would_replace(f, Some(existing)))
        .collect();
    if better.is_empty() {
        return HashMap::new();
    }
    let Some(cfg) = config::get_config(db).await.ok().flatten() else {
        return HashMap::new();
    };
    let media_root = cfg.media_root.trim();
    let wanted: Vec<Wanted> = better
        .iter()
        .map(|f| (f.episodes(), destination(&cfg, media_root, row, f)))
        .collect();
    let library = library_files(db, media_root, row, &wanted).await;
    let all_found = wanted.iter().all(|(w, _)| !library.in_slot(w).is_empty());
    let is_known = all_found || {
        let folder =
            (!row.folder_name.is_empty()).then(|| Path::new(media_root).join(&row.folder_name));
        library_root::media_root_is_there(db, &cfg).await
            && post_processing::folder_is_known(media_root, folder.as_deref()).await
    };
    let better: Vec<(CandidateFile, PathBuf)> = better
        .into_iter()
        .zip(wanted)
        .map(|(f, (_, dest))| (f.clone(), dest))
        .collect();
    let on_record = existing.on_record();
    tokio::task::spawn_blocking(move || {
        better
            .into_iter()
            .filter(|(f, _)| is_known || !library.in_slot(&f.episodes()).is_empty())
            .map(|(f, dest)| {
                let decision = decide(&f, &dest, &library, &on_record);
                (f.path, decision)
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}
