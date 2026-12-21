//! 5-minute in-memory cache for interactive-search results, so reopening
//! the picker again and again doesn't hammer Nyaa.
//!
//! - Interactive searches only. Automatic searches, RSS and grabs always
//!   hit Nyaa.
//! - Keyed by the series request id and what was searched for ([`Key`]).
//!   Settings changes don't invalidate it, except the series' own search
//!   overrides ([`forget_series`]).
//! - At most [`MAX_ENTRIES`] lists, each for [`INTERACTIVE_SEARCH_TTL`].
//!   An insert drops stale entries, then the oldest past the cap, and
//!   the 30 s `progress_sweep` tick calls [`purge_expired`].

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::services::nyaa::SearchResult;

pub const INTERACTIVE_SEARCH_TTL: Duration = Duration::from_secs(5 * 60);

/// Most result lists held at once (one is about 100 KB).
pub const MAX_ENTRIES: usize = 32;

/// What an interactive search was for: one episode, the batch list, or
/// the Wanted page's episode set (the sorted wanted episodes, since the
/// probe queries derive from them).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    Episode(i64, i32),
    Batch(i64),
    EpisodeSet(i64, Vec<i32>),
}

pub type InteractiveSearchCache = Arc<Mutex<HashMap<Key, (Instant, Arc<Vec<SearchResult>>)>>>;

pub fn new() -> InteractiveSearchCache {
    Arc::new(Mutex::new(HashMap::new()))
}

/// The cached results when a fresh entry exists. A stale one is evicted.
pub fn get(cache: &InteractiveSearchCache, key: Key) -> Option<Arc<Vec<SearchResult>>> {
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((inserted_at, results)) = guard.get(&key) {
        if inserted_at.elapsed() < INTERACTIVE_SEARCH_TTL {
            return Some(results.clone());
        }
        guard.remove(&key);
    }
    None
}

/// Store `results`, first dropping stale entries and then the oldest
/// ones while the map is at [`MAX_ENTRIES`].
pub fn insert(cache: &InteractiveSearchCache, key: Key, results: Vec<SearchResult>) {
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    guard.retain(|_, (inserted_at, _)| inserted_at.elapsed() < INTERACTIVE_SEARCH_TTL);
    guard.remove(&key);
    while guard.len() >= MAX_ENTRIES {
        let Some(oldest) = guard
            .iter()
            .min_by_key(|(_, (inserted_at, _))| *inserted_at)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        guard.remove(&oldest);
    }
    guard.insert(key, (Instant::now(), Arc::new(results)));
}

/// Drop every entry older than [`INTERACTIVE_SEARCH_TTL`].
pub fn purge_expired(cache: &InteractiveSearchCache) {
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    guard.retain(|_, (inserted_at, _)| inserted_at.elapsed() < INTERACTIVE_SEARCH_TTL);
}

impl Key {
    fn request_id(&self) -> i64 {
        match self {
            Key::Episode(id, _) | Key::Batch(id) | Key::EpisodeSet(id, _) => *id,
        }
    }
}

