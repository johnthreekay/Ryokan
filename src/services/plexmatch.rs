//! The `.plexmatch` file of a series folder: Plex's match hints.
//!
//! Plex reads no NFO, and it asks TMDB, where a sequel is a later season
//! of its first season's show or runs on inside season 1. Ryokan files
//! each AniList entry as a show of its own from `S01E01`, so left alone
//! Plex puts a sequel's files over the first season's episodes, as
//! second copies of them, or matches nothing. With the Media Server Type
//! set to Plex (`MetadataFiles::PlexMatch`) Ryokan writes this file in
//! place of the NFOs. It names the TMDB show and, file by file, the
//! episode each video is there (`anibridge::tmdb_place`):
//!
//! ```text
//! # Written by Ryokan. Changes to this file are overwritten.
//! tmdbid: 67075
//! ep: S03E01: Season 01/Mob Psycho 100 III - S01E01.mkv
//! ep: S03E02: Season 01/Mob Psycho 100 III - S01E02.mkv
//! ```
//!
//! Folders that name one show become one show in Plex, each file in its
//! own season, in whatever order the folders arrive. A folder with no
//! file of its own (a first season kept by hand) joins by its name and
//! keeps the numbers its files have. A library Plex scanned before
//! takes the lines on its next scan and moves the files.
//!
//! The rules, each from what Plex 1.43.6 did with a library of 46 shows:
//!
//! - **All or nothing.** A file with no line is read by its own name,
//!   `S01Exx`, which in a sequel's show is the first season's episode.
//!   So when one of the series' files cannot be placed, no file gets a
//!   line and the show is not named either.
//! - **A series that cannot be placed gives its year and nothing else.**
//!   Plex then goes by the folder's name, as with no file, but takes no
//!   show that began more than two years from that year: a late sequel
//!   or a film is no longer filed over the first season's episodes (as
//!   second copies of them, where the first season is in the library
//!   too) and stays unmatched under its own name. It is the one hint
//!   found that keeps Plex from a wrong match, and it does not always:
//!   a sequel a year or two after its first season still lands on it.
//!   Over some 30 shows it stopped five wrong matches, moved two to a
//!   live-action series of the same name, and made none where there had
//!   been no match. An id TMDB does not have, a `local://` or `none://`
//!   guid and `tmdbid: 0` changed nothing, and a title made two new
//!   wrong matches (The Wind Rises became a Chinese series of 2012). A
//!   show Plex has matched already keeps its match whatever the year:
//!   that one is the user's to unmatch.
//! - **No file is placed among a show's specials.** The mappings put
//!   some entries in TMDB's season 0, and of five such placements one
//!   was the special TMDB has under that number: an OVA TMDB keeps as a
//!   show of its own lost its titles, and a film became an unrelated
//!   recap. A series with such a file is one that cannot be placed.
//! - **Written whole from what is on disk** ([`sync`]), after everything
//!   that changes the series' episode files, and only the series' own
//!   files (`own_season`): another season's file kept in the folder is
//!   numbered as TMDB numbers it already. Files under `Specials/` have
//!   no line, since Ryokan does not know which special each one is.
//! - **A line holds one episode for Plex.** The format has a range
//!   (`S01E01-E02`), and Plex files such a line under its first episode
//!   alone, while it reads both off a file's own name. So a file of
//!   several episodes whose name already says its place gets no line.
//! - **Only Ryokan's own file is written over.** The first line marks it
//!   (the format's comment, which Plex skips). A `.plexmatch` without it
//!   is somebody's own and is left as it is, as is a link or a folder of
//!   that name. Ryokan's is never deleted: when it has nothing to say any
//!   more it is cut down to the marker, which reads as no file.
//! - **Nothing is said while the mappings are not loaded**: the file
//!   stays as it is until they are.
//!
//! Best effort, like the NFOs: a failure is one warning in the log and
//! never an import's.

use std::path::Path;

use sqlx::SqlitePool;

use crate::models::config::Config;
use crate::models::log::LogCategory;
use crate::models::series::{self, Series};
use crate::services::anibridge::{self, TmdbPlace};
use crate::services::jellyfin::MetadataFiles;
use crate::services::{logger, media, own_season, post_processing};

/// The file's name, in the series folder.
pub const FILE_NAME: &str = ".plexmatch";

