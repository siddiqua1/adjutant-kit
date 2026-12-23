//! Background work that starts, reports, and stops in one consistent way.
//!
//! | Need | Use |
//! |---|---|
//! | Keep track of background tasks and stop them together | [`TaskGroup`] |
//! | Run something every few minutes, or again after a failure | [`Scheduler`] |
//! | Save once after a burst of changes | [`Debouncer`] |
//! | Run long calculations with progress, cancelling, and a queue | [`JobRunner`] |
//!
//! Everything belongs to a [`TaskGroup`]. [`TaskGroup::shutdown`] asks all of it to stop and
//! waits, so an application needs a single call to end cleanly:
//!
//! ```
//! use std::time::Duration;
//! use adjkit_core::BackoffPolicy;
//! use adjkit_sched::{Schedule, Scheduler, TaskGroup};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let tasks = TaskGroup::new();
//! let scheduler = Scheduler::new(&tasks);
//!
//! let every_six_hours = Schedule::every(Duration::from_secs(6 * 60 * 60))
//!     .retry(BackoffPolicy::default());
//! let update_check = scheduler.add("update-check", every_six_hours, |_stop| async {
//!     // Ask a server for a new version here.
//!     Ok::<_, std::io::Error>(())
//! })?;
//!
//! // A button in the UI can run it right away.
//! update_check.trigger();
//!
//! tasks.shutdown(Duration::from_secs(5)).await;
//! # Ok(())
//! # }
//! ```

use std::fmt::Display;
use std::panic::AssertUnwindSafe;

use futures_util::FutureExt as _;

mod debounce;
mod jobs;
mod recurring;
mod tasks;

pub use debounce::Debouncer;
pub use jobs::{
    Job, JobContext, JobError, JobHandle, JobId, JobInfo, JobOutcome, JobProgress, JobRunner,
    JobState, Lane, LaneConfig, Metric, SubmitError, WhenBusy,
};
pub use recurring::{Schedule, ScheduleError, Scheduler, TaskHandle, TaskStatus};
pub use tasks::TaskGroup;

/// Locks `mutex` even if another thread panicked while holding it.
///
/// The locks in this crate only guard small updates that cannot be left half done.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs what `start` returns and turns errors and panics into text.
async fn attempt<Running, Error>(start: impl FnOnce() -> Running) -> Result<(), String>
where
    Running: Future<Output = Result<(), Error>>,
    Error: Display,
{
    // Calling `start` may panic as well, so it happens inside the guarded future.
    let running = async { start().await.map_err(|error| error.to_string()) };
    AssertUnwindSafe(running)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err("it crashed".to_owned()))
}

/// An empty list of task names, for comparisons that show the names when they fail.
#[cfg(test)]
const NOTHING: [&str; 0] = [];
