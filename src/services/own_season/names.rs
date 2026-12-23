//! Files whose own name says they are not the series' episode.
//!
//! The scan reads a number off a name and knows nothing of the series, so
//! in a flat folder `Special 01`, `Picture Drama 01` and another show's
//! `- 01` are episode 1 as much as the series' own is. This is that
//! reading's second half, with the series' names, format and franchise in
//! hand. It only takes a file away on what the name says itself. A name it
//! can't place (another language's title, a short form, a stranger's) stays
//! on the pages, and nothing deletes or replaces the file
//! ([`ByName::unplaced`]).

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use sqlx::SqlitePool;
use tokio::sync::OnceCell;

use crate::models::series::{self, Series};
use crate::services::grab_commit::{series_anchors, series_names};
use crate::services::identify::{self, LibraryShows, OtherSeries, SeriesWords};
use crate::services::manual_import::parse::folder_season;
use crate::services::media::{self, EpisodeFile, is_library_file};
use crate::services::post_processing::{ReleaseNames, franchise_of};
use crate::services::release_title::{self, ExtraNumber, NameZones, SeriesAnchors};

/// What a file's own name says about the number the scan read off it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Says {
    /// Nothing against its being the episode.
    Episode,
    /// It counts a TV series' specials or a disc's extras.
    Extra,
    /// It goes by words that are none of the series' own, for the
    /// franchise and the library to judge.
    GoesBy(Name),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Name {
    /// All the file says of its show. At least one name.
    zones: Arc<NameZones>,
    /// Under a tag or a later season's marker. Which relative of the
    /// series that is, is [`super::OwnSeason`]'s to judge.
    seasoned: bool,
    /// It counts specials, if it is the series' at all.
    special: bool,
    /// It opens with the file's number, so what follows is the episode's
    /// title (`05 - The Long Road`) or a relative's name, never a stranger's.
    titled: bool,
}

impl Name {
    fn text(&self) -> &str {
        &self.zones.names[0]
    }
}

/// Whose a name is that is not known to be the series'.
#[derive(Debug, Clone)]
enum Whose {
    /// Another series' of the franchise, where the file's number agrees.
    /// Where it does not, the name is an arc's and the file is the series'.
    Relative(OtherSeries),
    /// A library series' that is no relative.
    AnotherShow,
    /// Nobody's that is known, with no word of the series' in it.
    Unplaced,
}

/// The library's shows, read once for a page and only when a file's name
/// asks for them.
#[derive(Default)]
pub(super) struct Library(OnceCell<LibraryShows>);

impl Library {
    async fn shows(&self, db: &SqlitePool) -> &LibraryShows {
        self.0
            .get_or_init(|| async {
                LibraryShows::of(&series::get_all(db).await.unwrap_or_default())
            })
            .await
    }
}

/// Readings by the series' names and format and the file's name, which are
/// all [`says`] reads: library-wide pages ask about every file on every
/// view. Cleared whole past [`SAYS_CAP`].
static SAYS: LazyLock<Mutex<HashMap<u64, Says>>> = LazyLock::new(Default::default);
const SAYS_CAP: usize = 65_536;

/// The names a file or folder goes by when none of them is made of the
/// series' own words.
fn unknown_names(
    parsed: &release_title::ParsedTitle,
    anchors: &SeriesAnchors,
) -> Option<NameZones> {
    let zones = parsed.name_zones();
    let unknown =
        !zones.names.is_empty() && !zones.names.iter().any(|n| anchors.knows_every_word_of(n));
    unknown.then_some(zones)
}

/// `number` is the episode the file is read as. `tv` is `None` while the
/// series' format is not known: without it an OVA entry's files are not told
/// from a TV series' specials.
fn says(base: &str, number: i32, anchors: &SeriesAnchors, tv: Option<bool>) -> Says {
    let parsed = release_title::parse(base);
    let span = media::file_name_span(base);
    let tagged = span.is_some_and(|span| span.season.is_some());
    // Ryokan's own imports carry a tag, and its season says what they are.
    let judges_extras = !tagged && tv.is_some();
    if judges_extras && parsed.extra_number(anchors) == ExtraNumber::Certain {
        return Says::Extra;
    }
    // `[Season 0]` marks a special, and is also what the first Yu-Gi-Oh!
    // series goes by.
    let special = judges_extras
        && tv == Some(true)
        && !parsed.seasons.numbers.contains(&0)
        && span.is_some_and(|span| span.special);
    match unknown_names(&parsed, anchors) {
        Some(zones) => Says::GoesBy(Name {
            seasoned: tagged || parsed.seasons.numbers.iter().any(|season| *season != 1),
            special,
            titled: identify::is_titled_by_its_episode(&zones.names[0], base, number),
            zones: Arc::new(zones),
        }),
        None if special => Says::Extra,
        None => Says::Episode,
    }
}

