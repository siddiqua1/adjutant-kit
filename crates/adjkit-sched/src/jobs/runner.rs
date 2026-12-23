//! Decides which job runs and keeps track of all of them.

use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adjkit_core::time::{now_epoch_millis, now_epoch_secs};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{broadcast, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use super::context::Signals;
use super::{
    Job, JobContext, JobError, JobId, JobInfo, JobOutcome, JobState, Lane, LaneConfig, SubmitError,
    WhenBusy,
};
use crate::{TaskGroup, lock};

/// How often progress is published.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// How many updates a slow subscriber may fall behind before it misses some.
const UPDATE_CAPACITY: usize = 256;
const DEFAULT_HISTORY: usize = 20;

/// Runs jobs in lanes and tells everyone about their progress.
///
/// A [`Lane`] decides how many of its jobs run at once and what happens when it is busy. All
/// jobs of a runner share one list and one stream of updates, so a UI needs a single view for
/// everything. Clones share the same jobs.
///
/// ```
/// use std::time::Duration;
/// use adjkit_sched::{Job, JobProgress, JobRunner, LaneConfig, TaskGroup, WhenBusy};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let tasks = TaskGroup::new();
/// let jobs = JobRunner::new(&tasks);
/// let search = jobs.lane("search", LaneConfig::single(WhenBusy::Reject));
///
/// let job = Job::new("Find the best option").time_limit(Duration::from_secs(30));
/// let handle = search.submit_blocking(job, |context| {
///     let mut best = 0;
///     for step in 0..1_000_u64 {
///         if context.should_stop() {
///             break;
///         }
///         best = best.max(step * 7 % 1_000);
///         context.report_with(|| {
///             JobProgress::new("search", "Comparing options", format!("{step} of 1000 checked"))
///                 .with_count(step, 1_000)
///         });
///     }
///     Ok(best)
/// })?;
///
/// assert_eq!(handle.outcome().await.into_result(), Some(999));
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct JobRunner {
    group: TaskGroup,
    shared: Arc<Shared>,
}

/// Running jobs hold this. It has no [`TaskGroup`], because that would keep the group alive.
pub(super) struct Shared {
    stopping: CancellationToken,
    updates: broadcast::Sender<JobInfo>,
    history: usize,
    /// Makes ids differ from those of an earlier start of the application.
    run: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    next_number: u64,
    lanes: BTreeMap<Arc<str>, LaneState>,
    /// In the order of submission.
    jobs: BTreeMap<u64, Entry>,
}

#[derive(Default)]
struct LaneState {
    running: Vec<u64>,
    waiting: VecDeque<(u64, oneshot::Sender<()>)>,
}

struct Entry {
    info: JobInfo,
    key: Option<String>,
    signals: Arc<Signals>,
    result: Option<Arc<Value>>,
}

impl JobRunner {
    /// Creates a runner that remembers the last 20 jobs that ended.
    ///
    /// When `group` stops, all jobs are cancelled and new ones are refused.
    #[must_use]
    pub fn new(group: &TaskGroup) -> Self {
        Self::with_history(group, DEFAULT_HISTORY)
    }

    /// Creates a runner that remembers the last `history` jobs that ended, with their results.
    #[must_use]
    pub fn with_history(group: &TaskGroup, history: usize) -> Self {
        Self {
            group: group.clone(),
            shared: Arc::new(Shared {
                stopping: group.token(),
                updates: broadcast::channel(UPDATE_CAPACITY).0,
                history,
                run: now_epoch_secs(),
                state: Mutex::default(),
            }),
        }
    }

    /// Creates the lane `name`. Lanes with the same name count their jobs together.
    #[must_use]
    pub fn lane(&self, name: impl Into<Arc<str>>, config: LaneConfig) -> Lane {
        Lane {
            group: self.group.clone(),
            shared: Arc::clone(&self.shared),
            name: name.into(),
            config,
        }
    }

    /// Returns all current jobs and the latest ones that ended, oldest first.
    #[must_use]
    pub fn jobs(&self) -> Vec<JobInfo> {
        lock(&self.shared.state)
            .jobs
            .values()
            .map(|entry| entry.info.clone())
            .collect()
    }

    /// Returns one job, unless it is unknown or ended too long ago.
    #[must_use]
    pub fn job(&self, id: &JobId) -> Option<JobInfo> {
        lock(&self.shared.state)
            .find(id)
            .map(|entry| entry.info.clone())
    }

    /// Returns the result of a job as JSON, if it has one.
    #[must_use]
    pub fn result(&self, id: &JobId) -> Option<Arc<Value>> {
        lock(&self.shared.state).find(id)?.result.clone()
    }

    /// Streams every change of every job.
    ///
    /// A subscriber that falls too far behind gets
    /// [`RecvError::Lagged`](broadcast::error::RecvError::Lagged). It then calls [`Self::jobs`]
    /// to catch up, because each update contains the complete state of its job.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<JobInfo> {
        self.shared.updates.subscribe()
    }

    /// Calls off a job. Returns `false` if it is unknown or already over.
    ///
    /// A waiting job ends at once, a running one as soon as it notices.
    pub fn cancel(&self, id: &JobId) -> bool {
        self.shared.end_early(id, Signals::cancel)
    }

    /// Asks a running job to return its best result so far. Returns `false` if it is unknown or
    /// already over.
    ///
    /// A waiting job has no result yet and is cancelled.
    #[expect(
        clippy::must_use_candidate,
        reason = "often called just for the effect"
    )]
    pub fn stop(&self, id: &JobId) -> bool {
        self.shared
            .end_early(id, |signals| signals.stop.store(true, Ordering::Release))
    }
}

