//! Long calculations with progress, cancelling, and a queue.

mod context;
mod info;
mod lane;
mod runner;

pub use context::{JobContext, JobError};
pub use info::{JobId, JobInfo, JobProgress, JobState, Metric};
pub use lane::{Job, JobHandle, JobOutcome, Lane, LaneConfig, SubmitError, WhenBusy};
pub use runner::JobRunner;

#[cfg(test)]
mod tests;
