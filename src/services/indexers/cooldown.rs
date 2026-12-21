//! Per-indexer 429 cooldown table.
//!
//! Keyed by indexer id because each Prowlarr-fronted indexer has its own
//! rate-limit budget: a 429 on one must not silence the others. On a 429
//! the torznab client stamps `Retry-After` (default [`COOLDOWN_DEFAULT`],
//! capped at [`COOLDOWN_MAX`]), and `fetch()` refuses calls for that id
//! until it lifts, so a 429 storm doesn't earn more 429s.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};

/// For a 429 without a parseable `Retry-After`.
pub const COOLDOWN_DEFAULT: Duration = Duration::from_secs(60);

/// Cap on `Retry-After`, so an indexer claiming a 24h backoff isn't
/// shut out for a day.
pub const COOLDOWN_MAX: Duration = Duration::from_secs(300);

static COOLDOWN_UNTIL: LazyLock<StdMutex<HashMap<i64, Instant>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

/// How long until the indexer's cooldown lifts, `None` when none is
/// active. Removes an expired entry, which keeps the map bounded.
pub fn remaining(indexer_id: i64) -> Option<Duration> {
    let mut guard = COOLDOWN_UNTIL.lock().ok()?;
    let until = *guard.get(&indexer_id)?;
    let now = Instant::now();
    if now < until {
        Some(until - now)
    } else {
        guard.remove(&indexer_id);
        None
    }
}

/// Stamp a cooldown for this indexer. A later 429 replaces the deadline
/// outright, shorter or longer.
pub fn record_429(indexer_id: i64, retry_after_secs: Option<u64>) {
    let dur = retry_after_secs
        .map(Duration::from_secs)
        .unwrap_or(COOLDOWN_DEFAULT)
        .min(COOLDOWN_MAX);
    if let Ok(mut guard) = COOLDOWN_UNTIL.lock() {
        guard.insert(indexer_id, Instant::now() + dur);
    }
}

/// Test-only: drop one id's stamp. Prefer this to
/// [`clear_all_for_tests`]: the table is process-wide, and clearing it
/// all races other tests' stamps.
#[cfg(any(test, feature = "test-support"))]
pub fn remove_for_tests(indexer_id: i64) {
    if let Ok(mut guard) = COOLDOWN_UNTIL.lock() {
        guard.remove(&indexer_id);
    }
}

/// Test-only: drop every stamp. Races concurrent tests; prefer
/// [`remove_for_tests`].
#[cfg(any(test, feature = "test-support"))]
pub fn clear_all_for_tests() {
    if let Ok(mut guard) = COOLDOWN_UNTIL.lock() {
        guard.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The table is process-wide: each test owns its own ids (7xxx; the
    // torznab wiremock fixture uses 7) and cleans up with
    // `remove_for_tests`.

    #[test]
    fn record_429_with_retry_after_sets_clamped_cooldown() {
        let id = 7100;
        remove_for_tests(id);
        // 600s upstream Retry-After is clamped to COOLDOWN_MAX (300s).
        record_429(id, Some(600));
        let r = remaining(id).expect("cooldown active immediately");
        assert!(
            r <= COOLDOWN_MAX && r > COOLDOWN_MAX - Duration::from_secs(1),
            "expected ~{}s, got {:?}",
            COOLDOWN_MAX.as_secs(),
            r
        );
        remove_for_tests(id);
    }

    #[test]
    fn record_429_without_retry_after_uses_default() {
        let id = 7200;
        remove_for_tests(id);
        record_429(id, None);
        let r = remaining(id).expect("cooldown active immediately");
        assert!(
            r <= COOLDOWN_DEFAULT && r > COOLDOWN_DEFAULT - Duration::from_secs(1),
            "expected ~{}s default, got {:?}",
            COOLDOWN_DEFAULT.as_secs(),
            r
        );
        remove_for_tests(id);
    }

    #[test]
    fn remaining_returns_none_for_unstamped_indexer() {
        let id = 7900;
        remove_for_tests(id);
        assert!(remaining(id).is_none());
    }

    #[test]
    fn record_429_is_per_id_not_global() {
        let a = 7300;
        let b = 7301;
        remove_for_tests(a);
        remove_for_tests(b);
        record_429(a, Some(60));
        assert!(remaining(a).is_some(), "id {a} should be cooled down");
        assert!(
            remaining(b).is_none(),
            "id {b} must NOT inherit id {a}'s cooldown — per-tracker rate-limit budget"
        );
        remove_for_tests(a);
    }

    #[test]
    fn later_429_replaces_earlier_cooldown_window() {
        let id = 7400;
        remove_for_tests(id);
        record_429(id, Some(30));
        let first = remaining(id).expect("first cooldown active");
        // A second 429 with a longer Retry-After should extend the
        // window, not be ignored.
        record_429(id, Some(120));
        let second = remaining(id).expect("second cooldown active");
        assert!(
            second > first,
            "second cooldown ({second:?}) must extend past the first ({first:?})"
        );
        remove_for_tests(id);
    }
}
