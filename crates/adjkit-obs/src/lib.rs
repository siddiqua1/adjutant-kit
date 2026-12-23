//! Shows what an application does without showing anything private.
//!
//! - [`logging`]: log files that are redacted, limited in size, and also contain panics.
//! - [`activity`]: a short history for the user interface.
//! - [`diagnostics`]: a ZIP file that a person can attach to a bug report.
//! - [`telemetry`]: anonymous events with a fixed schema that people can turn off.
//!
//! All of them use the same [`RedactionPolicy`](adjkit_core::RedactionPolicy).

pub mod activity;
pub mod diagnostics;
pub mod logging;
pub mod telemetry;

pub use activity::{Activity, ActivityEntry, ActivityFeed, ActivityLevel};
pub use diagnostics::{DiagnosticsBuilder, DiagnosticsBundle, DiagnosticsError};
pub use logging::{LogConfig, LogFilter, LogGuard, LogMode, init_logging, log_dir};
pub use telemetry::{Telemetry, TelemetryConfig, TelemetryError, TelemetryEvent, TelemetrySchema};

/// Locks `mutex` even if another thread panicked while holding it.
///
/// The locks in this crate only guard small updates that cannot be left half done.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