impl State {
    fn find(&self, id: &JobId) -> Option<&Entry> {
        self.jobs.values().find(|entry| entry.info.id == *id)
    }

    fn find_key(&self, lane: &str, key: &str) -> Option<&Entry> {
        self.jobs.values().find(|entry| {
            entry.key.as_deref() == Some(key)
                && entry.info.lane == lane
                && !entry.info.state.is_final()
                && !entry.signals.is_cancelled()
        })
    }
}

impl Shared {
    /// Adds a job to a lane. The receiver gets a message when it is the job's turn.
    pub(super) fn register(
        self: &Arc<Self>,
        lane: &Arc<str>,
        config: LaneConfig,
        job: Job,
    ) -> Result<(Ticket, oneshot::Receiver<()>), SubmitError> {
        if self.stopping.is_cancelled() {
            return Err(SubmitError::ShuttingDown);
        }
        let concurrency = config.concurrency.max(1);

        // One lock covers the check and the registration, so two requests at the same moment
        // cannot both find the lane free.
        let mut state = lock(&self.state);
        let state = &mut *state;
        if let Some(key) = &job.key
            && let Some(existing) = state.find_key(lane, key)
        {
            return Err(SubmitError::Duplicate(Box::new(existing.info.clone())));
        }
        let LaneState { running, waiting } = state.lanes.entry(Arc::clone(lane)).or_default();
        if running.len() >= concurrency {
            match config.when_busy {
                WhenBusy::Reject => {
                    let oldest = running.first().and_then(|number| state.jobs.get(number));
                    return Err(oldest.map_or(SubmitError::QueueFull, |entry| {
                        SubmitError::Busy(Box::new(entry.info.clone()))
                    }));
                }
                WhenBusy::Queue(limit) if waiting.len() >= limit => {
                    return Err(SubmitError::QueueFull);
                }
                WhenBusy::Queue(_) => {}
                WhenBusy::Replace => {
                    let older: Vec<u64> = running
                        .iter()
                        .copied()
                        .chain(waiting.iter().map(|(number, _)| *number))
                        .collect();
                    for number in older {
                        self.end_job(state, number, Signals::cancel);
                    }
                }
            }
        }

        let number = state.next_number;
        state.next_number += 1;
        let id = JobId::new(self.run, number);
        let signals = Arc::new(Signals::new(id.clone(), self.stopping.child_token()));
        let entry = Entry {
            info: JobInfo {
                id,
                lane: lane.to_string(),
                label: job.label,
                plugin_id: job.plugin_id,
                state: JobState::Queued,
                is_stopping: false,
                progress: None,
                error: None,
                has_result: false,
                created_epoch_ms: now_epoch_millis(),
                started_epoch_ms: None,
                ended_epoch_ms: None,
            },
            key: job.key,
            signals: Arc::clone(&signals),
            result: None,
        };
        self.publish(&entry.info);
        state.jobs.insert(number, entry);
        let (sender, turn) = oneshot::channel();
        if let Some(lane) = state.lanes.get_mut(lane) {
            lane.waiting.push_back((number, sender));
        }
        self.start_waiting(state, lane, concurrency);
        let ticket = Ticket {
            shared: Arc::clone(self),
            lane: Arc::clone(lane),
            concurrency,
            number,
            signals,
        };
        Ok((ticket, turn))
    }

