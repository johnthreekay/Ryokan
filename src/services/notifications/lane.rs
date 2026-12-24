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
/// The longest wait a receiver can ask for, since everything behind the
/// event waits too. A longer one is read as no time given: it may well be
/// milliseconds, and the event is given up soon enough if it is not.
const MAX_WAIT: Duration = Duration::from_secs(5 * 60);
/// The shortest wait before the second send, doubled for each one after.
/// The receiver names the time of its next free place, and something else
/// that sends there can take it first.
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
    let doubled = 1 << (tries - 1);
    // ntfy names no time: 1, 2, 4 and 8 seconds, against its one request
    // every 5 once the burst is used up.
    let asked = retry_after
        .filter(|wait| *wait <= MAX_WAIT)
        .unwrap_or(Duration::from_secs(1) * doubled);
    Some(asked.max(MIN_WAIT * doubled))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limited(secs: Option<f64>) -> SendError {
        SendError::RateLimited {
            retry_after: secs.map(Duration::from_secs_f64),
            reason: "429".into(),
        }
    }

    /// The waits of an event refused every time, in seconds.
    fn waits(asked: Option<f64>) -> Vec<f64> {
        (1..=MAX_TRIES)
            .map_while(|tries| retry_in(&limited(asked), tries))
            .map(|wait| wait.as_secs_f64())
            .collect()
    }

    #[test]
    fn only_a_rate_limit_is_waited_out() {
        assert_eq!(retry_in(&SendError::Failed("500".into()), 1), None);
        assert_eq!(waits(Some(60.0)), [60.0; 4]);
        assert_eq!(waits(Some(0.3)), [0.5, 1.0, 2.0, 4.0]);
        assert_eq!(waits(Some(0.0)), [0.5, 1.0, 2.0, 4.0]);
        assert_eq!(waits(None), [1.0, 2.0, 4.0, 8.0]);
        assert_eq!(waits(Some(1755.0)), waits(None), "over the longest wait");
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
