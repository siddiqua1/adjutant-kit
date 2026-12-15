//! Privacy-first logging, diagnostics bundling, and opt-out telemetry primitives.

pub mod diagnostics;
pub mod logging;
pub mod telemetry;

pub use diagnostics::{DiagnosticsBuilder, DiagnosticsBundle, DiagnosticsError};
pub use logging::{
    LogConfig, LogGuard, LogMode, RedactingMakeWriter, RedactingWriter, init_logging,
    parse_log_date_suffix, sweep_logs, today_utc_days, utc_days_to_ymd, utc_now_compact,
    ymd_to_utc_days,
};
pub use telemetry::{
    DEFAULT_MAX_EVENT_BYTES, DEFAULT_MAX_SPOOL_BYTES, HardwareSummary, RETRY_BACKOFF_SECS,
    TELEMETRY_SCHEMA_VERSION, TelemetryError, TelemetryEvent, TelemetrySettings, TelemetrySpool,
    backoff_delay, validate_telemetry_event,
};

#[cfg(feature = "telemetry-http")]
pub use telemetry::{TelemetryUploader, UploadOutcome};
