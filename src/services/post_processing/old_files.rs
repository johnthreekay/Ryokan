//! The library's files in the place of a new one, and which of them it
//! replaces.
//!
//! The one place that decides it. An import asks for each file it places
//! (`import::slot`), and for all of a pack before the first (`retire`).
//! Library Import asks for its review, and again before it imports
//! (`manual_import::replace`). Whether the new file may replace them is
//! theirs to say: it can be no upgrade, or hold fewer episodes.
//!
//! What is replaced leaves the library, so a file is taken only when it is
//! known to be the episode. One kept for nothing costs less than one deleted.

use std::collections::HashSet;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::episode_names::EpisodeNames;
use super::{ReleaseNames, split_by_own_name};
use crate::models::log::LogCategory;
use crate::models::{config, series};
use crate::services::logger;
use crate::services::media::{self, EpisodeFile};
use crate::services::own_season::TakenNames;

/// A file on its way into the library.
pub(crate) struct NewFile {
    pub(crate) episodes: RangeInclusive<i32>,
    pub(crate) path: PathBuf,
    /// The episode template gave it its name, which then says that the file
    /// there is the episode. A name it brought along does not.
    pub(crate) named_by_template: bool,
}

/// What a library file is to the new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    /// It is the episode.
    Replaced,
    /// A commentary kept beside the episode
    /// ([`TakenNames::is_commentary_beside`]), or beside a file under the
    /// new one's name. It stays, and says nothing of the other files.
    Commentary,
    /// It is or may be something else than its name says ([`TakenNames`]).
    Unsure,
    /// Its season may be another series' ([`TakenNames::unclear`]). Listed
    /// only where none of the files is the series' own.
    Unclear,
    /// Its name does not say it is the episode.
    Unnamed,
}

#[derive(Clone, Debug)]
pub(crate) struct OldFile {
    pub(crate) path: PathBuf,
    /// Below the series folder.
    pub(crate) name: String,
    pub(crate) episodes: RangeInclusive<i32>,
    pub(crate) standing: Standing,
}

impl OldFile {
    /// Some of its episodes would go with it for good.
    pub(crate) fn holds_more_than(&self, episodes: &RangeInclusive<i32>) -> bool {
        self.episodes.start() < episodes.start() || self.episodes.end() > episodes.end()
    }

    /// `E05` or `E05-E06`.
    pub(crate) fn label(&self) -> String {
        match (self.episodes.start(), self.episodes.end()) {
            (first, last) if last > first => format!("E{first:02}-E{last:02}"),
            (first, _) => format!("E{first:02}"),
        }
    }
}

/// What the library has in the place of a new file.
#[derive(Clone, Debug, Default)]
pub(crate) struct OldFiles {
    pub(crate) files: Vec<OldFile>,
    /// The file at exactly the new one's name is not known to be the
    /// episode, so nothing is placed over it.
    pub(crate) name_held: bool,
}

impl OldFiles {
    pub(crate) fn replaced(&self) -> impl Iterator<Item = &OldFile> {
        let replaced = |f: &&OldFile| f.standing == Standing::Replaced;
        self.files.iter().filter(replaced)
    }

    /// The ones that can be a copy of the new file, which then is in the
    /// library already: not those that nothing says are the episode, nor
    /// those that may be another season's. A copy of one is recorded as this
    /// series' import, and the next upgrade would take it.
    pub(super) fn that_may_be_it(&self) -> impl Iterator<Item = &Path> {
        let may_be_it = self
            .files
            .iter()
            .filter(|f| !matches!(f.standing, Standing::Unnamed | Standing::Unclear));
        may_be_it.map(|f| f.path.as_path())
    }

    /// Say which files numbered like the episode stay beside the new one,
    /// and why.
    pub(crate) async fn log_left(
        &self,
        db: &SqlitePool,
        log: LogCategory,
        row: &series::Series,
        slot: &str,
    ) {
        for f in &self.files {
            let why = match f.standing {
                Standing::Unsure | Standing::Unclear => "it may not be this series'",
                Standing::Unnamed => "its name does not say it is this series'",
                Standing::Replaced | Standing::Commentary => continue,
            };
            let message = format!(
                "Left '{}' in the folder of '{}': {why} {slot}",
                f.name, row.title
            );
            logger::info(db, log, &message, "").await;
        }
    }
}

