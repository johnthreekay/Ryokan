//! Provider entries to [`SyncEntry`], and list status to monitor mode. No
//! database or network; `resolve_mal_anilist_ids` reads only the in-memory
//! anibridge tables.

use crate::models::external_accounts::{self, ImportPreferences};
use crate::models::monitoring::MonitorMode;
use crate::services::{anibridge, anilist, mal};

use super::types::{NormalizedStatus, SyncEntry};

/// Map a list status to the `MonitorMode` the sync writes onto a series
/// whose mode follows the list (a series the sync imported, or one set
/// to "Sync from AL/MAL" in a monitor picker).
///
/// Watching, Repeating and Planning are `all`; Paused, Dropped and
/// Completed are `none` (the owner's rule: a show being watched or planned
/// is wanted whole).
///
/// With `skip_already_watched` on (a per-account opt-in), Watching and
/// Repeating are `future` instead of `all`: the back catalog of a show the
/// user is watching elsewhere is not grabbed, and its next episodes still
/// are. (`existing` would never monitor an episode that isn't on disk.)
/// Planning is not affected: nothing of a planned show has been watched.
pub fn monitor_mode_for(status: NormalizedStatus, skip_already_watched: bool) -> MonitorMode {
    match status {
        NormalizedStatus::Watching | NormalizedStatus::Repeating => {
            if skip_already_watched {
                MonitorMode::Future
            } else {
                MonitorMode::All
            }
        }
        NormalizedStatus::Planning => MonitorMode::All,
        NormalizedStatus::Paused | NormalizedStatus::Completed | NormalizedStatus::Dropped => {
            MonitorMode::None
        }
    }
}

/// Whether the import preferences let the sync add a new series with this
/// status. Gates creation only.
pub fn import_status(status: NormalizedStatus, prefs: &ImportPreferences) -> bool {
    match status {
        NormalizedStatus::Watching | NormalizedStatus::Repeating => prefs.import_watching,
        NormalizedStatus::Planning => prefs.import_planning,
        NormalizedStatus::Paused => prefs.import_paused,
        NormalizedStatus::Dropped => prefs.import_dropped,
        NormalizedStatus::Completed => prefs.import_completed,
    }
}

/// Doesn't filter by import preferences: a series already in the library
/// must follow a status change (say, dropped) even when that status's
/// import is off, or it keeps grabbing. The merge applies the preferences
/// to new series only.
pub fn entries_from_anilist(al_entries: Vec<anilist::AniListMediaListEntry>) -> Vec<SyncEntry> {
    al_entries
        .into_iter()
        .map(|e| SyncEntry {
            provider: external_accounts::PROVIDER_ANILIST.to_string(),
            provider_media_id: e.media_id,
            anilist_id: e.media_id,
            status: NormalizedStatus::from_anilist(&e.status),
            progress: e.progress,
            score: e.score,
            updated_at: e.updated_at,
            custom_lists: e.custom_lists,
            hidden: e.hidden,
        })
        .collect()
}

/// Doesn't filter by import preferences, as `entries_from_anilist`.
/// `anilist_id` is left `0` for [`resolve_mal_anilist_ids`].
pub fn entries_from_mal(mal_entries: Vec<mal::MalAnimeListEntry>) -> Vec<SyncEntry> {
    mal_entries
        .into_iter()
        .map(|e| SyncEntry {
            provider: external_accounts::PROVIDER_MAL.to_string(),
            provider_media_id: e.media_id,
            anilist_id: 0,
            status: NormalizedStatus::from_mal(&e.status),
            progress: e.progress,
            score: e.score,
            updated_at: e.updated_at,
            custom_lists: Vec::new(),
            hidden: false,
        })
        .collect()
}

/// Sets `anilist_id` on MAL entries (those at `0`) from anibridge, or to the
/// `-mal_id` sentinel on a miss, which reconcile can promote later.
///
/// Only reads the anibridge cache: the caller loads it first
/// (`anibridge::ensure_loaded`), which lets tests seed it directly.
pub async fn resolve_mal_anilist_ids(mut entries: Vec<SyncEntry>) -> Vec<SyncEntry> {
    for entry in &mut entries {
        if entry.anilist_id != 0 {
            continue;
        }
        match anibridge::lookup_anilist_by_mal(entry.provider_media_id).await {
            Some(al_id) => entry.anilist_id = al_id,
            None => entry.anilist_id = -entry.provider_media_id,
        }
    }
    entries
}
