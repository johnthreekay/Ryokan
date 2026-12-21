//! In-memory store for pending OAuth attempts: the state nonce (and for
//! MAL the PKCE verifier) between `/start` and `/submit`.
//!
//! One attempt per provider: a second `/start` replaces the first, since
//! clicking Link again abandons it. Attempts expire after 10 minutes. A
//! restart drops them; the user clicks Link again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const OAUTH_STATE_TTL: Duration = Duration::from_secs(10 * 60);

/// What survives between `/start` and `/submit` for a single pending
/// attempt.
///
/// `Debug` is hand-written so neither the verifier nor the state nonce
/// reaches a log through a stray `{attempt:?}`.
#[derive(Clone)]
pub struct OAuthAttempt {
    /// PKCE code verifier (43-char base64url). MAL uses
    /// `code_challenge_method = plain`, so the challenge sent is this
    /// verifier. Empty for AniList (implicit grant, no PKCE).
    pub verifier: String,
    /// CSRF nonce sent at `/start` and expected back in the pasted
    /// callback URL, so a URL an attacker tricked the user into pasting
    /// is refused.
    pub state: String,
    pub started_at: Instant,
}

impl std::fmt::Debug for OAuthAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthAttempt")
            .field("verifier", &"<redacted>")
            .field("state", &"<redacted>")
            .field("started_at", &self.started_at)
            .finish()
    }
}

/// The pending attempt by provider (`"anilist"` / `"mal"`).
pub type OAuthStateStore = Arc<Mutex<HashMap<String, OAuthAttempt>>>;

pub fn new() -> OAuthStateStore {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Store an attempt for `provider`, replacing any pending one.
pub fn stash(store: &OAuthStateStore, provider: &str, verifier: String, state: String) {
    let mut guard = store.lock().unwrap_or_else(|p| p.into_inner());
    // Sweep expired attempts on every write. The map holds at most one
    // entry per provider anyway.
    evict_expired(&mut guard);
    guard.insert(
        provider.to_string(),
        OAuthAttempt {
            verifier,
            state,
            started_at: Instant::now(),
        },
    );
}

/// Remove and return the pending attempt for `provider`. `None` when
/// there is none or it is past [`OAUTH_STATE_TTL`]. Single-use.
pub fn take(store: &OAuthStateStore, provider: &str) -> Option<OAuthAttempt> {
    let mut guard = store.lock().unwrap_or_else(|p| p.into_inner());
    let attempt = guard.remove(provider)?;
    if attempt.started_at.elapsed() > OAUTH_STATE_TTL {
        return None;
    }
    Some(attempt)
}

fn evict_expired(map: &mut HashMap<String, OAuthAttempt>) {
    map.retain(|_, a| a.started_at.elapsed() <= OAUTH_STATE_TTL);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_on_empty_store_returns_none() {
        let store = new();
        assert!(take(&store, "mal").is_none());
    }

    #[test]
    fn stash_then_take_returns_attempt_once() {
        let store = new();
        stash(&store, "mal", "abc-verifier".into(), "state-xyz".into());
        let got = take(&store, "mal").expect("first take");
        assert_eq!(got.verifier, "abc-verifier");
        assert_eq!(got.state, "state-xyz");
        // Single-use, so a submit can't be replayed against the slot.
        assert!(take(&store, "mal").is_none());
    }

    #[test]
    fn providers_have_independent_slots() {
        let store = new();
        stash(&store, "anilist", "al-v".into(), "al-state".into());
        stash(&store, "mal", "mal-v".into(), "mal-state".into());
        assert_eq!(
            take(&store, "anilist").map(|a| a.state),
            Some("al-state".into())
        );
        // Taking `anilist` must not evict `mal`'s slot.
        assert_eq!(
            take(&store, "mal").map(|a| a.state),
            Some("mal-state".into())
        );
    }

    #[test]
    fn second_stash_overwrites_first_for_same_provider() {
        // Clicking Link again replaces the abandoned attempt.
        let store = new();
        stash(&store, "mal", "first".into(), "first-s".into());
        stash(&store, "mal", "second".into(), "second-s".into());
        let got = take(&store, "mal").unwrap();
        assert_eq!(got.verifier, "second");
        assert_eq!(got.state, "second-s");
    }

    #[test]
    fn stale_attempt_is_evicted_on_take() {
        let store = new();
        // A stale attempt, inserted directly.
        let stale = OAuthAttempt {
            verifier: "old-verifier".into(),
            state: "old-state".into(),
            started_at: Instant::now() - (OAUTH_STATE_TTL + Duration::from_secs(1)),
        };
        store.lock().unwrap().insert("mal".into(), stale);
        assert!(
            take(&store, "mal").is_none(),
            "past-TTL attempt must not be returned"
        );
    }
}