/// A series' folder with nothing of an import in it yet.
pub(crate) struct Untouched {
    root: PathBuf,
    names: EpisodeNames,
    now: Vec<EpisodeFile>,
    imports: ReleaseNames,
    before: TakenNames,
}

impl Untouched {
    pub(crate) async fn read(
        db: &SqlitePool,
        cfg: &config::Config,
        media_root: &str,
        row: &series::Series,
    ) -> Self {
        let root = Path::new(media_root).join(&row.folder_name);
        let now = media::scan_series_folder(media_root, &row.folder_name).await;
        let imports = ReleaseNames::load(db, row.id).await;
        Self {
            names: EpisodeNames::load(db, cfg, row, &root).await,
            before: TakenNames::load(db, row, &now, &imports).await,
            root,
            now,
            imports,
        }
    }

    pub(crate) fn names(&self) -> &EpisodeNames {
        &self.names
    }

    pub(crate) async fn in_place_of(
        &self,
        db: &SqlitePool,
        row: &series::Series,
        new: &[NewFile],
    ) -> Vec<OldFiles> {
        Folder {
            row,
            root: &self.root,
            names: &self.names,
            now: &self.now,
            imports: &self.imports,
            before: &self.before,
        }
        .in_place_of(db, new)
        .await
    }
}

/// A series' folder. The scan is of the whole of it, never only the folder
/// the season template names now: a library can be flat, have `Season 1`, or
/// be older than the template.
pub(crate) struct Folder<'a> {
    pub(crate) row: &'a series::Series,
    pub(crate) root: &'a Path,
    pub(crate) names: &'a EpisodeNames,
    pub(crate) now: &'a [EpisodeFile],
    pub(crate) imports: &'a ReleaseNames,
    /// As it was before the import placed anything in it.
    pub(crate) before: &'a TakenNames,
}

