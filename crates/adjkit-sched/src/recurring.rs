//! Tasks that run again and again.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adjkit_core::BackoffPolicy;
use adjkit_core::time::now_epoch_millis;
use serde::Serialize;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{TaskGroup, attempt, lock};

/// When a recurring task runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    every: Option<Duration>,
    first_after: Duration,
    retry: Option<BackoffPolicy>,
}

impl Schedule {
    /// Runs right away and then every `interval`, counted from one start to the next.
    ///
    /// A run that takes longer than the interval delays the next one. Runs never overlap and
    /// missed runs are not made up for.
    #[must_use]
    pub fn every(interval: Duration) -> Self {
        Self {
            every: Some(interval.max(BackoffPolicy::MIN_DELAY)),
            first_after: Duration::ZERO,
            retry: None,
        }
    }

    /// Runs only when [`Scheduler::trigger`] is called.
    #[must_use]
    pub const fn on_trigger() -> Self {
        Self {
            every: None,
            first_after: Duration::ZERO,
            retry: None,
        }
    }

    /// Waits before the first run, for example to keep the start of the application fast.
    #[must_use]
    pub const fn first_after(mut self, delay: Duration) -> Self {
        self.first_after = delay;
        self
    }

    /// Tries again after a failure with these delays, instead of waiting for the next interval.
    #[must_use]
    pub fn retry(mut self, policy: BackoffPolicy) -> Self {
        self.retry = Some(policy);
        self
    }
}

/// A recurring task could not be added.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    /// Another task already uses this name.
    #[error("a task named `{0}` is already scheduled")]
    DuplicateName(String),
}

/// What a recurring task is doing, for status pages and diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TaskStatus {
    /// Name given to [`Scheduler::add`].
    pub name: String,
    /// Whether the task is running right now.
    pub running: bool,
    /// How many runs have ended.
    pub runs: u64,
    /// How many of the latest runs failed; zero after a success.
    pub failures_in_a_row: u32,
    /// Why the latest run failed, or `None` if it succeeded.
    pub last_error: Option<String>,
    /// When the latest run ended.
    pub last_ended_epoch_ms: Option<u64>,
    /// How long the latest run took.
    pub last_duration_ms: Option<u64>,
    /// When the next run is due, unless the task only runs on request.
    pub next_run_epoch_ms: Option<u64>,
}

/// Belongs to one recurring task. Dropping it does not affect the task.
#[derive(Debug, Clone)]
pub struct TaskHandle {
    task: Arc<Recurring>,
}

impl TaskHandle {
    /// Runs the task now. If it is running, it runs once more afterwards.
    ///
    /// Several calls in a row lead to a single run.
    pub fn trigger(&self) {
        self.task.wake.notify_one();
    }

    /// Returns what the task is doing.
    #[must_use]
    pub fn status(&self) -> TaskStatus {
        lock(&self.task.status).clone()
    }
}

/// Runs recurring tasks inside a [`TaskGroup`]. Clones share the same tasks.
#[derive(Debug, Clone)]
pub struct Scheduler {
    group: TaskGroup,
    tasks: Arc<Mutex<BTreeMap<String, TaskHandle>>>,
    changed: watch::Sender<()>,
}

#[derive(Debug)]
struct Recurring {
    stop: CancellationToken,
    wake: Notify,
    status: Mutex<TaskStatus>,
    changed: watch::Sender<()>,
}

impl Scheduler {
    /// Creates a scheduler whose tasks stop together with `group`.
    #[must_use]
    pub fn new(group: &TaskGroup) -> Self {
        Self {
            group: group.clone(),
            tasks: Arc::default(),
            changed: watch::Sender::default(),
        }
    }

    /// Adds a task and starts its schedule.
    ///
    /// `run` receives a token that is cancelled when the task should stop. A run is never cut
    /// off in the middle, so long ones should watch the token. A panic counts as a failure and
    /// the schedule goes on.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduleError::DuplicateName`] if the name is taken.
    ///
    /// # Panics
    ///
    /// Panics outside of a Tokio runtime.
    pub fn add<Run, Running, Error>(
        &self,
        name: &str,
        schedule: Schedule,
        run: Run,
    ) -> Result<TaskHandle, ScheduleError>
    where
        Run: FnMut(CancellationToken) -> Running + Send + 'static,
        Running: Future<Output = Result<(), Error>> + Send + 'static,
        Error: Display + 'static,
    {
        let task = {
            let mut tasks = lock(&self.tasks);
            if tasks.contains_key(name) {
                return Err(ScheduleError::DuplicateName(name.to_owned()));
            }
            let task = Arc::new(Recurring {
                stop: self.group.token().child_token(),
                wake: Notify::new(),
                status: Mutex::new(TaskStatus {
                    name: name.to_owned(),
                    ..TaskStatus::default()
                }),
                changed: self.changed.clone(),
            });
            let handle = TaskHandle { task };
            tasks.insert(name.to_owned(), handle.clone());
            handle
        };
        let running = Arc::clone(&task.task);
        self.group.spawn(name, async move {
            running.run_schedule(schedule, run).await;
        });
        Ok(task)
    }

