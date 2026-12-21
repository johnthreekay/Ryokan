//! Live status of the supervised background loops in `main.rs` (status,
//! exit count, last exit cause, current backoff), shown on the System page.
//!
//! Each supervise loop takes its `Arc<TaskState>` once at registration and
//! then only writes atomics on it, so the lock is touched again only by a
//! snapshot read.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering};

use serde::Serialize;
use tokio::sync::RwLock;

/// Stored as a `u8` in an atomic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TaskStatus {
    Running = 0,
    /// The future ended and the loop is sleeping before respawning.
    Backoff = 1,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Running => "running",
            TaskStatus::Backoff => "backoff",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => TaskStatus::Backoff,
            _ => TaskStatus::Running,
        }
    }
}

/// Why the task's last iteration ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitKind {
    /// Never exited.
    None = 0,
    /// The future returned. Every task is an endless loop, so this means
    /// something is wrong.
    Normal = 1,
    Panic = 2,
    /// A join error other than a panic (cancellation, runtime drop).
    JoinError = 3,
}

impl ExitKind {
    fn as_str(self) -> &'static str {
        match self {
            ExitKind::None => "none",
            ExitKind::Normal => "normal",
            ExitKind::Panic => "panic",
            ExitKind::JoinError => "join_error",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => ExitKind::Normal,
            2 => ExitKind::Panic,
            3 => ExitKind::JoinError,
            _ => ExitKind::None,
        }
    }
}

/// Per-task state, all atomics.
///
/// A snapshot is not consistent across fields: each `mark_*` writes several
/// atomics with `Relaxed`, so a reader can briefly see e.g. `Backoff` with
/// `current_backoff_ms = 0`. Fine for the System page's polling; don't
/// alert off a single read.
pub struct TaskState {
    pub name: &'static str,
    /// Unix seconds when the latest iteration started, 0 before the first.
    started_at: AtomicI64,
    /// Unix seconds of the latest exit, 0 if it never exited.
    last_exit_at: AtomicI64,
    last_exit_kind: AtomicU8,
    /// Exits since registration, never reset.
    exit_count: AtomicU64,
    /// Sleep before the next respawn, 0 while `Running`.
    current_backoff_ms: AtomicU64,
    status: AtomicU8,
}

impl TaskState {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            started_at: AtomicI64::new(0),
            last_exit_at: AtomicI64::new(0),
            last_exit_kind: AtomicU8::new(ExitKind::None as u8),
            exit_count: AtomicU64::new(0),
            current_backoff_ms: AtomicU64::new(0),
            status: AtomicU8::new(TaskStatus::Running as u8),
        }
    }

    /// Called right before each iteration is spawned.
    pub fn mark_started(&self, unix_seconds: i64) {
        self.started_at.store(unix_seconds, Ordering::Relaxed);
        self.current_backoff_ms.store(0, Ordering::Relaxed);
        self.status
            .store(TaskStatus::Running as u8, Ordering::Relaxed);
    }

    /// Called when the iteration's join handle resolves.
    pub fn mark_exited(&self, unix_seconds: i64, kind: ExitKind) {
        self.last_exit_at.store(unix_seconds, Ordering::Relaxed);
        self.last_exit_kind.store(kind as u8, Ordering::Relaxed);
        self.exit_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Called as the loop starts sleeping before a respawn.
    pub fn mark_backoff(&self, backoff_ms: u64) {
        self.current_backoff_ms.store(backoff_ms, Ordering::Relaxed);
        self.status
            .store(TaskStatus::Backoff as u8, Ordering::Relaxed);
    }
}

/// Registration table. Each supervise loop holds its own `Arc<TaskState>`.
#[derive(Clone, Default)]
pub struct TaskRegistry {
    tasks: Arc<RwLock<HashMap<&'static str, Arc<TaskState>>>>,
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a task. A name already registered gets its existing handle.
    pub async fn register(&self, name: &'static str) -> Arc<TaskState> {
        let mut tasks = self.tasks.write().await;
        if let Some(existing) = tasks.get(name) {
            return existing.clone();
        }
        let state = Arc::new(TaskState::new(name));
        tasks.insert(name, state.clone());
        state
    }