/// What each of `files` says, in their order.
fn read(row: &Series, files: &[EpisodeFile]) -> Vec<Says> {
    let tv = (!row.format.trim().is_empty()).then(|| media::is_tv_format(&row.format));
    let mut of_series = DefaultHasher::new();
    (series_names(row), tv).hash(&mut of_series);
    let anchors = LazyLock::new(|| series_anchors(row));
    files
        .iter()
        .map(|file| {
            let base = super::base_name(file);
            let mut key = of_series.clone();
            (base, file.episode_number).hash(&mut key);
            let key = key.finish();
            if let Some(hit) = SAYS.lock().unwrap().get(&key) {
                return hit.clone();
            }
            let read = says(base, file.episode_number, &anchors, tv);
            let mut cache = SAYS.lock().unwrap();
            if cache.len() >= SAYS_CAP {
                cache.clear();
            }
            cache.insert(key, read.clone());
            read
        })
        .collect()
}

/// Whose the names in `read` are that are not the series'. The others of
/// them are: a name that shares a word with the series is an odd
/// romanization of its own more often than anything else.
///
/// With no cached metadata a library series of the name may be a relative,
/// so the name is not placed.
async fn whose(
    db: &SqlitePool,
    row: &Series,
    read: &[Says],
    library: &Library,
) -> HashMap<Name, Whose> {
    let asked: HashSet<&Name> = read
        .iter()
        .filter_map(|says| match says {
            Says::GoesBy(name) => Some(name),
            Says::Episode | Says::Extra => None,
        })
        .collect();
    let mut found = HashMap::new();
    if asked.is_empty() {
        return found;
    }
    let franchise = franchise_of(db, row).await;
    let franchise = franchise.as_deref();
    let words = LazyLock::new(|| {
        let mut names = series_names(row);
        names.push(row.folder_name.clone());
        SeriesWords::of(franchise, &names)
    });
    for name in asked {
        let relative = franchise
            .filter(|_| !name.seasoned)
            .and_then(|f| identify::another_series_by_name(f, name.text()));
        let whose = if let Some(other) = relative {
            Whose::Relative(other)
        } else if name.titled {
            continue;
        } else if library
            .shows(db)
            .await
            .have_apart_from(row.anilist_id, franchise, name.text())
        {
            match franchise {
                Some(_) => Whose::AnotherShow,
                None => Whose::Unplaced,
            }
        } else if words.say_nothing_of(&name.zones) {
            Whose::Unplaced
        } else {
            continue;
        };
        found.insert(name.clone(), whose);
    }
    found
}

/// A scan by what the files' own names say.
#[derive(Default)]
pub(super) struct ByName {
    /// Nothing against their being the series' episodes.
    pub episodes: Vec<EpisodeFile>,
    /// Specials and extras, numbered on their own.
    pub extras: Vec<EpisodeFile>,
    /// Another series': one of the franchise or of the library.
    pub others: Vec<EpisodeFile>,
    /// Files whose name says nothing the series goes by. They may be the
    /// series' under a name nobody told Ryokan, or another show's.
    pub unplaced: Vec<EpisodeFile>,
}