    /// Runs a task now, like [`TaskHandle::trigger`]. Returns `false` for unknown names.
    #[expect(
        clippy::must_use_candidate,
        reason = "often called just for the effect"
    )]
    pub fn trigger(&self, name: &str) -> bool {
        let tasks = lock(&self.tasks);
        let task = tasks.get(name);
        if let Some(task) = task {
            task.trigger();
        }
        task.is_some()
    }

    /// Stops a task and frees its name. Returns `false` for unknown names.
    #[expect(
        clippy::must_use_candidate,
        reason = "often called just for the effect"
    )]
    pub fn remove(&self, name: &str) -> bool {
        let task = lock(&self.tasks).remove(name);
        if let Some(task) = &task {
            task.task.stop.cancel();
            self.changed.send_replace(());
        }
        task.is_some()
    }

    /// Returns the status of every task, sorted by name.
    #[must_use]
    pub fn status(&self) -> Vec<TaskStatus> {
        lock(&self.tasks).values().map(TaskHandle::status).collect()
    }

    /// Returns a receiver that is notified whenever [`Self::status`] changes.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }
}

impl Recurring {
    async fn run_schedule<Run, Running, Error>(&self, schedule: Schedule, mut run: Run)
    where
        Run: FnMut(CancellationToken) -> Running,
        Running: Future<Output = Result<(), Error>>,
        Error: Display,
    {
        let mut retry = schedule.retry.map(BackoffPolicy::start);
        let mut next = schedule
            .every
            .map(|_| Instant::now() + schedule.first_after);
        loop {
            self.note_waiting(next);
            tokio::select! {
                biased;
                () = self.stop.cancelled() => break,
                () = self.wake.notified() => {}
                () = sleep_until(next) => {}
            }

            let started = Instant::now();
            self.note_started();
            let result = attempt(|| run(self.stop.clone())).await;
            let failed = result.is_err();
            self.note_ended(started, result.err());

            next = match &mut retry {
                Some(backoff) if failed => Some(Instant::now() + backoff.next_delay()),
                retry => {
                    if let Some(backoff) = retry {
                        backoff.reset();
                    }
                    let after = schedule.every;
                    after.map(|interval| (started + interval).max(Instant::now()))
                }
            };
        }
        self.note_waiting(None);
    }

    fn note_waiting(&self, next: Option<Instant>) {
        lock(&self.status).next_run_epoch_ms = next.map(|next| {
            now_epoch_millis()
                .saturating_add(millis(next.saturating_duration_since(Instant::now())))
        });
        self.changed.send_replace(());
    }

    fn note_started(&self) {
        let mut status = lock(&self.status);
        status.running = true;
        status.next_run_epoch_ms = None;
        drop(status);
        self.changed.send_replace(());
    }

    /// The caller calls [`Self::note_waiting`] next, which tells everybody about both.
    fn note_ended(&self, started: Instant, error: Option<String>) {
        let mut status = lock(&self.status);
        let task = &status.name;
        // A server that is down for a day should not fill the log.
        match (&error, status.failures_in_a_row) {
            (Some(error), 0) => tracing::warn!(%task, %error, "recurring task failed"),
            (Some(error), _) => tracing::debug!(%task, %error, "recurring task failed again"),
            (None, 0) => {}
            (None, failures) => tracing::info!(%task, failures, "recurring task works again"),
        }
        status.running = false;
        status.runs += 1;
        status.failures_in_a_row = match error {
            Some(_) => status.failures_in_a_row.saturating_add(1),
            None => 0,
        };
        status.last_error = error;
        status.last_ended_epoch_ms = Some(now_epoch_millis());
        status.last_duration_ms = Some(millis(started.elapsed()));
    }
}

