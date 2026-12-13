//! In-memory store for manual-import preview sessions (#122).
//!
//! A preview is a multi-step conversation: scan, then the user
//! corrects matches and unticks files, then (in the import step)
//! confirms. The decisions have to live somewhere between requests,
//! and nothing about them belongs in the database, so they sit in
//! `AppState.import_sessions` under an opaque id carried in the URL.
//! Same shape as `interactive_search_cache`: `Arc<Mutex<HashMap>>`,
//! stale entries evicted on the next access, small hard cap so a
//! page-refresh loop can't pile up sessions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{ImportSession, SessionStatus};

pub type ImportSessionStore = Arc<Mutex<HashMap<String, ImportSession>>>;

/// Idle lifetime. A user comparing a big preview against their
/// library can reasonably take a while; two hours is generous without
/// keeping 50k-file sessions around all day.
pub const SESSION_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// Most sessions kept at once. Ryokan is single-user; a handful covers
/// "I opened the wizard in two tabs".
pub const MAX_SESSIONS: usize = 8;

pub fn new_store() -> ImportSessionStore {
    Arc::new(Mutex::new(HashMap::new()))
}

/// 32 hex chars from 16 random bytes. Same shape as the grab preview id.
pub fn mint_id() -> String {
    let bytes: [u8; 16] = rand::random();
    hex::encode(bytes)
}

/// Session ids are minted here, never user-supplied, so a foreign
/// string in the URL only ever misses the map. Still, reject anything
/// that isn't 32 hex chars before it reaches a lookup or a progress
/// handle.
pub fn is_valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A scan or import in flight touches its session only when it
/// finishes, so age and the cap must never evict it: the page would
/// say "expired" and the job would report the session gone after
/// every file landed.
fn is_running(s: &ImportSession) -> bool {
    matches!(s.status, SessionStatus::Scanning | SessionStatus::Importing)
}

fn evict(map: &mut HashMap<String, ImportSession>) {
    let now = Instant::now();
    map.retain(|_, s| is_running(s) || now.duration_since(s.last_touched) < SESSION_TTL);
    while map.len() > MAX_SESSIONS {
        let oldest = map
            .iter()
            .filter(|(_, s)| !is_running(s))
            .min_by_key(|(_, s)| s.last_touched)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                map.remove(&k);
            }
            None => break,
        }
    }
}

pub fn insert(store: &ImportSessionStore, mut session: ImportSession) {
    let mut map = store.lock().unwrap();
    session.last_touched = Instant::now();
    map.insert(session.id.clone(), session);
    evict(&mut map);
}

/// Clone out a session (touching it). Sessions are cloned rather than
/// borrowed so handlers never hold the store lock across an await.
pub fn get(store: &ImportSessionStore, id: &str) -> Option<ImportSession> {
    let mut map = store.lock().unwrap();
    evict(&mut map);
    let s = map.get_mut(id)?;
    s.last_touched = Instant::now();
    Some(s.clone())
}

/// Whether a session exists, without cloning it (a session holding
/// tens of thousands of files is not something to copy per keystroke).
pub fn exists(store: &ImportSessionStore, id: &str) -> bool {
    let mut map = store.lock().unwrap();
    evict(&mut map);
    map.contains_key(id)
}

/// Mutate a session in place under the lock. `f` must not block.
pub fn update<R>(
    store: &ImportSessionStore,
    id: &str,
    f: impl FnOnce(&mut ImportSession) -> R,
) -> Option<R> {
    let mut map = store.lock().unwrap();
    let s = map.get_mut(id)?;
    s.last_touched = Instant::now();
    Some(f(s))
}

/// Every live session, newest-touched first. The start page lists
/// them so a scan or import left running is reachable again without
/// its URL.
pub fn list(store: &ImportSessionStore) -> Vec<ImportSession> {
    let mut map = store.lock().unwrap();
    evict(&mut map);
    let mut all: Vec<ImportSession> = map.values().cloned().collect();
    all.sort_by_key(|s| std::cmp::Reverse(s.last_touched));
    all
}

/// Evict idle sessions past [`SESSION_TTL`] (and past the cap) with no
/// page asking: the 30 s `progress_sweep` tick calls it, so a finished
/// import's walk results go once it has sat idle that long.
pub fn sweep(store: &ImportSessionStore) {
    evict(&mut store.lock().unwrap());
}