/// The first line of a file Ryokan wrote. A comment to Plex.
const MARKER: &str = "# Written by Ryokan. Changes to this file are overwritten.";

/// The name the file is staged under before it takes its place, which
/// the hourly temp sweep also clears (`post_processing::temp_sweep`).
const STAGED_NAME: &str = ".plexmatch.ryokan-tmp";

/// One of the series' own episode files, as the folder scan read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintedFile {
    /// Its path below the series folder, `/` between the parts.
    pub path: String,
    /// The episodes it holds, in the series' own numbering.
    pub first: i32,
    pub last: i32,
    /// What its own name says, when the name carries a season:
    /// `(season, first episode, last episode)`.
    pub tagged: Option<(i32, i32, i32)>,
}

/// What the file says for a series whose episodes TMDB files at `place`
/// (`None`: in no show) and that began in `year`. Always starts with the
/// marker; with nothing to hint it is the marker alone
/// ([`says_nothing`]).
pub fn render(place: Option<&TmdbPlace>, files: &[HintedFile], year: Option<i32>) -> String {
    let mut text = format!("{MARKER}\n");
    let placed = place.and_then(|place| Some((place.show, episode_lines(place, files)?)));
    let Some((show, lines)) = placed else {
        if let Some(year) = year.filter(|y| *y > 0) {
            text.push_str(&format!("year: {year}\n"));
        }
        return text;
    };
    text.push_str(&format!("tmdbid: {show}\n"));
    for line in lines {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

/// True for a file that gives Plex no hint: the marker and nothing else.
pub fn says_nothing(text: &str) -> bool {
    text.lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
}

/// True for a `.plexmatch` Ryokan wrote.
fn is_ryokans(text: &[u8]) -> bool {
    text.starts_with(MARKER.as_bytes())
}

/// One `ep:` line a file, or `None` when a file cannot be placed.
fn episode_lines(place: &TmdbPlace, files: &[HintedFile]) -> Option<Vec<String>> {
    let mut placed: Vec<(i32, i32, i32, &HintedFile)> = Vec::with_capacity(files.len());
    for file in files {
        // A line is one line: a name with a break in it cannot be
        // written, and without its line the file would be misread.
        if file.path.contains(['\n', '\r']) {
            return None;
        }
        let (season, first, last) = place_of(place, file.first, file.last)?;
        placed.push((season, first, last, file));
    }
    placed.sort_by(|a, b| (a.0, a.1, &a.3.path).cmp(&(b.0, b.1, &b.3.path)));
    Some(
        placed
            .into_iter()
            .filter(|(season, first, last, file)| {
                // Plex takes one episode from a line and every episode
                // from a name it can read itself.
                !(last > first && file.tagged == Some((*season, *first, *last)))
            })
            .map(|(season, first, last, file)| {
                if last > first {
                    format!("ep: S{season:02}E{first:02}-E{last:02}: {}", file.path)
                } else {
                    format!("ep: S{season:02}E{first:02}: {}", file.path)
                }
            })
            .collect(),
    )
}

/// The TMDB season and episodes of a file holding the series' episodes
/// `first` to `last`: every one placed, in one season that is not the
/// specials, one after the other.
fn place_of(place: &TmdbPlace, first: i32, last: i32) -> Option<(i32, i32, i32)> {
    if first < 1 || last < first {
        return None;
    }
    let (season, start) = place.episode(first).filter(|(season, _)| *season > 0)?;
    let mut end = start;
    for episode in first.checked_add(1)?..=last {
        end = end.checked_add(1)?;
        if place.episode(episode)? != (season, end) {
            return None;
        }
    }
    Some((season, start, end))
}

/// What [`sync`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synced {
    /// The file was written, new or over Ryokan's own.
    Written,
    /// It already says what it should, or there is nothing to say and
    /// no file to say it in.
    Unchanged,
    /// A `.plexmatch` somebody else wrote is there. Left as it is.
    NotRyokans,
    /// Nothing was looked at: the files are not asked for, the series
    /// has no folder, the folder could not be read whole, or the
    /// mappings are not loaded.
    Skipped,
}

/// Bring a series folder's `.plexmatch` in line with the files in it.
/// Does nothing unless the Media Server card asks for Plex's files.
/// Never creates a folder.
pub async fn sync(db: &SqlitePool, cfg: &Config, series: &Series) -> Synced {
    if MetadataFiles::of(cfg) != MetadataFiles::PlexMatch {
        return Synced::Skipped;
    }
    match sync_inner(db, cfg, series).await {
        Ok(synced) => synced,
        Err(e) => {
            logger::warn(
                db,
                LogCategory::Library,
                &format!("Could not write the Plex match file for {}", series.title),
                &e,
            )
            .await;
            Synced::Skipped
        }
    }
}

/// [`sync`] for a caller that has the series' id alone.
pub async fn sync_series(db: &SqlitePool, series_id: i64) -> Synced {
    let Ok(Some(cfg)) = crate::models::config::get_config(db).await else {
        return Synced::Skipped;
    };
    if MetadataFiles::of(&cfg) != MetadataFiles::PlexMatch {
        return Synced::Skipped;
    }
    match series::get_by_id(db, series_id).await {
        Ok(Some(row)) => sync(db, &cfg, &row).await,
        _ => Synced::Skipped,
    }
}

async fn sync_inner(db: &SqlitePool, cfg: &Config, series: &Series) -> Result<Synced, String> {
    let media_root = cfg.media_root.trim();
    if media_root.is_empty() || !media::usable_folder_name(&series.folder_name) {
        return Ok(Synced::Skipped);
    }
    // `None`: the mappings are not loaded, and what they would say is
    // not known. The file stays as it is.
    let Some(place) = anibridge::tmdb_place(series.anilist_id, series.mal_id).await else {
        return Ok(Synced::Skipped);
    };

    let folder = Path::new(media_root).join(&series.folder_name);
    // A scan skips what it cannot read, and a file left out of the scan
    // would be left out of the file.
    let read_whole = {
        let folder = folder.clone();
        tokio::task::spawn_blocking(move || {
            folder.is_dir() && post_processing::folder_read_whole(&folder, 0)
        })
        .await
        .map_err(|e| format!("folder check: {e}"))?
    };
    if !read_whole {
        return Ok(Synced::Skipped);
    }
    let scan =
        media::scan_series_folders_batch(media_root, vec![(series.id, series.folder_name.clone())])
            .await
            .remove(&series.id)
            .unwrap_or_default();
    let tagged: std::collections::HashMap<String, (i32, i32, i32)> = scan
        .iter()
        .filter_map(|f| {
            let season = f.season_number?;
            Some((
                f.filename.clone(),
                (season, f.episode_number, f.episode_last),
            ))
        })
        .collect();
    let total = i64::from(series.episodes.unwrap_or(0));
    let files: Vec<HintedFile> = own_season::read_files(db, series.id, total, scan)
        .await
        .own
        .into_iter()
        // A file numbered 0 or below holds no episode of the series.
        .filter(|f| f.episode_number > 0)
        .map(|f| HintedFile {
            tagged: tagged.get(&f.filename).copied(),
            path: f.filename,
            first: f.episode_number,
            last: f.episode_last,
        })
        .collect();

    let text = render(place.as_ref(), &files, series.season_year);
    tokio::task::spawn_blocking(move || put(&folder, &text))
        .await
        .map_err(|e| format!("write task: {e}"))?
        .map_err(|e| e.to_string())
}

/// Put `text` in the folder's `.plexmatch`: over Ryokan's own when it
/// says something else, as a new file when it has something to say.
fn put(folder: &Path, text: &str) -> std::io::Result<Synced> {
    let path = folder.join(FILE_NAME);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if says_nothing(text) {
                return Ok(Synced::Unchanged);
            }
        }
        Err(e) => return Err(e),
        // A link or a folder of that name is not a file Ryokan wrote.
        Ok(meta) if !meta.is_file() => return Ok(Synced::NotRyokans),
        Ok(_) => {
            let there = std::fs::read(&path)?;
            if !is_ryokans(&there) {
                return Ok(Synced::NotRyokans);
            }
            if there == text.as_bytes() {
                return Ok(Synced::Unchanged);
            }
        }
    }
    // Staged and renamed, so Plex never reads half a file.
    let staged = folder.join(STAGED_NAME);
    std::fs::write(&staged, text)?;
    if let Err(e) = std::fs::rename(&staged, &path) {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    Ok(Synced::Written)
}

#[cfg(test)]
mod tests;
