//! What a running job can ask for and report.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{JobId, JobProgress};
use crate::lock;

/// Why a job ended without a result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobError {
    /// The job was called off. [`JobContext::check`] returns this.
    #[error("the job was cancelled")]
    Cancelled,
    /// The job could not be done. The text is shown to people.
    #[error("{0}")]
    Failed(String),
}

impl JobError {
    /// Creates a failure from any error or text.
    #[must_use]
    pub fn failed(reason: impl fmt::Display) -> Self {
        Self::Failed(reason.to_string())
    }
}

/// What a running job can ask for and report.
///
/// Clones are cheap and can be used from any thread. A job has two ways to end early:
///
/// - *Cancelled*: nobody wants the result any more. Leave as soon as possible.
/// - *Asked to stop*: someone pressed "good enough", or the time limit is over. Return the best
///   result so far.
///
/// [`Self::should_stop`] covers both, which suits most loops.
#[derive(Clone)]
pub struct JobContext {
    signals: Arc<Signals>,
    started: Instant,
}

/// The switches of a job, shared with the runner.
///
/// The flags are plain atomics because calculations check them often.
pub(super) struct Signals {
    pub(super) id: JobId,
    pub(super) token: CancellationToken,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) stop: Arc<AtomicBool>,
    /// Latest report that was not published yet.
    report: Mutex<Option<JobProgress>>,
    wants_report: AtomicBool,
}

impl Signals {
    pub(super) fn new(id: JobId, token: CancellationToken) -> Self {
        Self {
            id,
            token,
            cancelled: Arc::default(),
            stop: Arc::default(),
            report: Mutex::default(),
            wants_report: AtomicBool::new(true),
        }
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.token.cancel();
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn take_report(&self) -> Option<JobProgress> {
        let report = lock(&self.report).take();
        self.wants_report.store(true, Ordering::Relaxed);
        report
    }
}

impl JobContext {
    pub(super) fn new(signals: Arc<Signals>) -> Self {
        Self {
            signals,
            started: Instant::now(),
        }
    }

    /// Returns the id of this job.
    #[must_use]
    pub fn id(&self) -> &JobId {
        &self.signals.id
    }

    /// Returns whether the job was cancelled and its result is not wanted any more.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.signals.is_cancelled()
    }

    /// Returns whether the job should end now, for any reason.
    #[must_use]
    pub fn should_stop(&self) -> bool {
        self.signals.stop.load(Ordering::Acquire) || self.is_cancelled()
    }

    /// Returns an error if the job was cancelled, so that `context.check()?` leaves it.
    ///
    /// # Errors
    ///
    /// Returns [`JobError::Cancelled`] after a cancellation.
    pub fn check(&self) -> Result<(), JobError> {
        if self.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        Ok(())
    }

    /// Returns a token that is cancelled together with the job, for async code.
    #[must_use]
    pub fn token(&self) -> &CancellationToken {
        &self.signals.token
    }

    /// Returns the flag behind [`Self::is_cancelled`], for code that takes a plain flag.
    #[must_use]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.signals.cancelled)
    }

    /// Returns the flag that is set when the job should end early but keep its result.
    ///
    /// Cancelling does not set it.
    #[must_use]
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.signals.stop)
    }

    /// Returns how long the job has been running.
    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Reports progress. Safe to call as often as you like.
    ///
    /// The latest report is published four times per second.
    pub fn report(&self, progress: JobProgress) {
        *lock(&self.signals.report) = Some(progress);
        self.signals.wants_report.store(false, Ordering::Relaxed);
    }

    /// Reports progress, but only builds the report if the previous one was published.
    ///
    /// Use it in tight loops where even writing the text would take too long.
    pub fn report_with(&self, progress: impl FnOnce() -> JobProgress) {
        let wants_report = &self.signals.wants_report;
        // Reading first keeps many threads from fighting over the flag.
        if wants_report.load(Ordering::Relaxed) && wants_report.swap(false, Ordering::Relaxed) {
            self.report(progress());
        }
    }
}

impl fmt::Debug for JobContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JobContext")
            .field("id", &self.signals.id)
            .field("cancelled", &self.is_cancelled())
            .field("should_stop", &self.should_stop())
            .finish_non_exhaustive()
    }
}
