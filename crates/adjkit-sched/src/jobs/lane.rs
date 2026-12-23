//! How jobs are described and submitted.

use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use adjkit_core::PluginId;
use futures_util::FutureExt as _;
use serde::Serialize;
use tokio::sync::oneshot;

use super::runner::{Shared, run_job};
use super::{JobContext, JobError, JobId, JobInfo, JobState};
use crate::TaskGroup;

/// What a lane does with a new job when it is already busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhenBusy {
    /// Refuse it and say which job is running. For work that people start by hand.
    Reject,
    /// Let it wait, up to this many jobs. For work that has to be done sooner or later.
    Queue(usize),
    /// Cancel the older jobs and start as soon as they are gone. For results that are outdated
    /// once the input changes.
    Replace,
}

/// How a lane treats its jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneConfig {
    /// How many jobs may run at the same time. Zero counts as one.
    pub concurrency: usize,
    /// What to do with a new job when that many are running.
    pub when_busy: WhenBusy,
}

impl LaneConfig {
    /// One job at a time.
    #[must_use]
    pub const fn single(when_busy: WhenBusy) -> Self {
        Self {
            concurrency: 1,
            when_busy,
        }
    }
}

/// Describes a job before it is submitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub(super) label: String,
    pub(super) plugin_id: Option<PluginId>,
    pub(super) key: Option<String>,
    pub(super) time_limit: Option<Duration>,
}

impl Job {
    /// Describes a job with a label that people understand, such as "Compare all options".
    #[must_use]
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            plugin_id: None,
            key: None,
            time_limit: None,
        }
    }

    /// Notes which plugin the job belongs to.
    #[must_use]
    pub fn for_plugin(mut self, plugin_id: PluginId) -> Self {
        self.plugin_id = Some(plugin_id);
        self
    }

    /// Refuses the job while another one with the same key waits or runs in the lane.
    ///
    /// For work that makes no sense twice, such as downloading the same file. Jobs that were
    /// cancelled do not count.
    #[must_use]
    pub fn unique(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Asks the job to stop after this time and to return its best result so far.
    ///
    /// Waiting in the queue does not count.
    #[must_use]
    pub const fn time_limit(mut self, limit: Duration) -> Self {
        self.time_limit = Some(limit);
        self
    }
}

/// A job was not accepted.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SubmitError {
    /// The lane is busy and does not queue. Contains the running job.
    #[error("another job is running: {}", .0.label)]
    Busy(Box<JobInfo>),
    /// A job with the same key is waiting or running. Contains that job.
    #[error("this job is already in progress: {}", .0.label)]
    Duplicate(Box<JobInfo>),
    /// Too many jobs are waiting.
    #[error("too many jobs are waiting")]
    QueueFull,
    /// The application is stopping.
    #[error("the application is stopping")]
    ShuttingDown,
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome<T> {
    /// Completed on its own.
    Finished(T),
    /// Ended early on request, with the best result so far.
    Stopped(T),
    /// Reached its time limit, with the best result so far.
    TimedOut(T),
    /// Called off. A result that came anyway is dropped.
    Cancelled,
    /// Ended with an error.
    Failed(String),
}

impl<T> JobOutcome<T> {
    /// Returns the result if there is one.
    #[must_use]
    pub fn into_result(self) -> Option<T> {
        match self {
            Self::Finished(result) | Self::Stopped(result) | Self::TimedOut(result) => Some(result),
            Self::Cancelled | Self::Failed(_) => None,
        }
    }

    pub(super) const fn result(&self) -> Option<&T> {
        match self {
            Self::Finished(result) | Self::Stopped(result) | Self::TimedOut(result) => Some(result),
            Self::Cancelled | Self::Failed(_) => None,
        }
    }

    pub(super) const fn state(&self) -> JobState {
        match self {
            Self::Finished(_) => JobState::Finished,
            Self::Stopped(_) => JobState::Stopped,
            Self::TimedOut(_) => JobState::TimedOut,
            Self::Cancelled => JobState::Cancelled,
            Self::Failed(_) => JobState::Failed,
        }
    }
}

/// Belongs to a submitted job. Dropping it does not affect the job.
#[derive(Debug)]
pub struct JobHandle<T> {
    id: JobId,
    outcome: oneshot::Receiver<JobOutcome<T>>,
}

impl<T> JobHandle<T> {
    /// Returns the id of the job.
    #[must_use]
    pub const fn id(&self) -> &JobId {
        &self.id
    }

    /// Waits until the job is over.
    pub async fn outcome(self) -> JobOutcome<T> {
        // The sender disappears without a message only if the job was aborted.
        self.outcome.await.unwrap_or(JobOutcome::Cancelled)
    }
}

/// Accepts jobs of one kind. Clones refer to the same lane.
#[derive(Clone)]
pub struct Lane {
    pub(super) group: TaskGroup,
    pub(super) shared: Arc<Shared>,
    pub(super) name: Arc<str>,
    pub(super) config: LaneConfig,
}

impl Lane {
    /// Submits an async job.
    ///
    /// # Errors
    ///
    /// Returns a [`SubmitError`] if the lane does not accept the job.
    ///
    /// # Panics
    ///
    /// Panics outside of a Tokio runtime.
    pub fn submit<T, Working>(
        &self,
        job: Job,
        work: impl FnOnce(JobContext) -> Working + Send + 'static,
    ) -> Result<JobHandle<T>, SubmitError>
    where
        T: Serialize + Send + 'static,
        Working: Future<Output = Result<T, JobError>> + Send + 'static,
    {
        self.submit_guarded(job, |context| {
            // Calling `work` may panic too, so it happens inside the guarded future.
            AssertUnwindSafe(async { work(context).await }).catch_unwind()
        })
    }

    /// Submits a job that calculates or blocks. It runs on a thread of its own.
    ///
    /// # Errors
    ///
    /// Returns a [`SubmitError`] if the lane does not accept the job.
    ///
    /// # Panics
    ///
    /// Panics outside of a Tokio runtime.
    pub fn submit_blocking<T>(
        &self,
        job: Job,
        work: impl FnOnce(JobContext) -> Result<T, JobError> + Send + 'static,
    ) -> Result<JobHandle<T>, SubmitError>
    where
        T: Serialize + Send + 'static,
    {
        self.submit_guarded(job, |context| async {
            match tokio::task::spawn_blocking(move || work(context)).await {
                Ok(result) => Ok(result),
                // Without a panic, the runtime ended before the work could start.
                Err(error) => error
                    .try_into_panic()
                    .map_or(Ok(Err(JobError::Cancelled)), Err),
            }
        })
    }

    fn submit_guarded<T, Working>(
        &self,
        job: Job,
        work: impl FnOnce(JobContext) -> Working + Send + 'static,
    ) -> Result<JobHandle<T>, SubmitError>
    where
        T: Serialize + Send + 'static,
        Working: Future<Output = std::thread::Result<Result<T, JobError>>> + Send + 'static,
    {
        let time_limit = job.time_limit;
        let (ticket, turn) = self.shared.register(&self.name, self.config, job)?;
        let (sender, outcome) = oneshot::channel();
        let id = ticket.id().clone();
        self.group.spawn(Arc::clone(&self.name), async move {
            let _ = sender.send(run_job(ticket, turn, time_limit, work).await);
        });
        Ok(JobHandle { id, outcome })
    }
}

impl fmt::Debug for Lane {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Lane")
            .field("name", &self.name)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}