/// Drop every entry for a series, under any id a request may have named
/// it by (library id, AniList id). Called when the series' search
/// overrides are saved: alternate titles and numbering change what the
/// gate admits, and the old list would read as "the setting did nothing".
pub fn forget_series(cache: &InteractiveSearchCache, request_ids: &[i64]) {
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    guard.retain(|key, _| !request_ids.contains(&key.request_id()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_series_drops_every_entry_of_the_series_only() {
        let cache = new();
        insert(&cache, Key::Episode(2, 6), Vec::new());
        insert(&cache, Key::Batch(210482), Vec::new());
        insert(&cache, Key::EpisodeSet(2, vec![6, 7]), Vec::new());
        insert(&cache, Key::Episode(1, 1), Vec::new());
        forget_series(&cache, &[2, 210482]);
        assert!(get(&cache, Key::Episode(2, 6)).is_none());
        assert!(get(&cache, Key::Batch(210482)).is_none());
        assert!(get(&cache, Key::EpisodeSet(2, vec![6, 7])).is_none());
        assert!(get(&cache, Key::Episode(1, 1)).is_some());
    }

    fn sample() -> Vec<SearchResult> {
        Vec::new()
    }

    #[test]
    fn miss_returns_none() {
        let cache = new();
        assert!(get(&cache, Key::Episode(1, 5)).is_none());
    }

    #[test]
    fn insert_then_hit_returns_same_results() {
        let cache = new();
        insert(&cache, Key::Episode(1, 5), sample());
        assert!(get(&cache, Key::Episode(1, 5)).is_some());
    }

    #[test]
    fn distinct_keys_dont_collide() {
        let cache = new();
        insert(&cache, Key::Episode(1, 5), sample());
        assert!(
            get(&cache, Key::Batch(1)).is_none(),
            "batch key must not hit the per-episode entry"
        );
        assert!(
            get(&cache, Key::Episode(2, 5)).is_none(),
            "different series id must not hit another series's entry"
        );
    }

    #[test]
    fn an_episode_set_key_is_its_own_slot() {
        let cache = new();
        insert(&cache, Key::EpisodeSet(1, vec![3, 4, 5]), sample());
        assert!(get(&cache, Key::EpisodeSet(1, vec![3, 4, 5])).is_some());
        assert!(get(&cache, Key::EpisodeSet(1, vec![3, 4])).is_none());
        assert!(get(&cache, Key::Episode(1, 3)).is_none());
    }

    fn backdate(cache: &InteractiveSearchCache, key: &Key, by: Duration) {
        cache.lock().unwrap().get_mut(key).unwrap().0 = Instant::now() - by;
    }

    #[test]
    fn an_insert_drops_stale_entries() {
        let cache = new();
        insert(&cache, Key::Episode(1, 1), sample());
        backdate(
            &cache,
            &Key::Episode(1, 1),
            INTERACTIVE_SEARCH_TTL + Duration::from_secs(1),
        );
        insert(&cache, Key::Episode(1, 2), sample());
        let guard = cache.lock().unwrap();
        assert!(!guard.contains_key(&Key::Episode(1, 1)));
        assert!(guard.contains_key(&Key::Episode(1, 2)));
    }

    #[test]
    fn the_cap_keeps_the_newest_entries() {
        let cache = new();
        for ep in 0..40 {
            insert(&cache, Key::Episode(1, ep), sample());
            // Strictly older stamps for earlier inserts, whatever the
            // clock's resolution.
            backdate(
                &cache,
                &Key::Episode(1, ep),
                Duration::from_millis(40 - ep as u64),
            );
        }
        let guard = cache.lock().unwrap();
        assert_eq!(guard.len(), MAX_ENTRIES);
        for ep in 0..8 {
            assert!(!guard.contains_key(&Key::Episode(1, ep)), "ep {ep}");
        }
        for ep in 8..40 {
            assert!(guard.contains_key(&Key::Episode(1, ep)), "ep {ep}");
        }
    }

    #[test]
    fn re_inserting_a_key_at_the_cap_evicts_nothing_else() {
        let cache = new();
        for ep in 0..MAX_ENTRIES as i32 {
            insert(&cache, Key::Episode(1, ep), sample());
        }
        insert(&cache, Key::Episode(1, 5), sample());
        assert_eq!(cache.lock().unwrap().len(), MAX_ENTRIES);
    }

    #[test]
    fn purge_expired_drops_only_stale_entries() {
        let cache = new();
        insert(&cache, Key::Episode(1, 1), sample());
        insert(&cache, Key::Batch(1), sample());
        backdate(
            &cache,
            &Key::Batch(1),
            INTERACTIVE_SEARCH_TTL + Duration::from_secs(1),
        );
        purge_expired(&cache);
        let guard = cache.lock().unwrap();
        assert!(guard.contains_key(&Key::Episode(1, 1)));
        assert!(!guard.contains_key(&Key::Batch(1)));
    }

    #[test]
    fn stale_entries_are_evicted_on_lookup() {
        let cache = new();
        let stale_time = Instant::now() - (INTERACTIVE_SEARCH_TTL + Duration::from_secs(1));
        cache
            .lock()
            .unwrap()
            .insert(Key::Episode(1, 5), (stale_time, Arc::new(sample())));
        assert!(get(&cache, Key::Episode(1, 5)).is_none());
        assert!(
            cache.lock().unwrap().get(&Key::Episode(1, 5)).is_none(),
            "stale entry must be evicted, not just returned as a miss"
        );
    }
}
