//! Value types shared by the watch-list sync's submodules.

/// A list status from either provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizedStatus {
    /// AL `CURRENT` / MAL `watching`.
    Watching,
    /// AL `PLANNING` / MAL `plan_to_watch`.
    Planning,
    /// AL `PAUSED` / MAL `on_hold`.
    Paused,
    /// AL `DROPPED` / MAL `dropped`.
    Dropped,
    /// AL `COMPLETED` / MAL `completed`.
    Completed,
    /// AL `REPEATING`; MAL has no equivalent. Treated as Watching.
    Repeating,
}

impl NormalizedStatus {
    /// Unknown values read as `Planning`.
    pub fn from_anilist(s: &str) -> Self {
        match s {
            "CURRENT" => Self::Watching,
            "PLANNING" => Self::Planning,
            "PAUSED" => Self::Paused,
            "DROPPED" => Self::Dropped,
            "COMPLETED" => Self::Completed,
            "REPEATING" => Self::Repeating,
            _ => Self::Planning,
        }
    }

    /// Unknown values read as `Planning`.
    pub fn from_mal(s: &str) -> Self {
        match s {
            "watching" => Self::Watching,
            "plan_to_watch" => Self::Planning,
            "on_hold" => Self::Paused,
            "dropped" => Self::Dropped,
            "completed" => Self::Completed,
            _ => Self::Planning,
        }
    }
}

/// One list entry, from either provider.
#[derive(Debug, Clone)]
pub struct SyncEntry {
    pub provider: String,
    /// The provider's own id: AniList id or MAL id.
    pub provider_media_id: i64,
    /// The value stored as `series.anilist_id`. For a MAL entry, `0` until
    /// `resolve_mal_anilist_ids` sets the AniList id or the `-mal_id`
    /// sentinel.
    pub anilist_id: i64,
    pub status: NormalizedStatus,
    /// Episodes watched. Fetched but not written anywhere.
    pub progress: i64,
    /// Score on the provider's scale; `0.0` means unrated (stored as NULL).
    pub score: f64,
    /// Last update on the provider, Unix seconds. Compared with the delta
    /// cursor.
    pub updated_at: i64,
    /// AniList custom lists holding the entry. Always empty for MAL.
    pub custom_lists: Vec<String>,
    /// Hidden from AniList's status lists. Updates a series in the library
    /// like any other entry, and never adds one. Always false for MAL.
    pub hidden: bool,
}

/// Counts from a merge pass, for the sync's summary line.
#[derive(Debug, Default, Clone)]
pub struct MergeOutcome {
    pub created: i32,
    pub monitor_mode_updated: i32,
    pub unchanged: i32,
    /// Sentinel-id entries (anibridge misses) left for the Jikan-fallback
    /// pass; [`MergeOutcome::merge_pass`] subtracts what that pass handled.
    pub deferred_jikan: i32,
    /// `(anilist_id, error)`. One failed entry doesn't stop the rest.
    pub failed: Vec<(i64, String)>,
    /// New entries not added because their status's import is off.
    pub skipped_by_preference: i32,
    /// Series whose monitor mode the user pinned in the UI, left alone.
    pub pinned_manually: i32,
    /// Entries on the sync exclusion list, skipped whole.
    pub excluded: i32,
    /// New entries not added because they are hidden from the status lists.
    pub hidden: i32,
    /// New series whose artwork the post-merge task caches.
    pub new_artwork: Vec<NewArtworkSpec>,
}

impl MergeOutcome {
    /// Adds the Jikan-fallback pass's counts to the AniList pass's, and
    /// takes every entry it handled off `deferred_jikan`.
    pub fn merge_pass(mut self, other: MergeOutcome) -> MergeOutcome {
        let handled_by_other = other.created
            + other.monitor_mode_updated
            + other.unchanged
            + other.skipped_by_preference
            + other.pinned_manually
            + other.excluded
            + other.hidden
            + other.failed.len() as i32;
        self.created += other.created;
        self.monitor_mode_updated += other.monitor_mode_updated;
        self.unchanged += other.unchanged;
        self.skipped_by_preference += other.skipped_by_preference;
        self.pinned_manually += other.pinned_manually;
        self.excluded += other.excluded;
        self.hidden += other.hidden;
        self.deferred_jikan = (self.deferred_jikan - handled_by_other).max(0);
        self.failed.extend(other.failed);
        self.new_artwork.extend(other.new_artwork);
        self
    }
}

/// A new series' artwork for the post-merge task. Either URL may be empty
/// (MAL data often has no banner); empty ones are skipped.
#[derive(Debug, Clone)]
pub struct NewArtworkSpec {
    pub series_id: i64,
    pub cover_url: String,
    pub banner_url: String,
}

/// One entry's merge result, one variant per `MergeOutcome` counter.
#[derive(Debug, Clone)]
pub(crate) enum MergeAction {
    Created(NewArtworkSpec),
    MonitorUpdated,
    Unchanged,
    SkippedByPreference,
    Hidden,
    /// Pinned in the UI: still stamped as synced, mode left alone.
    PinnedManually,
}

/// Series ids that removal detection set to `monitor_mode = none`.
#[derive(Debug, Default, Clone)]
pub struct RemovalReport {
    pub removed: Vec<i64>,
}
