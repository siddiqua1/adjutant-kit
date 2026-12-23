//! Turns a burst of changes into one action.

use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{TaskGroup, attempt};

/// Runs an action once a burst of changes is over, such as saving a file.
///
/// The action runs when there was no change for `settle`, or `max_delay` after the first change
/// if they keep coming. If it fails, it is tried again after about `max_delay`. Changes that are
/// still waiting when the [`TaskGroup`] stops are handled before the shutdown ends.
///
/// Clones share the same action.
#[derive(Debug, Clone)]
pub struct Debouncer {
    /// Number of changes so far.
    changes: watch::Sender<u64>,
    /// Number of changes covered by the last successful action.
    done: watch::Receiver<u64>,
    hurry: Arc<Notify>,
}

impl Debouncer {
    /// Starts a debouncer in `group`. `name` appears in logs.
    ///
    /// # Panics
    ///
    /// Panics outside of a Tokio runtime.
    #[must_use]
    pub fn new<Action, Running, Error>(
        group: &TaskGroup,
        name: &str,
        settle: Duration,
        max_delay: Duration,
        action: Action,
    ) -> Self
    where
        Action: FnMut() -> Running + Send + 'static,
        Running: Future<Output = Result<(), Error>> + Send + 'static,
        Error: Display + 'static,
    {
        let (changes, seen) = watch::channel(0);
        let (done_sender, done) = watch::channel(0);
        let hurry = Arc::new(Notify::new());
        let worker = Worker {
            name: name.to_owned(),
            settle,
            max_delay,
            changes: seen,
            done: done_sender,
            hurry: Arc::clone(&hurry),
            stop: group.token(),
        };
        group.spawn(name, worker.run(action));
        Self {
            changes,
            done,
            hurry,
        }
    }

    /// Notes a change. Returns at once.
    pub fn changed(&self) {
        self.changes.send_modify(|count| *count += 1);
    }

    /// Runs the action now if a change is waiting, and returns once it has succeeded.
    ///
    /// Also returns when the task group stops.
    pub async fn flush(&self) {
        let target = *self.changes.borrow();
        let mut done = self.done.clone();
        if *done.borrow_and_update() < target {
            self.hurry.notify_one();
            let _ = done.wait_for(|done| *done >= target).await;
        }
    }
}

struct Worker {
    name: String,
    settle: Duration,
    max_delay: Duration,
    changes: watch::Receiver<u64>,
    done: watch::Sender<u64>,
    hurry: Arc<Notify>,
    stop: CancellationToken,
}

impl Worker {
    async fn run<Action, Running, Error>(mut self, mut action: Action)
    where
        Action: FnMut() -> Running,
        Running: Future<Output = Result<(), Error>>,
        Error: Display,
    {
        while self.wait_for_change().await {
            self.wait_until_settled().await;

            let stopping = self.stop.is_cancelled();
            let covered = *self.changes.borrow_and_update();
            if covered > *self.done.borrow() {
                match attempt(&mut action).await {
                    Ok(()) => {
                        self.done.send_replace(covered);
                    }
                    Err(error) if stopping => {
                        tracing::error!(task = %self.name, %error, "last changes were lost");
                    }
                    Err(error) => {
                        tracing::warn!(task = %self.name, %error, "action failed, trying again");
                        self.wait_after_failure().await;
                    }
                }
            }
            if stopping {
                return;
            }
        }
    }

    /// Returns when something is waiting or the group stops, or `false` when every handle is
    /// gone and nothing can come any more.
    async fn wait_for_change(&mut self) -> bool {
        let done = *self.done.borrow();
        let changed = async { self.changes.wait_for(|count| *count > done).await.is_ok() };
        tokio::select! {
            () = self.stop.cancelled() => true,
            is_waiting = changed => is_waiting,
        }
    }

