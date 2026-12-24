//! Which background loop of `main.rs` keeps ending, and how long its
//! supervisor waits before starting it again. System, Health reads it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::RwLock;

/// One loop's wait, 0 while it runs. Its supervisor writes it without the
/// registry's lock.
#[derive(Default)]
pub struct TaskState {
    waiting_ms: AtomicU64,
}

impl TaskState {
    pub fn started(&self) {
        self.waiting_ms.store(0, Ordering::Relaxed);
    }

    /// The loop ended, and starts again in `wait`.
    pub fn ended(&self, wait: Duration) {
        self.waiting_ms
            .store(wait.as_millis() as u64, Ordering::Relaxed);
    }
}

#[derive(Clone, Default)]
pub struct TaskRegistry {
    tasks: Arc<RwLock<HashMap<&'static str, Arc<TaskState>>>>,
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The state of the task of that name, new or not.
    pub async fn register(&self, name: &'static str) -> Arc<TaskState> {
        self.tasks.write().await.entry(name).or_default().clone()
    }

    /// The tasks waiting `at_least` that long to start again, by name.
    pub async fn waiting(&self, at_least: Duration) -> Vec<&'static str> {
        let tasks = self.tasks.read().await;
        let mut names: Vec<&'static str> = tasks
            .iter()
            .filter(|(_, task)| {
                let ms = task.waiting_ms.load(Ordering::Relaxed);
                ms > 0 && Duration::from_millis(ms) >= at_least
            })
            .map(|(name, _)| *name)
            .collect();
        names.sort_unstable();
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_task_that_waits_long_enough_is_named() {
        let registry = TaskRegistry::new();
        let long = registry.register("zeta").await;
        long.ended(Duration::from_secs(40));
        registry
            .register("alpha")
            .await
            .ended(Duration::from_secs(40));
        registry
            .register("short")
            .await
            .ended(Duration::from_secs(5));
        registry.register("running").await.started();
        let least = Duration::from_secs(40);
        assert_eq!(registry.waiting(least).await, ["alpha", "zeta"]);

        assert!(Arc::ptr_eq(&long, &registry.register("zeta").await));
        long.started();
        assert_eq!(registry.waiting(least).await, ["alpha"]);
    }
}