impl Folder<'_> {
    /// What each of `new` finds in its place.
    ///
    /// A file that holds any of its episodes counts: `S01E05-E06` and a lone
    /// `S01E06` replace each other. A special, an extra and another season's
    /// file do not (the scan and `own_season`), and one whose season is
    /// unclear only where none is the series' own. Of those that do, a file is
    /// replaced when its own name says it is the episode
    /// ([`split_by_own_name`]), or when the template gives that name to the
    /// episode and to no other: the new file's, whatever the extension, or
    /// the one for the old file's quality and group ([`EpisodeNames::named`]).
    /// Without the series' name (`{episode.number:00}{ext}`) such a name reads
    /// as nothing alone. It is enough unless the file is known to be
    /// something else, or another one says by its own name that it is the
    /// episode.
    ///
    /// The file at exactly the new one's name is among them even when the
    /// scan reads nothing off it. Unlisted it would be overwritten, unjudged
    /// and past the recycle bin.
    pub(crate) async fn in_place_of(&self, db: &SqlitePool, new: &[NewFile]) -> Vec<OldFiles> {
        let own = self.before.own(self.now, self.imports);
        let asked = own
            .iter()
            .filter(|f| new.iter().any(|n| n.shares_an_episode(f)))
            .cloned()
            .collect();
        let (named, _) = split_by_own_name(db, self.row, asked).await;
        let named: HashSet<String> = named.into_iter().map(|f| f.filename).collect();
        let there: HashSet<&str> = self.now.iter().map(|f| f.filename.as_str()).collect();
        let unclear: Vec<EpisodeFile> = self
            .before
            .unclear()
            .filter(|f| there.contains(f.filename.as_str()))
            .cloned()
            .collect();
        let mut found = Vec::with_capacity(new.len());
        for new in new {
            let taken = is_taken(&new.path).await;
            let mut old = self.beside(new, taken, &own, &named);
            if old.files.is_empty() {
                let in_place = unclear.iter().filter(|f| new.shares_an_episode(f));
                old.files = in_place
                    .map(|f| self.old_file(f, Standing::Unclear))
                    .collect();
            }
            found.push(old);
        }
        found
    }

    fn beside(
        &self,
        new: &NewFile,
        taken: bool,
        own: &[EpisodeFile],
        named: &HashSet<String>,
    ) -> OldFiles {
        let is_else = |name: &str| {
            let episodes = new.episodes.clone();
            self.before
                .is_something_else(name, episodes, self.now, self.imports)
        };
        let in_place: Vec<&EpisodeFile> = own.iter().filter(|f| new.shares_an_episode(f)).collect();
        let mut files: Vec<OldFile> = in_place
            .iter()
            .map(|f| {
                let path = self.root.join(&f.filename);
                // Asked first: a commentary's name says it is the episode,
                // and nothing of the `02.mkv` beside it.
                let standing = if self.is_commentary(f, &path, new, taken) {
                    Standing::Commentary
                } else if is_else(&f.filename) {
                    Standing::Unsure
                } else if named.contains(&f.filename) {
                    Standing::Replaced
                } else {
                    Standing::Unnamed
                };
                self.old_file(f, standing)
            })
            .collect();

        let one_says_it = files.iter().any(|f| f.standing == Standing::Replaced);
        let is_ours = |name: &str| {
            let episodes = new.episodes.clone();
            !one_says_it || self.before.is_the_import(name, episodes, self.imports)
        };
        let new_name = new.path.with_extension("");
        for (old, file) in files.iter_mut().zip(in_place) {
            if old.standing == Standing::Unnamed
                && (new.named_by_template && old.path.with_extension("") == new_name
                    || self.names.named(file, &old.path, self.imports))
                && is_ours(&old.name)
            {
                old.standing = Standing::Replaced;
            }
        }

        if !taken {
            return OldFiles {
                files,
                name_held: false,
            };
        }
        let at_the_name = files.iter_mut().find(|f| f.path == new.path);
        let name = new.path.strip_prefix(self.root).unwrap_or(&new.path);
        let name = name.to_string_lossy().into_owned();
        let name_held = match &at_the_name {
            Some(there) => there.standing != Standing::Replaced,
            None => !new.named_by_template || is_else(&name) || !is_ours(&name),
        };
        match at_the_name {
            _ if name_held => {}
            // `05.mkv` holds what the new file of that name does.
            Some(there) if new.named_by_template => {
                let (first, last) = (there.episodes.start(), there.episodes.end());
                there.episodes = *first.min(new.episodes.start())..=*last.max(new.episodes.end());
            }
            Some(_) => {}
            None => files.push(OldFile {
                path: new.path.clone(),
                name,
                episodes: new.episodes.clone(),
                standing: Standing::Replaced,
            }),
        }
        OldFiles { files, name_held }
    }

    fn old_file(&self, f: &EpisodeFile, standing: Standing) -> OldFile {
        OldFile {
            path: self.root.join(&f.filename),
            name: f.filename.clone(),
            episodes: f.episodes(),
            standing,
        }
    }

    fn is_commentary(&self, f: &EpisodeFile, path: &Path, new: &NewFile, taken: bool) -> bool {
        // A template can put the episode's title in the name.
        let has_the_name = path == new.path;
        if has_the_name && new.named_by_template {
            return false;
        }
        self.before.is_commentary_beside(f, self.now, self.imports)
            || taken && !has_the_name && f.is_commentary()
    }
}

impl NewFile {
    fn shares_an_episode(&self, f: &EpisodeFile) -> bool {
        f.episode_number <= *self.episodes.end() && f.episode_last >= *self.episodes.start()
    }
}

/// Links are not followed, and only "not found" means the name is free: a
/// link whose drive is offline is still the episode's file, and placing the
/// new one would replace the link.
async fn is_taken(path: &Path) -> bool {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => !meta.is_dir(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}