async fn sleep_until(next: Option<Instant>) {
    match next {
        Some(next) => tokio::time::sleep_until(next).await,
        None => std::future::pending().await,
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::NOTHING;

    const MINUTE: Duration = Duration::from_secs(60);
    const GRACE: Duration = Duration::from_secs(5);

    /// Records at which second each run starts.
    #[derive(Clone)]
    struct Runs(Arc<Mutex<Vec<u64>>>, Instant);

    impl Runs {
        fn new() -> Self {
            Self(Arc::default(), Instant::now())
        }

        fn note(&self) -> usize {
            let mut starts = lock(&self.0);
            starts.push(self.1.elapsed().as_secs());
            starts.len()
        }

        fn starts(&self) -> Vec<u64> {
            lock(&self.0).clone()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn runs_at_fixed_intervals_and_never_overlaps() {
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        let runs = Runs::new();
        let seen = runs.clone();
        scheduler
            .add("poll", Schedule::every(MINUTE), move |_| {
                // The second run takes longer than the interval.
                let takes = if seen.note() == 2 { 150 } else { 10 };
                async move {
                    tokio::time::sleep(Duration::from_secs(takes)).await;
                    Ok::<_, String>(())
                }
            })
            .expect("add");
        tokio::time::sleep(Duration::from_secs(280)).await;
        assert_eq!(runs.starts(), [0, 60, 210, 270]);
        tasks.shutdown(GRACE).await;
    }

    #[tokio::test(start_paused = true)]
    async fn failures_are_retried_with_backoff_until_one_succeeds() {
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        let runs = Runs::new();
        let seen = runs.clone();
        let schedule = Schedule::every(MINUTE * 60)
            .first_after(Duration::from_secs(5))
            .retry(BackoffPolicy::schedule([10, 20].map(Duration::from_secs)));
        scheduler
            .add("upload", schedule, move |_| {
                let run = seen.note();
                async move {
                    assert!(run != 2, "expected by this test");
                    if run < 4 { Err("offline") } else { Ok(()) }
                }
            })
            .expect("add");

        tokio::time::sleep(Duration::from_secs(20)).await;
        let status = &scheduler.status()[0];
        assert_eq!((status.runs, status.failures_in_a_row), (2, 2));
        assert_eq!(status.last_error.as_deref(), Some("it crashed"));

        tokio::time::sleep(MINUTE).await;
        assert_eq!(runs.starts(), [5, 15, 35, 55]);
        let status = &scheduler.status()[0];
        assert_eq!((status.failures_in_a_row, &status.last_error), (0, &None));

        tokio::time::sleep(MINUTE * 60).await;
        assert_eq!(runs.starts().last(), Some(&(55 + 3_600)));
        tasks.shutdown(GRACE).await;
    }

    #[tokio::test(start_paused = true)]
    async fn triggers_run_at_once_and_are_merged() {
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        let runs = Runs::new();
        let seen = runs.clone();
        scheduler
            .add("flush", Schedule::on_trigger(), move |_| {
                seen.note();
                async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok::<_, String>(())
                }
            })
            .expect("add");
        tokio::time::sleep(MINUTE).await;
        assert_eq!(runs.starts(), [0_u64; 0]);
        assert_eq!(scheduler.status()[0].next_run_epoch_ms, None);

        assert!(scheduler.trigger("flush"));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(scheduler.status()[0].running);
        // All of these ask for work that the current run may have missed.
        for _ in 0..3 {
            scheduler.trigger("flush");
        }
        tokio::time::sleep(MINUTE).await;
        assert_eq!(runs.starts(), [60, 70]);
        assert!(!scheduler.trigger("unknown"));
        tasks.shutdown(GRACE).await;
    }

    #[tokio::test(start_paused = true)]
    async fn status_pages_hear_about_every_change() {
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        let mut changes = scheduler.subscribe();
        let schedule = Schedule::every(MINUTE).first_after(MINUTE);
        let task = scheduler
            .add("poll", schedule, |_| async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Err("offline")
            })
            .expect("add");
        let mut seen = Vec::new();
        for _ in 0..3 {
            changes.changed().await.expect("the scheduler exists");
            let status = task.status();
            let is_planned = status.next_run_epoch_ms.is_some();
            seen.push((status.running, is_planned, status.last_error.is_some()));
        }
        assert_eq!(
            seen,
            [
                (false, true, false),
                (true, false, false),
                (false, true, true)
            ]
        );
        assert!(scheduler.remove("poll"));
        assert!(changes.has_changed().expect("the scheduler exists"));
        tasks.shutdown(GRACE).await;
    }

    #[tokio::test(start_paused = true)]
    async fn removing_a_task_frees_its_name() {
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        let count = Arc::new(AtomicU32::new(0));
        let add = || {
            let count = Arc::clone(&count);
            scheduler.add("poll", Schedule::every(MINUTE), move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok::<_, String>(()))
            })
        };
        add().expect("add");
        assert!(matches!(add(), Err(ScheduleError::DuplicateName(name)) if name == "poll"));

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(scheduler.remove("poll") && !scheduler.remove("poll"));
        tokio::time::sleep(MINUTE * 5).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(tasks.running(), NOTHING);

        add().expect("the name is free again");
        tasks.shutdown(GRACE).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_task_is_told_to_stop_and_may_finish() {
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        scheduler
            .add("sync", Schedule::every(MINUTE), |stop| async move {
                stop.cancelled().await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok::<_, String>(())
            })
            .expect("add");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(tasks.shutdown(GRACE).await, NOTHING);
        let status = &scheduler.status()[0];
        assert_eq!((status.runs, status.running), (1, false));
    }
}
