//! Cursor decisions for a sync pass: full resync or delta, which entries a
//! delta keeps, and which failed ones it tries again. Pure: the clock comes
//! in as a parameter.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::types::{MergeOutcome, SyncEntry};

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

/// Drops entries updated strictly before the cursor, except the failed ones
/// due a retry at `now`. A `None` cursor keeps everything.
///
/// The boundary is inclusive on purpose: the cursor is taken before the fetch,
/// so an entry edited at exactly `cursor` may not have been seen last pass.
/// Re-merging an unchanged entry is harmless; skipping a changed one loses it
/// until its next edit.
pub fn drop_entries_before_cursor(
    entries: Vec<SyncEntry>,
    cursor: Option<i64>,
    failed: &FailedEntries,
    now: i64,
) -> Vec<SyncEntry> {
    let Some(c) = cursor else {
        return entries;
    };
    entries
        .into_iter()
        .filter(|e| e.updated_at >= c || failed.is_due(e.provider_media_id, now))
        .collect()
}

/// The list entries whose merge failed, by the provider's own media id. The
/// cursor moves past a failed entry like any other, so a delta takes it from
/// here.
///
/// The cursor is not held back for them instead: every entry since would be
/// merged again on each delta, which adds back a series the user removed
/// from the library, and an entry that can never succeed (deleted on
/// AniList) would hold it for good.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FailedEntries(BTreeMap<i64, FailedEntry>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FailedEntry {
    /// The pass that first failed it, Unix seconds.
    since: i64,
    /// The first pass at or after this tries it again.
    retry_at: i64,
}

impl FailedEntries {
    /// Text that doesn't parse (the empty column of an account that never
    /// failed one) is no entries: the weekly full pass still tries them all.
    pub fn from_json(json: &str) -> Self {
        serde_json::from_str(json).unwrap_or_default()
    }

    pub fn to_json(&self) -> String {
        if self.0.is_empty() {
            return String::new();
        }
        serde_json::to_string(self).unwrap_or_default()
    }

    fn is_due(&self, media_id: i64, now: i64) -> bool {
        self.0.get(&media_id).is_some_and(|f| now >= f.retry_at)
    }

    /// Takes in a pass that started at `now`, merged `merged` and ended in
    /// `outcome`. `listed` is every media id on the list: an entry no longer
    /// on it is forgotten, one not yet due stays.
    ///
    /// A failed entry is due at the next pass, then waits as long again as
    /// it has been failing, so a throttled provider is asked soon and a dead
    /// entry a handful of times a week.
    pub fn record_pass(
        &mut self,
        listed: &HashSet<i64>,
        merged: &[SyncEntry],
        outcome: &MergeOutcome,
        now: i64,
    ) {
        self.0.retain(|id, _| listed.contains(id));
        let failed: HashSet<i64> = outcome.failed.iter().map(|(id, _)| *id).collect();
        for entry in merged {
            if failed.contains(&entry.anilist_id) {
                let f = self
                    .0
                    .entry(entry.provider_media_id)
                    .or_insert(FailedEntry {
                        since: now,
                        retry_at: now,
                    });
                f.retry_at = now + (now - f.since).max(0);
            } else {
                self.0.remove(&entry.provider_media_id);
            }
        }
    }
}
