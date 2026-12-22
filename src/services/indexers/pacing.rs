//! Per-indexer request pacing: at most [`MAX_IN_FLIGHT`] requests at one
//! indexer, started at least [`GAP`] apart.
//!
//! One search asks a question per title, and a series search repeats that
//! for every episode. A private tracker bans an account for such a burst, a
//! Usenet indexer answers 429, and Prowlarr passes a tracker one request
//! every couple of seconds, so what is sent faster waits there until it
//! times out here.
//!
//! Keyed by indexer id and process-wide, like [`super::cooldown`]: every
//! search and RSS poll shares one budget per indexer, and a settings save,
//! which rebuilds the clients, does not start a fresh one.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// Requests one indexer is sent at a time.
pub const MAX_IN_FLIGHT: usize = 2;

/// The least time between the starts of two requests to one indexer.
pub const GAP: Duration = Duration::from_millis(250);

struct Pace {
    permits: Arc<Semaphore>,
    /// When the next request may start.
    next: StdMutex<Instant>,
}

/// One entry per indexer id seen since the start.
static PACES: LazyLock<StdMutex<HashMap<i64, Arc<Pace>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

/// Wait for this indexer's next turn. The request holds the returned permit
/// until its answer is read.
pub async fn turn(indexer_id: i64) -> OwnedSemaphorePermit {
    let pace = PACES
        .lock()
        .unwrap()
        .entry(indexer_id)
        .or_insert_with(|| {
            Arc::new(Pace {
                permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
                next: StdMutex::new(Instant::now()),
            })
        })
        .clone();
    let permit = pace
        .permits
        .clone()
        .acquire_owned()
        .await
        .expect("the pacing semaphore is never closed");
    let start = {
        let mut next = pace.next.lock().unwrap();
        let start = (*next).max(Instant::now());
        *next = start + GAP;
        start
    };
    tokio::time::sleep_until(start).await;
    permit
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::join_all;

    // The table is process-wide: each test uses ids of its own.

    #[tokio::test]
    async fn requests_to_one_indexer_start_a_gap_apart() {
        let begin = Instant::now();
        let mut starts = join_all((0..4).map(|_| async {
            let _turn = turn(7301).await;
            begin.elapsed()
        }))
        .await;
        starts.sort();
        for (n, start) in starts.iter().enumerate() {
            assert!(*start >= GAP * n as u32, "{starts:?}");
        }
    }

    #[tokio::test]
    async fn a_third_request_waits_for_one_of_two_to_be_answered() {
        let (first, _second) = (turn(7302).await, turn(7302).await);
        let mut third = std::pin::pin!(turn(7302));
        assert!(
            tokio::time::timeout(GAP * 2, &mut third).await.is_err(),
            "two are unanswered"
        );
        drop(first);
        assert!(
            tokio::time::timeout(GAP * 2, &mut third).await.is_ok(),
            "a place is free"
        );
    }

    #[tokio::test]
    async fn one_indexers_queue_does_not_hold_up_another() {
        let _busy = (turn(7303).await, turn(7303).await);
        assert!(
            tokio::time::timeout(GAP, turn(7304)).await.is_ok(),
            "the other indexer is idle"
        );
    }
}
