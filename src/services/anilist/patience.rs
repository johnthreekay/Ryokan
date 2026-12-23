//! More than one try for a caller that can wait. A search or lookup that
//! fails is given up on at once elsewhere: MyAnimeList answers a search, and
//! a sweep comes back. A Library Import scan has one go at a card, and
//! MyAnimeList's answer to it is the worse one.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;

use super::rate_limit::anilist_cooldown_left;

/// Requests one search or lookup may take.
const TRIES: usize = 3;

/// The pause before each further try.
const PAUSES: [Duration; TRIES - 1] = if cfg!(any(test, feature = "test-support")) {
    [Duration::from_millis(200), Duration::from_millis(500)]
} else {
    [Duration::from_secs(2), Duration::from_secs(5)]
};

/// The longest cooldown waited out: AniList's one-minute window and its
/// margin, but not the five minutes after a Cloudflare block.
const SHORT_COOLDOWN: Duration = Duration::from_secs(65);

#[derive(Default)]
struct Patience {
    /// One search or lookup used every try in vain.
    spent: AtomicBool,
    /// Wakes whoever is still waiting for its own next try.
    ended: Notify,
}

tokio::task_local! {
    static PATIENCE: Arc<Patience>;
}

/// Run `job` with [`TRIES`] tries for each AniList search and lookup in it.
/// Once one has failed them all AniList is down, and the rest of the job
/// gets one try each, so an outage costs the wait once and not per title.
pub async fn patiently<F: Future>(job: F) -> F::Output {
    PATIENCE.scope(Arc::default(), job).await
}

/// The tries of one search or lookup: a single one outside [`patiently`].
pub(super) struct Tries {
    patience: Option<Arc<Patience>>,
    sent: usize,
    waited: usize,
}

impl Tries {
    pub(super) fn new() -> Self {
        Self {
            patience: PATIENCE.try_with(Arc::clone).ok(),
            sent: 0,
            waited: 0,
        }
    }

    /// The job's patience, while it lasts and this one has tries left.
    fn patience(&self) -> Option<&Patience> {
        self.patience
            .as_deref()
            .filter(|p| self.sent < TRIES && !p.spent.load(Ordering::Relaxed))
    }

    /// Whether AniList may be asked now. A short cooldown is waited out, at
    /// most once for each further try: something else in the process can keep
    /// starting new ones.
    pub(super) async fn ready(&mut self) -> bool {
        while let Some(left) = anilist_cooldown_left() {
            let Some(patience) = self.patience().filter(|_| left <= SHORT_COOLDOWN) else {
                return false;
            };
            if self.waited == PAUSES.len() {
                patience.give_up();
                return false;
            }
            patience.pause(left).await;
            self.waited += 1;
        }
        self.sent += 1;
        true
    }

    /// After a failure: pauses and says yes when AniList is to be asked again.
    pub(super) async fn again(&mut self) -> bool {
        match (self.patience(), &self.patience) {
            (Some(patience), _) => patience.pause(PAUSES[self.sent - 1]).await,
            (None, Some(patience)) if self.sent == TRIES => patience.give_up(),
            _ => {}
        }
        self.patience().is_some()
    }
}

impl Patience {
    fn give_up(&self) {
        self.spent.store(true, Ordering::Relaxed);
        self.ended.notify_waiters();
    }

    async fn pause(&self, length: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(length) => {}
            _ = self.ended.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::rate_limit::{
        COOLDOWN_TEST_LOCK, reset_state_for_tests, set_cooldown_until_now_plus,
    };
    use super::*;
    use std::time::Instant;

    fn with_no_cooldown(job: impl Future<Output = ()>) {
        let _g = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_state_for_tests();
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(job);
        reset_state_for_tests();
    }

    /// The requests a search takes that AniList never answers.
    async fn requests_in_vain() -> usize {
        let mut tries = Tries::new();
        while tries.ready().await && tries.again().await {}
        tries.sent
    }

    #[test]
    fn an_outage_costs_three_tries_once() {
        with_no_cooldown(async {
            assert_eq!(requests_in_vain().await, 1, "nobody waits here");
            patiently(async {
                let began = Instant::now();
                assert_eq!(requests_in_vain().await, 3);
                assert!(began.elapsed() >= PAUSES[0] + PAUSES[1]);
                let began = Instant::now();
                assert_eq!(requests_in_vain().await, 1);
                assert_eq!(requests_in_vain().await, 1);
                assert!(began.elapsed() < PAUSES[0]);
            })
            .await;
            // The next scan asks again.
            patiently(async { assert_eq!(requests_in_vain().await, 3) }).await;
        });
    }

    /// The searches of a scan run side by side. One that is still waiting for
    /// its next try stops when another has used all of its own.
    #[test]
    fn a_waiting_search_stops_with_the_one_that_gave_up() {
        with_no_cooldown(patiently(async {
            let began = Instant::now();
            let late = async {
                tokio::time::sleep(PAUSES[0] * 2).await;
                requests_in_vain().await
            };
            assert_eq!(tokio::join!(requests_in_vain(), late), (3, 2));
            assert!(began.elapsed() < PAUSES[0] * 3 + PAUSES[1], "woken early");
        }));
    }

    #[test]
    fn a_short_cooldown_is_waited_out() {
        const SHORT: Duration = Duration::from_millis(100);
        with_no_cooldown(async {
            set_cooldown_until_now_plus(SHORT);
            assert!(!Tries::new().ready().await, "nobody waits here");
            patiently(async {
                assert!(Tries::new().ready().await);
                assert!(anilist_cooldown_left().is_none());

                // Another part of the process keeps running into the limit.
                let limited = async {
                    loop {
                        set_cooldown_until_now_plus(SHORT);
                        tokio::time::sleep(SHORT / 10).await;
                    }
                };
                tokio::select! {
                    biased;
                    _ = limited => {}
                    ready = async { Tries::new().ready().await } => assert!(!ready),
                }
                let began = Instant::now();
                set_cooldown_until_now_plus(SHORT_COOLDOWN);
                assert!(!Tries::new().ready().await, "and then no more waits");
                assert!(began.elapsed() < SHORT);
            })
            .await;
        });
    }

    #[test]
    fn a_long_cooldown_is_not_waited_out() {
        with_no_cooldown(patiently(async {
            let began = Instant::now();
            set_cooldown_until_now_plus(SHORT_COOLDOWN * 2);
            assert!(!Tries::new().ready().await);
            assert!(began.elapsed() < PAUSES[0]);
        }));
    }
}