    async fn wait_until_settled(&mut self) {
        let latest = Instant::now() + self.max_delay;
        loop {
            let settled = (Instant::now() + self.settle).min(latest);
            tokio::select! {
                () = self.stop.cancelled() => return,
                () = self.hurry.notified() => return,
                () = tokio::time::sleep_until(settled) => return,
                Ok(()) = self.changes.changed() => {}
            }
        }
    }

    async fn wait_after_failure(&self) {
        let delay = self.max_delay.max(Duration::from_secs(1));
        tokio::select! {
            () = self.stop.cancelled() => {}
            () = self.hurry.notified() => {}
            () = tokio::time::sleep(delay) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::{NOTHING, lock};

    const SETTLE: Duration = Duration::from_secs(2);
    const MAX_DELAY: Duration = Duration::from_secs(15);
    const GRACE: Duration = Duration::from_secs(5);

    type Saves = Arc<Mutex<Vec<u64>>>;

    /// Records at which second each save happens. The first `failures` saves fail.
    fn saver(group: &TaskGroup, failures: usize) -> (Debouncer, Saves) {
        let saves = Saves::default();
        let (started, record) = (Instant::now(), Arc::clone(&saves));
        let debouncer = Debouncer::new(group, "saver", SETTLE, MAX_DELAY, move || {
            let mut saves = lock(&record);
            saves.push(started.elapsed().as_secs());
            let result = if saves.len() <= failures {
                Err("disk full")
            } else {
                Ok(())
            };
            std::future::ready(result)
        });
        (debouncer, saves)
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_leads_to_one_save_after_it_settles() {
        let group = TaskGroup::new();
        let (debouncer, saves) = saver(&group, 0);
        for _ in 0..5 {
            debouncer.changed();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
        // The last change came at second 4.
        assert_eq!(*lock(&saves), [6]);
        group.shutdown(GRACE).await;
        assert_eq!(*lock(&saves), [6], "nothing was waiting");
    }

    #[tokio::test(start_paused = true)]
    async fn endless_changes_are_saved_regularly() {
        let group = TaskGroup::new();
        let (debouncer, saves) = saver(&group, 0);
        for _ in 0..40 {
            debouncer.changed();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let seconds = lock(&saves).clone();
        assert_eq!(seconds.len(), 2, "{seconds:?}");
        assert!(
            seconds[0] == 15 && (30..=32).contains(&seconds[1]),
            "{seconds:?}"
        );
        group.shutdown(GRACE).await;
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_changes_are_saved_before_the_shutdown_ends() {
        let group = TaskGroup::new();
        let (debouncer, saves) = saver(&group, 0);
        debouncer.changed();
        assert_eq!(group.shutdown(GRACE).await, NOTHING);
        assert_eq!(*lock(&saves), [0]);
        // After the shutdown these do nothing, and above all do not hang.
        debouncer.changed();
        debouncer.flush().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_save_is_tried_again() {
        let group = TaskGroup::new();
        let (debouncer, saves) = saver(&group, 2);
        debouncer.changed();
        tokio::time::sleep(Duration::from_secs(120)).await;
        let seconds = lock(&saves).clone();
        assert_eq!(seconds.len(), 3, "{seconds:?}");
        assert!(seconds[1] >= seconds[0] + 15 && seconds[2] >= seconds[1] + 15);
        group.shutdown(GRACE).await;
        assert_eq!(lock(&saves).len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn flushing_saves_at_once_and_waits() {
        let group = TaskGroup::new();
        let (debouncer, saves) = saver(&group, 0);
        debouncer.flush().await;
        assert_eq!(*lock(&saves), [0_u64; 0], "there is nothing to save yet");
        debouncer.changed();
        debouncer.flush().await;
        assert_eq!(*lock(&saves), [0]);
        group.shutdown(GRACE).await;
        assert_eq!(*lock(&saves), [0]);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_every_handle_does_not_lose_the_last_change() {
        let group = TaskGroup::new();
        let (debouncer, saves) = saver(&group, 0);
        debouncer.changed();
        drop(debouncer);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(lock(&saves).len(), 1);
        assert_eq!(group.shutdown(GRACE).await, NOTHING);
    }
}
