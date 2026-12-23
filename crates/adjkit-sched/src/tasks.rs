//! Background tasks with an owner.

use std::collections::BTreeMap;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt as _;
use tokio::task::AbortHandle;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::lock;

/// How long aborted tasks get to disappear. Only code that never awaits needs longer.
const ABORT_GRACE: Duration = Duration::from_millis(500);

/// Owns background tasks and stops them together.
///
/// Clones share the same tasks. When the last clone is dropped, the tasks are asked to stop but
/// nobody waits for them; call [`Self::shutdown`] to end cleanly.
///
/// A task that panics is logged with its name and does not affect the others.
#[derive(Clone)]
pub struct TaskGroup {
    shared: Arc<Shared>,
    _stop_on_drop: Arc<DropGuard>,
}

struct Shared {
    token: CancellationToken,
    tracker: TaskTracker,
    running: Mutex<Running>,
}

#[derive(Default)]
struct Running {
    next_id: u64,
    tasks: BTreeMap<u64, Task>,
}

struct Task {
    name: Arc<str>,
    abort: Option<AbortHandle>,
}

impl TaskGroup {
    /// Creates an empty group.
    #[must_use]
    pub fn new() -> Self {
        Self::with_token(CancellationToken::new())
    }

    /// Creates a group that also stops when `parent` is cancelled.
    #[must_use]
    pub fn child_of(parent: &CancellationToken) -> Self {
        Self::with_token(parent.child_token())
    }

    fn with_token(token: CancellationToken) -> Self {
        Self {
            _stop_on_drop: Arc::new(token.clone().drop_guard()),
            shared: Arc::new(Shared {
                token,
                tracker: TaskTracker::new(),
                running: Mutex::default(),
            }),
        }
    }

    /// Returns the token that is cancelled when the group stops.
    ///
    /// Tasks should finish soon after that. To drop a future that has nothing to clean up, wrap
    /// it in [`CancellationToken::run_until_cancelled`].
    #[must_use]
    pub fn token(&self) -> CancellationToken {
        self.shared.token.clone()
    }

    /// Runs `task` in the background. `name` appears in logs.
    ///
    /// Does nothing once [`Self::shutdown`] was called.
    ///
    /// # Panics
    ///
    /// Panics outside of a Tokio runtime.
    pub fn spawn(
        &self,
        name: impl Into<Arc<str>>,
        task: impl Future<Output = ()> + Send + 'static,
    ) {
        let name = name.into();
        if self.shared.tracker.is_closed() {
            tracing::debug!(task = %name, "task not started because the application is stopping");
            return;
        }
        // The lock must not be held while spawning: a runtime that is shutting down drops the
        // task right away, and dropping `entry` takes the lock.
        let id = {
            let mut running = lock(&self.shared.running);
            let id = running.next_id;
            running.next_id += 1;
            running.tasks.insert(
                id,
                Task {
                    name: Arc::clone(&name),
                    abort: None,
                },
            );
            id
        };
        let entry = Entry {
            shared: Arc::clone(&self.shared),
            id,
        };
        let handle = self.shared.tracker.spawn(async move {
            let _entry = entry;
            if AssertUnwindSafe(task).catch_unwind().await.is_err() {
                tracing::error!(task = %name, "background task crashed");
            }
        });
        if let Some(task) = lock(&self.shared.running).tasks.get_mut(&id) {
            task.abort = Some(handle.abort_handle());
        }
    }

    /// Returns the names of the tasks that are running, oldest first.
    #[must_use]
    pub fn running(&self) -> Vec<String> {
        lock(&self.shared.running)
            .tasks
            .values()
            .map(|task| task.name.to_string())
            .collect()
    }

    /// Asks all tasks to stop and waits for them.
    ///
    /// Tasks that are still running after `grace` are aborted. Returns their names; an empty
    /// list means that everything ended on its own.
    pub async fn shutdown(&self, grace: Duration) -> Vec<String> {
        let shared = &self.shared;
        shared.tracker.close();
        shared.token.cancel();
        if tokio::time::timeout(grace, shared.tracker.wait())
            .await
            .is_ok()
        {
            return Vec::new();
        }

        let stuck: Vec<String> = lock(&shared.running)
            .tasks
            .values()
            .map(|task| {
                if let Some(abort) = &task.abort {
                    abort.abort();
                }
                task.name.to_string()
            })
            .collect();
        if !stuck.is_empty() {
            tracing::warn!(tasks = ?stuck, "background tasks did not stop in time");
        }
        let _ = tokio::time::timeout(ABORT_GRACE, shared.tracker.wait()).await;
        stuck
    }
}

impl Default for TaskGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for TaskGroup {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TaskGroup")
            .field("running", &self.running())
            .field("stopping", &self.shared.token.is_cancelled())
            .finish_non_exhaustive()
    }
}

/// Removes a task from the list however it ends.
struct Entry {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Entry {
    fn drop(&mut self) {
        lock(&self.shared.running).tasks.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::NOTHING;

    const GRACE: Duration = Duration::from_secs(5);

    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_tasks_to_clean_up() {
        let tasks = TaskGroup::new();
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let (token, flag) = (tasks.token(), Arc::clone(&cleaned_up));
        tasks.spawn("worker", async move {
            token.cancelled().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            flag.store(true, Ordering::SeqCst);
        });
        assert_eq!(tasks.running(), ["worker"]);

        assert_eq!(tasks.shutdown(GRACE).await, NOTHING);
        assert!(cleaned_up.load(Ordering::SeqCst));
        assert_eq!(tasks.running(), NOTHING);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_names_and_aborts_tasks_that_ignore_it() {
        let tasks = TaskGroup::new();
        tasks.spawn("stubborn", std::future::pending());
        assert_eq!(tasks.shutdown(GRACE).await, ["stubborn"]);
        assert_eq!(tasks.running(), NOTHING);

        tasks.spawn("late", std::future::pending());
        assert_eq!(tasks.running(), NOTHING, "nothing starts after shutdown");
    }

    #[tokio::test(start_paused = true)]
    async fn a_crash_does_not_affect_other_tasks() {
        let tasks = TaskGroup::new();
        tasks.spawn("broken", async { panic!("expected by this test") });
        let token = tasks.token();
        tasks.spawn("healthy", async move { token.cancelled().await });
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(tasks.running(), ["healthy"]);
        assert_eq!(tasks.shutdown(GRACE).await, NOTHING);
    }

    #[tokio::test(start_paused = true)]
    async fn tasks_stop_with_their_parent_or_when_the_group_is_dropped() {
        let parent = CancellationToken::new();
        let tasks = TaskGroup::child_of(&parent);
        let sibling = TaskGroup::child_of(&parent);
        let (token, sibling_token) = (tasks.token(), sibling.token());

        let clone = tasks.clone();
        drop(tasks);
        assert!(!token.is_cancelled(), "a clone still owns the tasks");
        drop(clone);
        assert!(token.is_cancelled());
        assert!(!sibling_token.is_cancelled() && !parent.is_cancelled());

        parent.cancel();
        assert!(sibling_token.is_cancelled());
    }
}