    /// Snapshot for `/api/system/tasks`, sorted by name.
    pub async fn snapshot(&self) -> Vec<TaskSnapshot> {
        let tasks = self.tasks.read().await;
        let mut out: Vec<TaskSnapshot> = tasks.values().map(snapshot_one).collect();
        out.sort_by_key(|s| s.name);
        out
    }
}

/// One task's state as served by `/api/system/tasks`.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TaskSnapshot {
    pub name: &'static str,
    /// `running`, or `backoff` (the task ended and is waiting to respawn).
    #[schema(example = "running")]
    pub status: &'static str,
    /// Unix seconds when the latest iteration started, 0 before the first.
    pub started_at: i64,
    /// Unix seconds when the latest iteration ended, 0 if it never has.
    pub last_exit_at: i64,
    /// Cause of the latest exit: `none` (never exited), `normal` (the
    /// task's loop returned, which it never should), `panic`, or
    /// `join_error` (cancellation, runtime drop).
    #[schema(example = "none")]
    pub last_exit_kind: &'static str,
    /// Exits since registration. After N exits the task has been spawned
    /// N+1 times.
    pub exit_count: u64,
    /// Wait before the next respawn, 0 while running.
    pub current_backoff_ms: u64,
}

fn snapshot_one(state: &Arc<TaskState>) -> TaskSnapshot {
    TaskSnapshot {
        name: state.name,
        status: TaskStatus::from_u8(state.status.load(Ordering::Relaxed)).as_str(),
        started_at: state.started_at.load(Ordering::Relaxed),
        last_exit_at: state.last_exit_at.load(Ordering::Relaxed),
        last_exit_kind: ExitKind::from_u8(state.last_exit_kind.load(Ordering::Relaxed)).as_str(),
        exit_count: state.exit_count.load(Ordering::Relaxed),
        current_backoff_ms: state.current_backoff_ms.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn register_returns_same_handle_for_repeated_names() {
        let reg = TaskRegistry::new();
        let a = reg.register("rss_sync").await;
        let b = reg.register("rss_sync").await;
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[tokio::test]
    async fn lifecycle_transitions_visible_in_snapshot() {
        let reg = TaskRegistry::new();
        let state = reg.register("test_task").await;
        let t0 = now();
        state.mark_started(t0);

        let snap = reg.snapshot().await;
        let task = snap.iter().find(|s| s.name == "test_task").unwrap();
        assert_eq!(task.status, "running");
        assert_eq!(task.started_at, t0);
        assert_eq!(task.last_exit_at, 0);
        assert_eq!(task.last_exit_kind, "none");
        assert_eq!(task.exit_count, 0);
        assert_eq!(task.current_backoff_ms, 0);

        state.mark_exited(t0 + 10, ExitKind::Panic);
        state.mark_backoff(5_000);
        let snap = reg.snapshot().await;
        let task = snap.iter().find(|s| s.name == "test_task").unwrap();
        assert_eq!(task.status, "backoff");
        assert_eq!(task.last_exit_at, t0 + 10);
        assert_eq!(task.last_exit_kind, "panic");
        assert_eq!(task.exit_count, 1);
        assert_eq!(task.current_backoff_ms, 5_000);
    }

    #[tokio::test]
    async fn mark_started_clears_backoff_field() {
        // Otherwise the System page shows a countdown for a running task.
        let reg = TaskRegistry::new();
        let state = reg.register("t").await;
        state.mark_exited(100, ExitKind::Normal);
        state.mark_backoff(5_000);
        let before = reg.snapshot().await[0].current_backoff_ms;
        assert_eq!(before, 5_000);

        state.mark_started(200);
        let after = reg.snapshot().await[0].current_backoff_ms;
        assert_eq!(after, 0, "backoff must clear when iteration restarts");
    }

    #[tokio::test]
    async fn snapshot_sorted_by_name_for_stable_render() {
        let reg = TaskRegistry::new();
        reg.register("zeta").await;
        reg.register("alpha").await;
        reg.register("middle").await;
        let snap = reg.snapshot().await;
        let names: Vec<&str> = snap.iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["alpha", "middle", "zeta"]);
    }
}
