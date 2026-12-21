//! In-memory progress events for long-running user-triggered jobs.
//!
//! The frontend mints an opaque `progress_id` and sends it with the
//! trigger. The handler binds it with [`ProgressRegistry::register`] and
//! runs the work inside the [`EMITTER`] task-local, so any callee can
//! [`emit`] without a handle in its signature. The frontend polls
//! `GET /api/progress/{id}?since={n}` into a sticky toast. A terminal event
//! marks the job finished, and the sweep drops it after a grace period so
//! the last poll still sees the final state.
//!
//! Polling rather than SSE: SSE would need an extra stream dependency, and
//! one request per ~500ms is cheap.

use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub type JobId = String;

#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct ProgressEvent {
    /// Stable stage id (`"search"`, `"score"`, `"grab"`, `"done"`, `"error"`).
    pub stage: String,
    /// Toast accent: `"info"`, `"success"`, `"warn"`, `"error"`.
    pub kind: String,
    /// Replaces the toast title in place.
    pub title: String,
    /// Replaces the toast body in place. `None` clears it.
    pub body: Option<String>,
    /// Last event of the job: the frontend stops polling.
    pub terminal: bool,
}

struct ProgressJob {
    events: Vec<ProgressEvent>,
    finished_at: Option<Instant>,
    /// When the job was registered or last got an event.
    last_activity: Instant,
}

/// How long an unfinished job is kept with no event. This drops a job
/// whose handler registered it and then returned early. A running job emits
/// at every file or series, so it is never swept however long it runs.
pub const MAX_UNFINISHED: Duration = Duration::from_secs(6 * 60 * 60);

/// Snapshot of a job's buffered events past the caller's cursor.
#[derive(Serialize, utoipa::ToSchema)]
pub struct ProgressPoll {
    pub events: Vec<ProgressEvent>,
    pub next_cursor: usize,
    pub terminal: bool,
}

/// Process-wide registry of in-flight jobs. Cheap to clone.
#[derive(Clone, Default)]
pub struct ProgressRegistry {
    jobs: Arc<Mutex<HashMap<JobId, ProgressJob>>>,
}

/// Cap on a client-supplied `progress_id`, so a client can't fill the
/// registry with huge keys.
pub const PROGRESS_ID_MAX_LEN: usize = 64;

impl ProgressRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind `id` to a fresh event buffer. Re-registering an existing id
    /// keeps its buffer, so a client retry can't wipe a running job's events.
    pub async fn register(&self, id: JobId) -> ProgressHandle {
        let mut jobs = self.jobs.lock().await;
        jobs.entry(id.clone()).or_insert_with(|| ProgressJob {
            events: Vec::new(),
            finished_at: None,
            last_activity: Instant::now(),
        });
        ProgressHandle {
            id,
            registry: self.clone(),
        }
    }

    /// Append `event`. The first terminal event stamps `finished_at`.
    async fn emit(&self, id: &str, event: ProgressEvent) {
        let mut jobs = self.jobs.lock().await;
        if let Some(job) = jobs.get_mut(id) {
            job.last_activity = Instant::now();
            let terminal = event.terminal;
            job.events.push(event);
            if terminal && job.finished_at.is_none() {
                job.finished_at = Some(Instant::now());
            }
        }
    }

    /// Events past `cursor`. `None` once the job is swept or was never
    /// registered, so the frontend stops polling.
    pub async fn poll(&self, id: &str, cursor: usize) -> Option<ProgressPoll> {
        let jobs = self.jobs.lock().await;
        let job = jobs.get(id)?;
        let events = job.events.iter().skip(cursor).cloned().collect::<Vec<_>>();
        let next_cursor = job.events.len();
        let terminal = job.finished_at.is_some();
        Some(ProgressPoll {
            events,
            next_cursor,
            terminal,
        })
    }

    /// Drop jobs whose terminal event landed more than `grace` ago, and
    /// unfinished ones with no event for [`MAX_UNFINISHED`].
    pub async fn sweep(&self, grace: Duration) {
        let now = Instant::now();
        let mut jobs = self.jobs.lock().await;
        jobs.retain(|_, job| match job.finished_at {
            Some(t) => now.duration_since(t) < grace,
            None => now.duration_since(job.last_activity) < MAX_UNFINISHED,
        });
    }
}

/// Per-job emit handle, bound into [`EMITTER`] by [`scope`].
#[derive(Clone)]
pub struct ProgressHandle {
    pub id: JobId,
    pub registry: ProgressRegistry,
}

