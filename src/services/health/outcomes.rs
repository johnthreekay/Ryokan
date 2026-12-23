//! How it went the last times Ryokan asked something of another service,
//! told by the code that asked. Kept in memory: after a restart it takes a
//! few requests to know again.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::process_wide::ProcessWide;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Service {
    Nyaa,
    Indexer(i64),
    /// A direct RSS feed.
    Feed(i64),
    /// A notification provider.
    Provider(i64),
}

/// Requests that failed in a row.
#[derive(Debug, Clone)]
pub struct Failing {
    first: Instant,
    last: Instant,
    times: u32,
    pub error: String,
}

impl Failing {
    /// More than a bad moment: failed more than once, and for a while.
    pub fn keeps_failing(&self) -> bool {
        self.times > 1 && self.lasted() >= Duration::from_secs(10 * 60)
    }

    pub fn for_hours(&self) -> bool {
        self.lasted() >= Duration::from_secs(6 * 3600)
    }

    fn lasted(&self) -> Duration {
        self.last.duration_since(self.first)
    }
}

/// A failure nobody has tried again since says nothing about now.
const FORGET_AFTER: Duration = Duration::from_secs(24 * 3600);

static FAILING: LazyLock<Mutex<HashMap<Service, Failing>>> = LazyLock::new(Default::default);

pub fn worked(service: Service) {
    FAILING.lock().unwrap().remove(&service);
}

pub fn failed(service: Service, error: &str) {
    failed_at(service, error, Instant::now());
}

pub(super) fn failed_at(service: Service, error: &str, now: Instant) {
    let mut all = FAILING.lock().unwrap();
    all.retain(|_, failing| now.duration_since(failing.last) < FORGET_AFTER);
    let failing = all.entry(service).or_insert_with(|| Failing {
        first: now,
        last: now,
        times: 0,
        error: String::new(),
    });
    failing.last = now;
    failing.times += 1;
    failing.error = error.to_string();
}

pub fn failing(service: Service) -> Option<Failing> {
    let all = FAILING.lock().unwrap();
    all.get(&service)
        .filter(|failing| failing.last.elapsed() < FORGET_AFTER)
        .cloned()
}

/// A finished download whose files Ryokan can't see, by grab id: when the
/// import last looked, and for what. It looks every minute, so one that
/// isn't told again is over.
static UNSEEN: ProcessWide<Mutex<HashMap<i64, (Instant, Unseen)>>> =
    ProcessWide::new(Default::default);

const UNSEEN_LASTS: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Unseen {
    pub client: Option<i64>,
    /// Where the files should be.
    pub path: String,
}

pub fn download_unseen(grab_id: i64, download: Unseen) {
    let mut unseen = UNSEEN.lock().unwrap();
    unseen.retain(|_, (at, _)| at.elapsed() < UNSEEN_LASTS);
    unseen.insert(grab_id, (Instant::now(), download));
}

/// Sorted, so those of one client are together.
pub fn unseen_downloads() -> Vec<Unseen> {
    let unseen = UNSEEN.lock().unwrap();
    let mut downloads: Vec<Unseen> = unseen
        .values()
        .filter(|(at, _)| at.elapsed() < UNSEEN_LASTS)
        .map(|(_, download)| download.clone())
        .collect();
    downloads.sort_unstable();
    downloads
}
