//! On-disk manifest for one recycle-bin entry, the single source of truth
//! for restore. Not the original path in the directory name: that fails on
//! long paths and on characters the bin's filesystem can't carry.

use serde::{Deserialize, Serialize};

/// What a recycle entry holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecycleKind {
    /// One episode file plus its companions.
    Episode,
    /// An entire series folder moved as one unit.
    SeriesFolder,
    /// What is left of a season folder once its episodes were deleted from a
    /// series folder that stays: season.nfo, artwork, trickplay images.
    SeasonFolder,
}

impl RecycleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RecycleKind::Episode => "episode",
            RecycleKind::SeriesFolder => "series_folder",
            RecycleKind::SeasonFolder => "season_folder",
        }
    }
}

/// `manifest.json` inside every `<recycle_bin>/<YYYY-MM-DD>/<entry_id>/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecycleManifest {
    pub kind: RecycleKind,
    /// `None` when there was no series row. Restore never depends on it.
    pub series_id: Option<i64>,
    /// Kept so the list renders after the series row is deleted.
    pub series_title: String,
    /// Absolute path of the original file or directory.
    pub original_path: String,
    /// Unix seconds.
    pub recycled_at: i64,
    /// Total bytes across every file in the entry.
    pub size_bytes: u64,
    /// Basenames inside the entry directory, main file last.
    pub files: Vec<String>,
    /// Which of `files` are symlinks, stored as links. Restore takes no
    /// other link for the entry's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
    /// The release an episode file came from, as the grab history had it. By
    /// the time of a restore the history names every release that was ever
    /// under the file's name. `None` for a file it doesn't name, and in an
    /// entry an older version made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
}

pub const MANIFEST_FILE: &str = "manifest.json";