pub(super) async fn split(
    db: &SqlitePool,
    row: &Series,
    files: Vec<EpisodeFile>,
    library: &Library,
) -> ByName {
    let mut by_name = ByName::default();
    // As the pages scan (`media::scan_series_folders_batch`).
    let names_only = files.iter().all(|f| f.size_bytes == 0);
    let (files, in_their_folder) = split_by_library_folder(db, row, files, library).await;
    if !in_their_folder.is_empty() {
        // As in [`whose`].
        match franchise_of(db, row).await {
            Some(_) => by_name.others = in_their_folder,
            None => by_name.unplaced = in_their_folder,
        }
    }
    let read = read(row, &files);
    let whose = whose(db, row, &read, library).await;
    let imports = if whose.values().any(|w| !matches!(w, Whose::Relative(_))) {
        Some(ReleaseNames::load(db, row.id).await)
    } else {
        None
    };
    for (file, says) in files.into_iter().zip(read) {
        let (goes_by, extra) = match &says {
            Says::Episode => (None, false),
            Says::Extra => (None, true),
            Says::GoesBy(name) => (Some(name), name.special),
        };
        let theirs = goes_by
            .and_then(|name| whose.get(name))
            .filter(|whose| match whose {
                Whose::Relative(other) => other.has(file.episode_number),
                // A file Ryokan imported for the series, or a person matched
                // to it, is its own whatever it is called. The library scan
                // and Reclassify write a history row for what they find, a
                // stranger too.
                Whose::AnotherShow | Whose::Unplaced => !imports.as_ref().is_some_and(|i| {
                    i.is_the_series(&file) || names_only && i.picked_by_its_name(&file)
                }),
            });
        match theirs {
            Some(Whose::Relative(_) | Whose::AnotherShow) => by_name.others.push(file),
            // No page lists a special as the episode.
            Some(Whose::Unplaced) if extra => by_name.others.push(file),
            Some(Whose::Unplaced) => by_name.unplaced.push(file),
            None if extra => by_name.extras.push(file),
            None => by_name.episodes.push(file),
        }
    }
    by_name
}

/// Whether a video that no page lists as an episode has another library
/// series' name (its film or special beside the episodes), or lies in a
/// folder that has. A name nobody has says nothing here: a disc's extras are
/// called anything.
pub(super) async fn any_of_another_show(
    db: &SqlitePool,
    row: &Series,
    others: Vec<EpisodeFile>,
    library: &Library,
) -> bool {
    let (others, in_their_folder) = split_by_library_folder(db, row, others, library).await;
    if !in_their_folder.is_empty() {
        return true;
    }
    let anchors = series_anchors(row);
    let names: Vec<NameZones> = others
        .iter()
        .filter(|file| is_library_file(Path::new(&file.filename)))
        .filter_map(|file| unknown_names(&release_title::parse(super::base_name(file)), &anchors))
        .collect();
    if names.is_empty() {
        return false;
    }
    let franchise = franchise_of(db, row).await;
    let shows = library.shows(db).await;
    names
        .iter()
        .any(|zones| shows.have_apart_from(row.anilist_id, franchise.as_deref(), &zones.names[0]))
}

/// The files that name no show themselves and lie in a folder that has
/// another library series' name (`Bleach/05.mkv`), taken out of `files`.
/// Only a series of the library says so: `Extras` and an arc's folder have
/// no word of the series either.
async fn split_by_library_folder(
    db: &SqlitePool,
    row: &Series,
    files: Vec<EpisodeFile>,
    library: &Library,
) -> (Vec<EpisodeFile>, Vec<EpisodeFile>) {
    let anchors = LazyLock::new(|| series_anchors(row));
    let mut folders: HashMap<&str, Option<NameZones>> = HashMap::new();
    for file in &files {
        for dir in super::folders_of(&file.filename) {
            folders.entry(dir).or_insert_with(|| {
                // `Season 01` is every series' and not worth a parse.
                folder_season(dir)
                    .is_none()
                    .then(|| unknown_names(&release_title::parse(dir), &anchors))?
            });
        }
    }
    folders.retain(|_, zones| zones.is_some());
    if folders.is_empty() {
        return (files, Vec::new());
    }
    let franchise = franchise_of(db, row).await;
    let shows = library.shows(db).await;
    let theirs: HashSet<String> = folders
        .into_iter()
        .filter(|(_, zones)| {
            zones.as_ref().is_some_and(|zones| {
                shows.have_apart_from(row.anilist_id, franchise.as_deref(), &zones.names[0])
            })
        })
        .map(|(dir, _)| dir.to_string())
        .collect();
    if theirs.is_empty() {
        return (files, Vec::new());
    }
    files.into_iter().partition(|file| {
        !super::folders_of(&file.filename).any(|dir| theirs.contains(dir)) || {
            let base = super::base_name(file);
            let zones = release_title::parse(base).name_zones();
            identify::say_a_show(&zones)
                && !identify::is_titled_by_its_episode(&zones.names[0], base, file.episode_number)
        }
    })
}