impl ProgressHandle {
    /// Emit directly, for code outside the [`scope`] (the handler before it
    /// spawns the work).
    pub async fn emit(
        &self,
        stage: &str,
        kind: &str,
        title: impl Into<String>,
        body: Option<String>,
        terminal: bool,
    ) {
        let event = ProgressEvent {
            stage: stage.to_string(),
            kind: kind.to_string(),
            title: title.into(),
            body,
            terminal,
        };
        self.registry.emit(&self.id, event).await;
    }
}

tokio::task_local! {
    /// Set by [`scope`]. Unset outside one, where [`emit`] is a no-op.
    pub static EMITTER: ProgressHandle;
}

/// Run `fut` with `handle` as the task's emitter. Spawned subtasks don't
/// inherit task-locals, which is wanted: detached post-grab work (sibling
/// auto-expand) must not fight the toast for its final state.
pub async fn scope<F: std::future::Future>(handle: ProgressHandle, fut: F) -> F::Output {
    EMITTER.scope(handle, fut).await
}

/// Run `fut` inside a [`scope`] when `handle` is `Some`, otherwise just
/// await it. Progress is opt-in through a frontend-supplied id.
pub async fn run_with_progress<F: std::future::Future>(
    handle: Option<ProgressHandle>,
    fut: F,
) -> F::Output {
    match handle {
        Some(h) => scope(h, fut).await,
        None => fut.await,
    }
}

/// Trim a client-supplied progress id. `None` when empty or longer than
/// [`PROGRESS_ID_MAX_LEN`].
pub fn sanitize_progress_id(id: Option<&str>) -> Option<String> {
    let id = id?.trim();
    if id.is_empty() || id.len() > PROGRESS_ID_MAX_LEN {
        return None;
    }
    Some(id.to_string())
}

/// Emit in the current task's [`scope`]. A no-op when none is bound, so
/// background sweeps can call it too.
pub async fn emit(
    stage: &str,
    kind: &str,
    title: impl Into<String>,
    body: Option<String>,
    terminal: bool,
) {
    let event = ProgressEvent {
        stage: stage.to_string(),
        kind: kind.to_string(),
        title: title.into(),
        body,
        terminal,
    };
    if let Ok(handle) = EMITTER.try_with(|h| h.clone()) {
        handle.registry.emit(&handle.id, event).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn poll_returns_buffered_events_past_cursor() {
        let registry = ProgressRegistry::new();
        let handle = registry.register("job-1".into()).await;
        scope(handle, async {
            emit("search", "info", "Searching", None, false).await;
            emit("done", "success", "Done", None, true).await;
        })
        .await;

        let first = registry.poll("job-1", 0).await.unwrap();
        assert_eq!(first.events.len(), 2);
        assert_eq!(first.next_cursor, 2);
        assert!(first.terminal);

        // Past the cursor: nothing new, still terminal.
        let second = registry.poll("job-1", first.next_cursor).await.unwrap();
        assert!(second.events.is_empty());
        assert!(second.terminal);
    }

    #[tokio::test]
    async fn emit_outside_scope_is_a_no_op() {
        emit("search", "info", "no scope", None, false).await;
        let registry = ProgressRegistry::new();
        assert!(registry.poll("ghost", 0).await.is_none());
    }

    #[tokio::test]
    async fn sweep_drops_finished_jobs_past_grace() {
        let registry = ProgressRegistry::new();
        let handle = registry.register("job-2".into()).await;
        scope(handle, async {
            emit("done", "success", "Done", None, true).await;
        })
        .await;
        registry.sweep(Duration::from_secs(0)).await;
        assert!(registry.poll("job-2", 0).await.is_none());
    }

    #[tokio::test]
    async fn sweep_drops_unfinished_jobs_with_no_event_for_max_unfinished() {
        let registry = ProgressRegistry::new();
        registry.register("orphan".into()).await;
        registry.register("fresh".into()).await;
        let running = registry.register("running".into()).await;
        {
            let mut jobs = registry.jobs.lock().await;
            for id in ["orphan", "running"] {
                jobs.get_mut(id).unwrap().last_activity =
                    Instant::now() - MAX_UNFINISHED - Duration::from_secs(60);
            }
        }
        // A job registered long ago that still emits is not an orphan.
        running.emit("search", "info", "step", None, false).await;
        registry.sweep(Duration::from_secs(60)).await;
        assert!(registry.poll("orphan", 0).await.is_none());
        assert!(registry.poll("fresh", 0).await.is_some());
        assert!(registry.poll("running", 0).await.is_some());
    }

    #[tokio::test]
    async fn re_register_is_idempotent() {
        let registry = ProgressRegistry::new();
        let h1 = registry.register("job-3".into()).await;
        scope(h1.clone(), async {
            emit("search", "info", "first", None, false).await;
        })
        .await;
        let _h2 = registry.register("job-3".into()).await;
        let poll = registry.poll("job-3", 0).await.unwrap();
        assert_eq!(poll.events.len(), 1);
    }
}
