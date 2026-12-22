//! The sends to one receiver, one at a time and in order.
//!
//! An import pass raises an event per file, some 80 ms apart. Sent all at
//! once, a pack's imports ran into the receiver's rate limit (Discord
//! takes 5 requests in 2 seconds per webhook) and every one past it was
//! lost. So the events for one address take turns, and one that is
//! answered with a 429 keeps its turn, waits as long as the receiver
//! asked, and goes out again.
//!
//! A turn is per address, not per provider: two providers with the same
//! Discord webhook share its limit, and provider objects are rebuilt on
//! every settings save.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::Duration;

use super::SendError;

/// Events at one receiver, the one being sent included. Past this an
/// event is dropped and logged, as a script's run is.
pub(super) const LANE_CAPACITY: usize = 1024;

/// How often one event is sent before it is given up.
const MAX_TRIES: u32 = 5;
/// The longest wait a receiver can ask for. Discord asks for up to a
/// minute; hours are a ban, and would hold up everything behind it.
const MAX_WAIT: Duration = Duration::from_secs(5 * 60);
/// The shortest, so a `Retry-After: 0` is not five requests at once.
const MIN_WAIT: Duration = Duration::from_millis(500);

/// A turn is this mutex; tokio's hands it on in the order asked for.
pub(super) type Lane = Arc<tokio::sync::Mutex<()>>;

/// The lanes with an event in them, by address.
static LANES: LazyLock<StdMutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

/// The lane to `receiver`, to be held until the event is dealt with.
/// `None` when it is full.
pub(super) fn join(receiver: &str) -> Option<Lane> {
    let mut lanes = LANES.lock().unwrap();
    lanes.retain(|_, lane| lane.strong_count() > 0);
    let lane = match lanes.get(receiver).and_then(Weak::upgrade) {
        Some(lane) => lane,
        None => {
            let lane = Lane::default();
            lanes.insert(receiver.to_string(), Arc::downgrade(&lane));
            lane
        }
    };
    (Arc::strong_count(&lane) <= LANE_CAPACITY).then_some(lane)
}

/// How long to wait before the event goes out again, after `tries` sends.
/// `None` gives it up.
///
/// Only a 429 is worth another try: it says the receiver took nothing. A
/// timeout or a 500 can come after a delivery, and the event would arrive
/// twice.
pub(super) fn retry_in(error: &SendError, tries: u32) -> Option<Duration> {
    let SendError::RateLimited { retry_after, .. } = error else {
        return None;
    };
    if tries >= MAX_TRIES {
        return None;
    }
    // ntfy names no time: 1, 2, 4 and 8 seconds, against its one request
    // every 5 once the burst is used up.
    let asked = retry_after.unwrap_or(Duration::from_secs(1 << (tries - 1)));
    (asked <= MAX_WAIT).then_some(asked.max(MIN_WAIT))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited(secs: Option<u64>) -> SendError {
        SendError::RateLimited {
            retry_after: secs.map(Duration::from_secs),
            reason: "429".into(),
        }
    }

    #[test]
    fn only_a_rate_limit_is_waited_out() {
        assert_eq!(retry_in(&SendError::Failed("500".into()), 1), None);
        assert_eq!(retry_in(&limited(Some(2)), 1), Some(Duration::from_secs(2)));
        assert_eq!(retry_in(&limited(Some(0)), 1), Some(MIN_WAIT));
        assert_eq!(retry_in(&limited(Some(6 * 3600)), 1), None, "a ban");
        assert_eq!(retry_in(&limited(Some(2)), MAX_TRIES), None);
        let unasked: Vec<u64> = (1..MAX_TRIES)
            .map(|tries| retry_in(&limited(None), tries).unwrap().as_secs())
            .collect();
        assert_eq!(unasked, vec![1, 2, 4, 8]);
    }

    #[test]
    fn a_lane_is_one_per_address_and_has_an_end() {
        let first = join("http://a.lan/hook").unwrap();
        assert!(Arc::ptr_eq(&first, &join("http://a.lan/hook").unwrap()));
        assert!(!Arc::ptr_eq(&first, &join("http://b.lan/hook").unwrap()));
        let mut waiting = vec![first];
        while let Some(lane) = join("http://a.lan/hook") {
            waiting.push(lane);
        }
        assert_eq!(waiting.len(), LANE_CAPACITY);
        waiting.pop();
        assert!(join("http://a.lan/hook").is_some(), "one was dealt with");
    }
}