    fn publish(&self, info: &JobInfo) {
        // Fails only when nobody listens.
        let _ = self.updates.send(info.clone());
    }

    /// Lets waiting jobs start while their lane has room.
    fn start_waiting(&self, state: &mut State, lane: &Arc<str>, concurrency: usize) {
        if self.stopping.is_cancelled() {
            return;
        }
        let Some(lane) = state.lanes.get_mut(lane) else {
            return;
        };
        while lane.running.len() < concurrency
            && let Some((number, turn)) = lane.waiting.pop_front()
        {
            lane.running.push(number);
            if let Some(entry) = state.jobs.get_mut(&number) {
                entry.info.state = JobState::Running;
                entry.info.started_epoch_ms = Some(now_epoch_millis());
                self.publish(&entry.info);
            }
            let _ = turn.send(());
        }
    }

    fn end_early(&self, id: &JobId, signal: impl FnOnce(&Signals)) -> bool {
        let mut state = lock(&self.state);
        let number = state
            .jobs
            .iter()
            .find(|(_, entry)| entry.info.id == *id && !entry.info.state.is_final())
            .map(|(number, _)| *number);
        if let Some(number) = number {
            self.end_job(&mut state, number, signal);
        }
        number.is_some()
    }

    /// Signals a running job; ends a waiting one right here.
    fn end_job(&self, state: &mut State, number: u64, signal: impl FnOnce(&Signals)) {
        let Some(entry) = state.jobs.get_mut(&number) else {
            return;
        };
        if entry.info.state == JobState::Queued {
            entry.signals.cancel();
            entry.info.state = JobState::Cancelled;
            entry.info.ended_epoch_ms = Some(now_epoch_millis());
            if let Some(lane) = state.lanes.get_mut(entry.info.lane.as_str()) {
                lane.waiting.retain(|(waiting, _)| *waiting != number);
            }
        } else {
            signal(&entry.signals);
            entry.info.is_stopping = true;
        }
        self.publish(&entry.info);
        self.forget_old(state);
    }

    fn forget_old(&self, state: &mut State) {
        let ended: Vec<u64> = state
            .jobs
            .iter()
            .filter(|(_, entry)| entry.info.state.is_final())
            .map(|(number, _)| *number)
            .collect();
        for number in ended.iter().take(ended.len().saturating_sub(self.history)) {
            state.jobs.remove(number);
        }
    }
}

/// The place of a job in its lane. Dropping it makes room, even if the job was aborted.
pub(super) struct Ticket {
    shared: Arc<Shared>,
    lane: Arc<str>,
    concurrency: usize,
    number: u64,
    signals: Arc<Signals>,
}

impl Ticket {
    pub(super) fn id(&self) -> &JobId {
        &self.signals.id
    }

    fn publish_progress(&self) {
        if let Some(progress) = self.signals.take_report()
            && let Some(entry) = lock(&self.shared.state).jobs.get_mut(&self.number)
        {
            entry.info.progress = Some(progress);
            self.shared.publish(&entry.info);
        }
    }

