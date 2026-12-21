//! Cursor decisions for a sync pass: full resync or delta, and which entries
//! a delta keeps. Pure: the clock comes in as a parameter.

use super::types::SyncEntry;

/// The weekly full-resync backstop, in seconds.
pub const FULL_RESYNC_INTERVAL_SECS: i64 = 7 * 24 * 60 * 60;

/// A full resync when there is no delta cursor, no full resync on record, or
/// the last one is older than [`FULL_RESYNC_INTERVAL_SECS`].
pub fn should_full_resync(
    list_last_synced_at: Option<i64>,
    list_full_resync_at: Option<i64>,
    now_unix_ts: i64,
) -> bool {
    if list_last_synced_at.is_none() {
        return true;
    }
    match list_full_resync_at {
        None => true,
        Some(t) => now_unix_ts.saturating_sub(t) >= FULL_RESYNC_INTERVAL_SECS,
    }
}

/// Drops entries updated strictly before the cursor. `None` keeps everything.
///
/// The boundary is inclusive on purpose: the cursor is taken before the fetch,
/// so an entry edited at exactly `cursor` may not have been seen last pass.
/// Re-merging an unchanged entry is harmless; skipping a changed one loses it
/// until its next edit.
pub fn drop_entries_before_cursor(entries: Vec<SyncEntry>, cursor: Option<i64>) -> Vec<SyncEntry> {
    let Some(c) = cursor else {
        return entries;
    };
    entries.into_iter().filter(|e| e.updated_at >= c).collect()
}
