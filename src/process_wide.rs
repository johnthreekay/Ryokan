//! Process-wide values the unit tests don't share.
//!
//! nextest runs each test in a process of its own, plain `cargo test` each on
//! a thread of its own in one process. There a lock one test holds, or a table
//! keyed by a row id (every test database counts from 1), would show in the
//! tests beside it.

/// A `LazyLock`, of which each unit test has its own: for a job lock, a memo
/// or a flag. The copy goes by thread, so the worker threads of a multi-thread
/// test have others than its main thread. What has to hold between those is
/// keyed by the database instead (`grabbed_torrents::gate_key`).
#[cfg(not(test))]
pub type ProcessWide<T> = std::sync::LazyLock<T>;

#[cfg(test)]
pub struct ProcessWide<T: 'static> {
    new: fn() -> T,
    by_thread: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<std::thread::ThreadId, &'static T>>,
    >,
}

#[cfg(test)]
impl<T> ProcessWide<T> {
    pub const fn new(new: fn() -> T) -> Self {
        Self {
            new,
            by_thread: std::sync::LazyLock::new(Default::default),
        }
    }
}

#[cfg(test)]
impl<T> std::ops::Deref for ProcessWide<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.by_thread
            .lock()
            .unwrap()
            .entry(std::thread::current().id())
            .or_insert_with(|| Box::leak(Box::new((self.new)())))
    }
}