    /// Notes how the job ended and lets the next one start, in one step. Only the first call
    /// for a job counts.
    fn finish(&self, outcome: JobState, error: Option<String>, result: Option<Value>) {
        let mut state = lock(&self.shared.state);
        if let Some(entry) = state.jobs.get_mut(&self.number)
            && !entry.info.state.is_final()
        {
            entry.info.state = outcome;
            entry.info.is_stopping = false;
            entry.info.error = error;
            entry.info.has_result = result.is_some();
            entry.info.ended_epoch_ms = Some(now_epoch_millis());
            if let Some(progress) = self.signals.take_report() {
                entry.info.progress = Some(progress);
            }
            entry.result = result.map(Arc::new);
            self.shared.publish(&entry.info);
        }
        if let Some(lane) = state.lanes.get_mut(&self.lane) {
            lane.running.retain(|number| *number != self.number);
            lane.waiting.retain(|(number, _)| *number != self.number);
        }
        self.shared.forget_old(&mut state);
        self.shared
            .start_waiting(&mut state, &self.lane, self.concurrency);
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // The runtime may end at any time. Work on another thread only notices it this way.
        self.signals.cancel();
        self.finish(JobState::Cancelled, None, None);
    }
}

/// Waits for the turn of a job, runs it, and notes how it ended.
///
/// The lane has room again when this returns.
pub(super) async fn run_job<T, Working>(
    ticket: Ticket,
    turn: oneshot::Receiver<()>,
    time_limit: Option<Duration>,
    work: impl FnOnce(JobContext) -> Working,
) -> JobOutcome<T>
where
    T: Serialize,
    Working: Future<Output = std::thread::Result<Result<T, JobError>>>,
{
    let signals = &ticket.signals;
    let is_my_turn = tokio::select! {
        biased;
        () = signals.token.cancelled() => false,
        turn = turn => turn.is_ok(),
    };
    if !is_my_turn {
        return JobOutcome::Cancelled;
    }

    let mut deadline = time_limit.map(|limit| Instant::now() + limit);
    let mut timed_out = false;
    let mut progress = tokio::time::interval(PROGRESS_INTERVAL);
    progress.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut working = std::pin::pin!(work(JobContext::new(Arc::clone(signals))));
    let result = loop {
        tokio::select! {
            biased;
            result = &mut working => break result,
            () = signals.token.cancelled(), if !signals.is_cancelled() => {
                // The application is stopping. Calculations look at the flag, not at the token.
                signals.cancel();
            }
            () = sleep_until(deadline) => {
                deadline = None;
                // A job that was already asked to stop counts as stopped, not as timed out.
                timed_out = !signals.stop.swap(true, Ordering::AcqRel);
            }
            _ = progress.tick() => ticket.publish_progress(),
        }
    };

    let outcome = judge(signals, result, timed_out);
    let error = match &outcome {
        JobOutcome::Failed(reason) => Some(reason.clone()),
        _ => None,
    };
    let result = outcome.result().and_then(|result| {
        serde_json::to_value(result)
            .inspect_err(|error| {
                tracing::warn!(job = %signals.id, %error, "job result cannot be written as JSON");
            })
            .ok()
    });
    ticket.finish(outcome.state(), error, result);
    outcome
}

fn judge<T>(
    signals: &Signals,
    result: std::thread::Result<Result<T, JobError>>,
    timed_out: bool,
) -> JobOutcome<T> {
    let result = result.unwrap_or_else(|panic| {
        tracing::error!(job = %signals.id, reason = panic_text(&*panic), "job crashed");
        Err(JobError::failed(
            "The calculation crashed. Details are in the log.",
        ))
    });
    match result {
        _ if signals.is_cancelled() => JobOutcome::Cancelled,
        Ok(result) if timed_out => JobOutcome::TimedOut(result),
        Ok(result) if signals.stop.load(Ordering::Acquire) => JobOutcome::Stopped(result),
        Ok(result) => JobOutcome::Finished(result),
        Err(JobError::Cancelled) => JobOutcome::Cancelled,
        Err(JobError::Failed(reason)) => JobOutcome::Failed(reason),
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn panic_text(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown reason")
}

impl fmt::Debug for JobRunner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JobRunner")
            .field("jobs", &lock(&self.shared.state).jobs.len())
            .finish_non_exhaustive()
    }
}