pub fn remove(store: &ImportSessionStore, id: &str) -> bool {
    let mut map = store.lock().unwrap();
    map.remove(id).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::manual_import::{ImportMode, SessionStatus};

    /// An idle (Ready) session; eviction spares running ones.
    fn blank(id: &str) -> ImportSession {
        let mut s = ImportSession::new(
            id.to_string(),
            "/tmp/x".into(),
            ImportMode::Hardlink,
            false,
            false,
        );
        s.status = SessionStatus::Ready;
        s
    }

    #[test]
    fn mint_id_is_32_hex_and_validates() {
        let id = mint_id();
        assert!(is_valid_id(&id), "{id}");
        assert!(!is_valid_id("nope"));
        assert!(!is_valid_id(&"g".repeat(32)));
    }

    #[test]
    fn insert_get_update_remove_roundtrip() {
        let store = new_store();
        insert(&store, blank("a"));
        assert!(get(&store, "a").is_some());
        assert!(get(&store, "b").is_none());
        update(&store, "a", |s| s.status = SessionStatus::Ready);
        assert!(matches!(
            get(&store, "a").unwrap().status,
            SessionStatus::Ready
        ));
        assert!(remove(&store, "a"));
        assert!(!remove(&store, "a"));
    }

    #[test]
    fn list_is_newest_first_and_skips_stale() {
        let store = new_store();
        insert(&store, blank("first"));
        std::thread::sleep(Duration::from_millis(2));
        insert(&store, blank("second"));
        let ids: Vec<String> = list(&store).into_iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["second".to_string(), "first".to_string()]);
        {
            let mut map = store.lock().unwrap();
            map.get_mut("first").unwrap().last_touched =
                Instant::now() - SESSION_TTL - Duration::from_secs(1);
        }
        let ids: Vec<String> = list(&store).into_iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["second".to_string()]);
    }

    #[test]
    fn running_sessions_survive_the_ttl_and_the_cap() {
        let store = new_store();
        let mut old = blank("old-import");
        old.status = SessionStatus::Importing;
        insert(&store, old.clone());
        {
            let mut map = store.lock().unwrap();
            let s = map.get_mut("old-import").unwrap();
            s.last_touched = Instant::now() - SESSION_TTL - Duration::from_secs(1);
        }
        assert!(
            get(&store, "old-import").is_some(),
            "an import in flight is never aged out"
        );
        for i in 0..(MAX_SESSIONS + 3) {
            insert(&store, blank(&format!("s{i}")));
        }
        assert!(
            exists(&store, "old-import"),
            "the cap evicts idle sessions, not running ones"
        );
        assert!(!exists(&store, "s0"));
    }

    #[test]
    fn sweep_drops_idle_sessions_past_the_ttl_and_keeps_running_ones() {
        let store = new_store();
        let mut running = blank("running");
        running.status = SessionStatus::Scanning;
        insert(&store, running);
        insert(&store, blank("idle"));
        insert(&store, blank("fresh"));
        {
            let mut map = store.lock().unwrap();
            for id in ["running", "idle"] {
                map.get_mut(id).unwrap().last_touched =
                    Instant::now() - SESSION_TTL - Duration::from_secs(1);
            }
        }
        sweep(&store);
        let map = store.lock().unwrap();
        assert!(map.contains_key("running"));
        assert!(map.contains_key("fresh"));
        assert!(!map.contains_key("idle"));
    }

    #[test]
    fn stale_sessions_evicted_on_access_and_cap_drops_oldest() {
        let store = new_store();
        let mut old = blank("old");
        insert(&store, old.clone());
        {
            let mut map = store.lock().unwrap();
            old.last_touched = Instant::now() - SESSION_TTL - Duration::from_secs(1);
            map.insert("old".into(), old);
        }
        assert!(
            get(&store, "old").is_none(),
            "stale session must be evicted"
        );

        for i in 0..(MAX_SESSIONS + 3) {
            insert(&store, blank(&format!("s{i}")));
        }
        let len = store.lock().unwrap().len();
        assert_eq!(len, MAX_SESSIONS);
        assert!(get(&store, "s0").is_none(), "oldest dropped past the cap");
    }
}
