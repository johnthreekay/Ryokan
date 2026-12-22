//! When the background loops in `main.rs` run.
//!
//! A paused container and a run longer than the timer's period both leave
//! ticks behind, and tokio's default is to fire every one of them at once:
//! after an hour's pause, sixty post-processing passes in a row, and four
//! RSS syncs if a tick counts as a minute.

use std::time::Duration;

use tokio::time::{Instant, Interval, MissedTickBehavior};

const MINUTE: Duration = Duration::from_secs(60);

/// A timer that fires at once and then every `period`. Of the ticks it
/// missed it fires one, and the next comes a whole period later.
pub fn every(period: Duration) -> Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval
}

/// When a task that wakes every minute last ran, by the clock: ticks that
/// were missed are minutes all the same.
pub struct LastRun {
    /// Minutes that had passed at `at`.
    earlier: i64,
    at: Instant,
}

impl LastRun {
    pub fn minutes_ago(minutes: i64) -> Self {
        Self {
            earlier: minutes,
            at: Instant::now(),
        }
    }

    /// Minutes since then, to the nearest: a tick can come a moment before
    /// the minute is full, and would otherwise wait for the next.
    pub fn minutes(&self) -> i64 {
        self.minutes_at(Instant::now())
    }

    fn minutes_at(&self, now: Instant) -> i64 {
        let passed = now.saturating_duration_since(self.at) + MINUTE / 2;
        self.earlier.saturating_add((passed.as_secs() / 60) as i64)
    }

    /// A run starts now. The next is counted from here, so a sync every 15
    /// minutes starts every 15 minutes.
    pub fn starts(&mut self) {
        *self = Self::minutes_ago(0);
    }

    /// The run is over. One that took `every` minutes or more would be due
    /// again at once, so the next is counted from its end.
    pub fn ends(&mut self, every: i64) {
        self.ends_at(Instant::now(), every);
    }

    fn ends_at(&mut self, now: Instant, every: i64) {
        let interval = MINUTE.saturating_mul(u32::try_from(every).unwrap_or(u32::MAX));
        if now.saturating_duration_since(self.at) >= interval {
            *self = Self {
                earlier: 0,
                at: now,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    /// Minutes past `at` at which a loop waking at `ticks` starts a run, each
    /// run taking `takes`.
    fn starts(ticks: &[u64], every: i64, takes: Duration) -> Vec<u64> {
        let at = Instant::now();
        let mut last = LastRun { earlier: 0, at };
        let mut started = Vec::new();
        for minute in ticks {
            let now = at + MINUTE * *minute as u32;
            if last.minutes_at(now) >= every {
                started.push(*minute);
                last = LastRun {
                    earlier: 0,
                    at: now,
                };
                last.ends_at(now + takes, every);
            }
        }
        started
    }

    #[tokio::test]
    async fn a_pause_leaves_one_tick_and_not_one_for_each_it_missed() {
        let period = Duration::from_millis(400);
        let mut ticks = every(period);
        ticks.tick().await;
        // Nothing polls the timer meanwhile, as in a paused container.
        std::thread::sleep(period * 4);
        ticks.tick().await;
        assert!(ticks.tick().now_or_never().is_none());
    }

    #[test]
    fn a_pause_is_followed_by_one_sync() {
        let quick = Duration::from_secs(5);
        let minutes: Vec<u64> = (1..=45).collect();
        assert_eq!(starts(&minutes, 15, quick), [15, 30, 45]);
        // Paused from minute 5 to minute 80. The timer's one late tick finds
        // the sync due, and the next is a whole interval on.
        let paused: Vec<u64> = (1..=5).chain(80..=110).collect();
        assert_eq!(starts(&paused, 15, quick), [80, 95, 110]);
    }

    #[test]
    fn a_sync_longer_than_its_interval_is_not_followed_by_another_at_once() {
        // Starts at 15 and ends at 35.
        let minutes: Vec<u64> = (1..=15).chain(35..=70).collect();
        let long = Duration::from_secs(20 * 60);
        assert_eq!(starts(&minutes, 15, long), [15, 50]);
        // One within it is counted from its start.
        let within = Duration::from_secs(10 * 60);
        assert_eq!(starts(&minutes, 15, within), [15, 35, 50, 65]);
    }

    #[test]
    fn a_tick_a_moment_early_is_its_minute() {
        let at = Instant::now();
        let last = LastRun { earlier: 3, at };
        assert_eq!(last.minutes_at(at), 3);
        assert_eq!(last.minutes_at(at + Duration::from_millis(59_990)), 4);
        assert_eq!(last.minutes_at(at + Duration::from_millis(60_010)), 4);
        // Never run.
        let never = LastRun {
            earlier: 10_000,
            at,
        };
        assert!(never.minutes_at(at) >= 60 * 32);
    }

    #[test]
    fn every_loop_in_main_uses_this_timer() {
        let main = include_str!("../main.rs");
        assert!(
            !main.contains("time::interval("),
            "use services::ticks::every: a plain interval fires every tick it missed"
        );
    }
}
