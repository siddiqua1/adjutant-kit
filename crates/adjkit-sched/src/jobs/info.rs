//! What the outside world sees of a job.

use std::fmt;
use std::time::Duration;

use adjkit_core::{ExecutionTarget, PluginId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Identifies a job. Ids are not reused, even after a restart of the application.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(String);

impl JobId {
    pub(super) fn new(run: u64, number: u64) -> Self {
        Self(format!("job-{run:x}-{number}"))
    }

    /// Returns the id as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for JobId {
    /// Wraps an id that came from outside, such as a URL. Unknown ids simply match no job.
    fn from(id: &str) -> Self {
        Self(id.to_owned())
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Where a job is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Waiting for its lane.
    Queued,
    /// Working.
    Running,
    /// Completed on its own.
    Finished,
    /// Ended early on request, with the best result so far.
    Stopped,
    /// Reached its time limit; there may be a result.
    TimedOut,
    /// Called off; there is no result.
    Cancelled,
    /// Ended with an error.
    Failed,
}

impl JobState {
    /// Returns whether the job is over.
    #[must_use]
    pub const fn is_final(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

/// A snapshot of one job. Every change is published as a new snapshot, so a UI only has to
/// replace what it knows about this [`Self::id`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobInfo {
    /// Identifies the job.
    pub id: JobId,
    /// Name of the lane that runs it.
    pub lane: String,
    /// What the job is, in plain words.
    pub label: String,
    /// Plugin that started the job, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<PluginId>,
    /// Where the job is in its life.
    pub state: JobState,
    /// Whether the job was asked to end and is about to do so.
    #[serde(default)]
    pub is_stopping: bool,
    /// Latest progress report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<JobProgress>,
    /// Why the job failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether a result can be fetched for the job.
    pub has_result: bool,
    /// When the job was submitted.
    pub created_epoch_ms: u64,
    /// When the job started working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_epoch_ms: Option<u64>,
    /// When the job ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_epoch_ms: Option<u64>,
}

impl JobInfo {
    /// Names the latest change for event streams.
    ///
    /// One of `queued`, `started`, `progress`, `finished`, `stopped`, `timed_out`, `cancelled`,
    /// and `failed`.
    #[must_use]
    pub const fn event_name(&self) -> &'static str {
        match self.state {
            JobState::Queued => "queued",
            JobState::Running if self.progress.is_none() => "started",
            JobState::Running => "progress",
            JobState::Finished => "finished",
            JobState::Stopped => "stopped",
            JobState::TimedOut => "timed_out",
            JobState::Cancelled => "cancelled",
            JobState::Failed => "failed",
        }
    }
}

/// How far a job is, written for people who do not know how it works.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobProgress {
    /// Stable name of the current step, for programs.
    pub stage: String,
    /// Name of the current step, for people: "Comparing options".
    pub stage_label: String,
    /// One sentence about what is going on: "3 of 12 regions checked".
    pub status_summary: String,
    /// Share of the work that is done, from 0 to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction: Option<f64>,
    /// Expected time until the job ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_ms: Option<u64>,
    /// Hardware or server that does the work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_target: Option<ExecutionTarget>,
    /// Best result so far, in one line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_result_summary: Option<String>,
    /// Extra numbers for people who want to know more.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advanced_metrics: Vec<Metric>,
    /// Data for the application's own pages, such as the points of a chart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// One number of a progress report, with an explanation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metric {
    /// Short name.
    pub label: String,
    /// Formatted value, including its unit.
    pub value: String,
    /// What the number means, in plain words.
    pub explanation: String,
}

impl JobProgress {
    /// Creates a report for one step of the work.
    #[must_use]
    pub fn new(
        stage: impl Into<String>,
        stage_label: impl Into<String>,
        status_summary: impl Into<String>,
    ) -> Self {
        Self {
            stage: stage.into(),
            stage_label: stage_label.into(),
            status_summary: status_summary.into(),
            fraction: None,
            eta_ms: None,
            execution_target: None,
            best_result_summary: None,
            advanced_metrics: Vec::new(),
            details: None,
        }
    }

    /// Sets how much is done. Values outside of 0 to 1 are clamped; "not a number" is ignored.
    #[must_use]
    pub fn with_fraction(mut self, fraction: f64) -> Self {
        self.fraction = (!fraction.is_nan()).then(|| fraction.clamp(0.0, 1.0));
        self
    }

    /// Sets the share of the work from two counts. An unknown total of zero is ignored.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "a progress bar does not need more than 52 bits"
    )]
    pub fn with_count(self, completed: u64, total: u64) -> Self {
        if total == 0 {
            return self;
        }
        self.with_fraction(completed as f64 / total as f64)
    }

    /// Sets the expected time until the job ends.
    #[must_use]
    pub fn with_eta(mut self, eta: Duration) -> Self {
        self.eta_ms = u64::try_from(eta.as_millis()).ok();
        self
    }

    /// Estimates the time until the job ends from the share of the work that took `elapsed`.
    /// This assumes that the rest is equally fast.
    #[must_use]
    pub fn with_estimated_eta(mut self, elapsed: Duration) -> Self {
        self.eta_ms = self
            .fraction
            .map(|done| elapsed.as_secs_f64() * (1.0 - done) / done)
            // Without any progress, there is nothing to go by.
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .and_then(|eta| u64::try_from(eta.as_millis()).ok());
        self
    }

    /// Sets which hardware or server does the work.
    #[must_use]
    pub fn on_target(mut self, target: ExecutionTarget) -> Self {
        self.execution_target = Some(target);
        self
    }

    /// Sets the best result so far.
    #[must_use]
    pub fn with_best_result(mut self, summary: impl Into<String>) -> Self {
        self.best_result_summary = Some(summary.into());
        self
    }

    /// Adds a number together with an explanation of what it means.
    #[must_use]
    pub fn with_metric(
        mut self,
        label: impl Into<String>,
        value: impl Into<String>,
        explanation: impl Into<String>,
    ) -> Self {
        self.advanced_metrics.push(Metric {
            label: label.into(),
            value: value.into(),
            explanation: explanation.into(),
        });
        self
    }

    /// Adds data for the application's own pages. If it cannot be written as JSON, it is left
    /// out.
    #[must_use]
    pub fn with_details(mut self, details: impl Serialize) -> Self {
        self.details = serde_json::to_value(details)
            .inspect_err(|error| tracing::warn!(%error, "progress details are not valid JSON"))
            .ok();
        self
    }
}
