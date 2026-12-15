//! Privacy-first, opt-out telemetry event validation, spooling, and optional HTTP upload.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use adjkit_core::data_dir::write_bytes_atomic;
use adjkit_core::identity::PluginId;
use adjkit_core::redact::{PrivacyViolation, RedactionPolicy};
use serde::{Deserialize, Serialize};

/// Current telemetry event schema version.
pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;
/// Default maximum serialized size of a single telemetry event.
pub const DEFAULT_MAX_EVENT_BYTES: usize = 16 * 1024;
/// Default maximum total size of the telemetry spool file.
pub const DEFAULT_MAX_SPOOL_BYTES: u64 = 1024 * 1024;
/// Retry backoff delays in seconds, indexed by attempt number.
pub const RETRY_BACKOFF_SECS: [u64; 4] = [30, 60, 120, 300];

/// Errors returned by telemetry validation, persistence, and upload operations.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    /// The telemetry event schema version did not match the supported version.
    #[error("invalid telemetry schema version: expected {expected}, got {actual}")]
    InvalidSchemaVersion {
        /// Expected schema version.
        expected: u32,
        /// Actual schema version found in the event.
        actual: u32,
    },
    /// A required telemetry field was missing or invalid.
    #[error("invalid telemetry field: {0}")]
    InvalidField(String),
    /// The serialized event exceeded the configured size limit.
    #[error("telemetry event too large: {size_bytes} bytes exceeds max {max_bytes} bytes")]
    EventTooLarge {
        /// Serialized event size in bytes.
        size_bytes: usize,
        /// Maximum allowed event size in bytes.
        max_bytes: usize,
    },
    /// The event triggered a privacy redaction policy violation.
    #[error("telemetry privacy violation: {0}")]
    PrivacyViolation(#[from] PrivacyViolation),
    /// The telemetry spool would exceed its configured size limit.
    #[error("telemetry spool full: {current_bytes} bytes exceeds max {max_bytes} bytes")]
    SpoolFull {
        /// Current spool size in bytes before enqueueing the event.
        current_bytes: u64,
        /// Maximum allowed spool size in bytes.
        max_bytes: u64,
    },
    /// An underlying filesystem operation failed.
    #[error("telemetry I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Serializing or deserializing telemetry data failed.
    #[error("telemetry serialization error: {0}")]
    Serialization(String),
    /// The HTTP telemetry upload failed.
    #[cfg(feature = "telemetry-http")]
    #[error("telemetry HTTP error: {0}")]
    Http(String),
}

/// Persistent opt-out telemetry settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySettings {
    /// Whether telemetry collection and upload are enabled.
    pub enabled: bool,
    /// Optional telemetry collector base URL.
    pub endpoint_url: Option<String>,
    /// Optional anonymous install identifier.
    pub install_id: Option<String>,
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint_url: None,
            install_id: None,
        }
    }
}

impl TelemetrySettings {
    /// Loads settings from `path`, falling back to defaults when missing or corrupt.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Saves settings atomically to `path`.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError::Serialization`] if serialization fails or
    /// [`TelemetryError::Io`] if the file cannot be written.
    pub fn save(&self, path: &Path) -> Result<(), TelemetryError> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| TelemetryError::Serialization(err.to_string()))?;
        write_bytes_atomic(path, &bytes)?;
        Ok(())
    }
}

/// Domain-agnostic summary of the host hardware.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareSummary {
    /// Operating system identifier.
    pub os: String,
    /// CPU architecture identifier.
    pub arch: String,
    /// Available logical CPU core count.
    pub cpu_cores: usize,
    /// Total physical RAM in megabytes, when detectable.
    pub total_ram_mb: Option<u64>,
}

impl HardwareSummary {
    /// Detects a summary of the current host hardware.
    #[must_use]
    pub fn detect() -> Self {
        let cpu_cores = std::thread::available_parallelism().map_or(1, usize::from);
        let total_ram_mb = detect_total_ram_mb();
        Self {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            cpu_cores,
            total_ram_mb,
        }
    }
}

#[cfg(target_os = "linux")]
fn detect_total_ram_mb() -> Option<u64> {
    let contents = fs::read_to_string("/proc/meminfo").ok()?;
    parse_proc_meminfo_mb(&contents)
}

#[cfg(not(target_os = "linux"))]
fn detect_total_ram_mb() -> Option<u64> {
    None
}

/// Parses `MemTotal` from `/proc/meminfo` text into megabytes.
#[cfg_attr(not(test), allow(dead_code))]
fn parse_proc_meminfo_mb(contents: &str) -> Option<u64> {
    let line = contents
        .lines()
        .find(|line| line.starts_with("MemTotal:"))?
        .strip_prefix("MemTotal:")?
        .trim();
    let mut parts = line.split_whitespace();
    let kb: u64 = parts.next()?.parse().ok()?;
    if parts.next()? != "kB" {
        return None;
    }
    Some(kb / 1024)
}

/// A single schema-versioned telemetry event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryEvent {
    /// Telemetry schema version.
    pub schema_version: u32,
    /// Unique event identifier.
    pub event_id: String,
    /// Event timestamp in seconds since the Unix epoch.
    pub timestamp_epoch_secs: u64,
    /// Application identifier.
    pub app_id: String,
    /// Optional originating plugin identifier.
    pub plugin_id: Option<PluginId>,
    /// Event kind discriminator.
    pub event_kind: String,
    /// Arbitrary domain-agnostic event payload.
    pub payload: serde_json::Value,
}

/// Validates a telemetry event and returns its compact JSON encoding.
///
/// # Errors
///
/// Returns [`TelemetryError::InvalidSchemaVersion`] for an unsupported schema version,
/// [`TelemetryError::InvalidField`] for empty required fields,
/// [`TelemetryError::EventTooLarge`] when the encoded event exceeds `max_bytes`,
/// [`TelemetryError::Serialization`] if JSON encoding fails, or
/// [`TelemetryError::PrivacyViolation`] if the event fails the redaction policy scan.
pub fn validate_telemetry_event(
    event: &TelemetryEvent,
    policy: &RedactionPolicy,
    max_bytes: usize,
) -> Result<Vec<u8>, TelemetryError> {
    if event.schema_version != TELEMETRY_SCHEMA_VERSION {
        return Err(TelemetryError::InvalidSchemaVersion {
            expected: TELEMETRY_SCHEMA_VERSION,
            actual: event.schema_version,
        });
    }
    if event.event_id.trim().is_empty() {
        return Err(TelemetryError::InvalidField("event_id".to_owned()));
    }
    if event.app_id.trim().is_empty() {
        return Err(TelemetryError::InvalidField("app_id".to_owned()));
    }
    if event.event_kind.trim().is_empty() {
        return Err(TelemetryError::InvalidField("event_kind".to_owned()));
    }
    let bytes =
        serde_json::to_vec(event).map_err(|err| TelemetryError::Serialization(err.to_string()))?;
    if bytes.len() > max_bytes {
        return Err(TelemetryError::EventTooLarge {
            size_bytes: bytes.len(),
            max_bytes,
        });
    }
    policy.scan_for_violations("telemetry_event", &bytes)?;
    Ok(bytes)
}

/// Append-only JSON-lines spool for validated telemetry events.
#[derive(Debug, Clone)]
pub struct TelemetrySpool {
    path: PathBuf,
    max_bytes: u64,
}

impl TelemetrySpool {
    /// Creates a spool anchored at `<data_dir>/telemetry/spool.jsonl`.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>, max_bytes: u64) -> Self {
        let path = data_dir.into().join("telemetry").join("spool.jsonl");
        Self { path, max_bytes }
    }

    /// Returns the path of the spool file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Validates and appends an event to the spool.
    ///
    /// # Errors
    ///
    /// Returns a validation error from [`validate_telemetry_event`],
    /// [`TelemetryError::SpoolFull`] when appending would exceed the spool size limit,
    /// or [`TelemetryError::Io`] if the spool cannot be written.
    pub fn enqueue(
        &self,
        event: &TelemetryEvent,
        policy: &RedactionPolicy,
        max_event_bytes: usize,
    ) -> Result<(), TelemetryError> {
        let bytes = validate_telemetry_event(event, policy, max_event_bytes)?;
        let current_bytes = file_len(&self.path)?;
        let projected = current_bytes
            .saturating_add(bytes.len() as u64)
            .saturating_add(1);
        if projected > self.max_bytes {
            return Err(TelemetryError::SpoolFull {
                current_bytes,
                max_bytes: self.max_bytes,
            });
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(())
    }

    /// Drains up to `max_events` valid events from the spool.
    ///
    /// Remaining valid lines are rewritten atomically; an empty spool is removed.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError::Io`] if the spool cannot be read or rewritten.
    pub fn drain_batch(&self, max_events: usize) -> Result<Vec<TelemetryEvent>, TelemetryError> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut drained = Vec::new();
        let mut remaining = Vec::new();
        for line in raw.lines().filter(|line| !line.trim().is_empty()) {
            if let Ok(event) = serde_json::from_str::<TelemetryEvent>(line) {
                if drained.len() < max_events {
                    drained.push(event);
                } else {
                    remaining.push(line);
                }
            }
        }
        if remaining.is_empty() {
            self.clear()?;
        } else {
            let mut content = remaining.join("\n");
            content.push('\n');
            write_bytes_atomic(&self.path, content.as_bytes())?;
        }
        Ok(drained)
    }

    /// Removes the spool file if it exists.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError::Io`] if removing the file fails.
    pub fn clear(&self) -> Result<(), TelemetryError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

fn file_len(path: &Path) -> Result<u64, TelemetryError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

/// Returns the retry backoff delay for a zero-based `attempt`.
#[must_use]
pub fn backoff_delay(attempt: usize) -> Duration {
    let index = attempt.min(RETRY_BACKOFF_SECS.len() - 1);
    Duration::from_secs(RETRY_BACKOFF_SECS[index])
}

/// Result of attempting to upload a telemetry batch.
#[cfg(feature = "telemetry-http")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadOutcome {
    /// Telemetry is disabled in settings; no request was made.
    Disabled,
    /// The batch was empty; no request was made.
    Empty,
    /// The batch was uploaded successfully with the contained event count.
    Uploaded(usize),
}

/// HTTP telemetry uploader gated behind the `telemetry-http` feature.
#[cfg(feature = "telemetry-http")]
#[derive(Debug, Clone)]
pub struct TelemetryUploader {
    client: reqwest::Client,
    endpoint_base: String,
    app_id: String,
}

#[cfg(feature = "telemetry-http")]
impl TelemetryUploader {
    /// Creates an uploader with the given base URL, app identifier, user agent, and timeout.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError::Http`] if the HTTP client cannot be constructed.
    pub fn new(
        endpoint_base: impl Into<String>,
        app_id: impl Into<String>,
        user_agent: &str,
        timeout: Duration,
    ) -> Result<Self, TelemetryError> {
        let client = reqwest::Client::builder()
            .user_agent(user_agent)
            .timeout(timeout)
            .build()
            .map_err(|err| TelemetryError::Http(err.to_string()))?;
        Ok(Self {
            client,
            endpoint_base: endpoint_base.into(),
            app_id: app_id.into(),
        })
    }

    /// Returns the full event ingestion URL for the configured app.
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        format!(
            "{}/v1/apps/{}/events",
            self.endpoint_base.trim_end_matches('/'),
            self.app_id
        )
    }

    /// Uploads a batch of events unless telemetry is disabled or the batch is empty.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError::Serialization`] if the payload cannot be encoded or
    /// [`TelemetryError::Http`] if the request fails or returns a non-success status.
    pub async fn upload_batch(
        &self,
        settings: &TelemetrySettings,
        events: &[TelemetryEvent],
    ) -> Result<UploadOutcome, TelemetryError> {
        if !settings.enabled {
            return Ok(UploadOutcome::Disabled);
        }
        if events.is_empty() {
            return Ok(UploadOutcome::Empty);
        }
        let response = self
            .client
            .post(self.endpoint_url())
            .json(&serde_json::json!({ "events": events }))
            .send()
            .await
            .map_err(|err| TelemetryError::Http(err.to_string()))?;
        if !response.status().is_success() {
            return Err(TelemetryError::Http(format!(
                "upload failed with status {}",
                response.status().as_u16()
            )));
        }
        Ok(UploadOutcome::Uploaded(events.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(feature = "telemetry-http")]
    use std::future::Future;
    #[cfg(feature = "telemetry-http")]
    use std::pin::pin;
    #[cfg(feature = "telemetry-http")]
    use std::task::{Context, Poll, Waker};
    use tempfile::TempDir;

    fn sample_event(payload: serde_json::Value) -> TelemetryEvent {
        TelemetryEvent {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            event_id: "event-0001".to_owned(),
            timestamp_epoch_secs: 1_700_000_000,
            app_id: "sample-app".to_owned(),
            plugin_id: Some(PluginId::new("example-plugin").expect("plugin id")),
            event_kind: "startup".to_owned(),
            payload,
        }
    }

    fn sample_event_named(event_id: &str) -> TelemetryEvent {
        let mut event = sample_event(json!({"ok": true}));
        event.event_id = event_id.to_owned();
        event
    }

    #[test]
    fn validate_accepts_valid_event_and_returns_compact_json() {
        let policy = RedactionPolicy::standard();
        let event = sample_event(json!({"cpu_cores": 4}));
        let bytes = validate_telemetry_event(&event, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect("event validates");
        let decoded: TelemetryEvent = serde_json::from_slice(&bytes).expect("decodes");
        assert_eq!(decoded, event);
        assert!(!bytes.contains(&b'\n'));
    }

    #[test]
    fn validate_rejects_wrong_schema_and_empty_fields() {
        let policy = RedactionPolicy::standard();
        let mut event = sample_event(json!({}));
        event.schema_version = 2;
        assert!(matches!(
            validate_telemetry_event(&event, &policy, DEFAULT_MAX_EVENT_BYTES),
            Err(TelemetryError::InvalidSchemaVersion {
                expected: TELEMETRY_SCHEMA_VERSION,
                actual: 2
            })
        ));

        for field in ["event_id", "app_id", "event_kind"] {
            let mut event = sample_event(json!({}));
            match field {
                "event_id" => event.event_id = "  ".to_owned(),
                "app_id" => event.app_id = String::new(),
                _ => event.event_kind = String::new(),
            }
            assert!(matches!(
                validate_telemetry_event(&event, &policy, DEFAULT_MAX_EVENT_BYTES),
                Err(TelemetryError::InvalidField(name)) if name == field
            ));
        }
    }

    #[test]
    fn validate_rejects_oversized_event() {
        let policy = RedactionPolicy::standard();
        let event = sample_event(json!({"blob": "x".repeat(512)}));
        assert!(matches!(
            validate_telemetry_event(&event, &policy, 64),
            Err(TelemetryError::EventTooLarge { max_bytes: 64, .. })
        ));
    }

    #[test]
    fn validate_rejects_privacy_violations() {
        let policy = RedactionPolicy::standard();
        let secret_event = sample_event(json!({"note": "Bearer secret-token"}));
        assert!(matches!(
            validate_telemetry_event(&secret_event, &policy, DEFAULT_MAX_EVENT_BYTES),
            Err(TelemetryError::PrivacyViolation(_))
        ));
        let key_event = sample_event(json!({"token": "plain"}));
        assert!(matches!(
            validate_telemetry_event(&key_event, &policy, DEFAULT_MAX_EVENT_BYTES),
            Err(TelemetryError::PrivacyViolation(_))
        ));
    }

    #[test]
    fn settings_persist_atomically_and_default_on_corrupt() {
        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().join("config").join("telemetry.json");
        assert_eq!(TelemetrySettings::load(&path), TelemetrySettings::default());
        let defaults = TelemetrySettings::default();
        assert!(defaults.enabled);
        assert!(defaults.endpoint_url.is_none());
        assert!(defaults.install_id.is_none());

        let settings = TelemetrySettings {
            enabled: false,
            endpoint_url: Some("https://telemetry.example.test".to_owned()),
            install_id: Some("install-01".to_owned()),
        };
        settings.save(&path).expect("save");
        assert_eq!(TelemetrySettings::load(&path), settings);

        fs::write(&path, b"{not valid json").expect("write corrupt");
        assert_eq!(TelemetrySettings::load(&path), TelemetrySettings::default());
    }

    #[test]
    fn parse_proc_meminfo_extracts_megabytes() {
        let sample = "MemTotal:       16384 kB\nMemFree:         1024 kB\n";
        assert_eq!(parse_proc_meminfo_mb(sample), Some(16));
        assert_eq!(parse_proc_meminfo_mb("MemTotal: 1048576 kB\n"), Some(1024));
        assert_eq!(parse_proc_meminfo_mb("MemFree: 1024 kB\n"), None);
        assert_eq!(parse_proc_meminfo_mb("MemTotal: not-a-number kB\n"), None);
        assert_eq!(parse_proc_meminfo_mb("MemTotal: 1024 MB\n"), None);
    }

    #[test]
    fn hardware_summary_detect_reports_platform() {
        let summary = HardwareSummary::detect();
        assert_eq!(summary.os, std::env::consts::OS);
        assert_eq!(summary.arch, std::env::consts::ARCH);
        assert!(summary.cpu_cores >= 1);
    }

    #[test]
    fn backoff_delay_clamps_attempt_index() {
        assert_eq!(backoff_delay(0), Duration::from_secs(30));
        assert_eq!(backoff_delay(1), Duration::from_secs(60));
        assert_eq!(backoff_delay(2), Duration::from_secs(120));
        assert_eq!(backoff_delay(3), Duration::from_secs(300));
        assert_eq!(backoff_delay(4), Duration::from_secs(300));
        assert_eq!(backoff_delay(usize::MAX), Duration::from_secs(300));
    }

    #[test]
    fn spool_path_is_anchored_under_data_dir() {
        let spool = TelemetrySpool::new("/tmp/sample-data", DEFAULT_MAX_SPOOL_BYTES);
        assert_eq!(
            spool.path(),
            Path::new("/tmp/sample-data/telemetry/spool.jsonl")
        );
    }

    #[test]
    fn spool_enqueue_drain_and_clear_roundtrip() {
        let temp = TempDir::new().expect("tempdir");
        let policy = RedactionPolicy::standard();
        let spool = TelemetrySpool::new(temp.path(), DEFAULT_MAX_SPOOL_BYTES);
        assert_eq!(spool.drain_batch(10).expect("empty drain"), Vec::new());

        let first = sample_event_named("event-0001");
        let second = sample_event_named("event-0002");
        let third = sample_event_named("event-0003");
        spool
            .enqueue(&first, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect("enqueue first");
        spool
            .enqueue(&second, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect("enqueue second");
        spool
            .enqueue(&third, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect("enqueue third");

        let batch = spool.drain_batch(2).expect("drain batch");
        assert_eq!(batch, vec![first, second]);
        let remaining = spool.drain_batch(10).expect("drain rest");
        assert_eq!(remaining, vec![third.clone()]);
        assert!(!spool.path().exists());

        spool
            .enqueue(&third, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect("enqueue again");
        spool.clear().expect("clear");
        assert!(!spool.path().exists());
        spool.clear().expect("clear missing is ok");
    }

    #[test]
    fn spool_enforces_size_cap_and_validation() {
        let temp = TempDir::new().expect("tempdir");
        let policy = RedactionPolicy::standard();
        let spool = TelemetrySpool::new(temp.path(), 64);
        let err = spool
            .enqueue(&sample_event(json!({"blob": "x".repeat(128)})), &policy, 64)
            .expect_err("event too large");
        assert!(matches!(err, TelemetryError::EventTooLarge { .. }));
        assert!(!spool.path().exists());

        let event = sample_event(json!({"ok": true}));
        let line_len = serde_json::to_vec(&event).expect("encode").len() as u64 + 1;
        let cap = line_len * 2 + 1;
        let spool = TelemetrySpool::new(temp.path(), cap);
        spool
            .enqueue(&event, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect("first fits");
        spool
            .enqueue(&event, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect("second fits");
        let err = spool
            .enqueue(&event, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect_err("third exceeds cap");
        assert!(matches!(
            err,
            TelemetryError::SpoolFull { max_bytes, .. } if max_bytes == cap
        ));
    }

    #[test]
    fn spool_drain_skips_corrupt_lines() {
        let temp = TempDir::new().expect("tempdir");
        let policy = RedactionPolicy::standard();
        let spool = TelemetrySpool::new(temp.path(), DEFAULT_MAX_SPOOL_BYTES);
        let event = sample_event(json!({"ok": true}));
        spool
            .enqueue(&event, &policy, DEFAULT_MAX_EVENT_BYTES)
            .expect("enqueue");
        let mut contents = fs::read_to_string(spool.path()).expect("read");
        contents.push_str("not json\n");
        fs::write(spool.path(), contents).expect("write corrupt line");

        let batch = spool.drain_batch(10).expect("drain");
        assert_eq!(batch, vec![event]);
        assert!(!spool.path().exists());
    }

    #[cfg(feature = "telemetry-http")]
    fn poll_ready<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = pin!(future);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("future unexpectedly pending"),
        }
    }

    #[cfg(feature = "telemetry-http")]
    #[test]
    fn uploader_formats_endpoint_url_without_double_slashes() {
        let uploader = TelemetryUploader::new(
            "https://telemetry.example.test/",
            "sample-app",
            "sample-app/1.0",
            Duration::from_secs(5),
        )
        .expect("uploader");
        assert_eq!(
            uploader.endpoint_url(),
            "https://telemetry.example.test/v1/apps/sample-app/events"
        );
        let bare = TelemetryUploader::new(
            "https://telemetry.example.test",
            "sample-app",
            "sample-app/1.0",
            Duration::from_secs(5),
        )
        .expect("uploader");
        assert_eq!(
            bare.endpoint_url(),
            "https://telemetry.example.test/v1/apps/sample-app/events"
        );
    }

    #[cfg(feature = "telemetry-http")]
    #[test]
    fn uploader_short_circuits_when_disabled_or_empty() {
        let uploader = TelemetryUploader::new(
            "https://telemetry.example.test",
            "sample-app",
            "sample-app/1.0",
            Duration::from_secs(5),
        )
        .expect("uploader");
        let events = vec![sample_event(json!({"ok": true}))];
        let disabled = TelemetrySettings {
            enabled: false,
            ..TelemetrySettings::default()
        };
        let outcome = poll_ready(uploader.upload_batch(&disabled, &events)).expect("disabled");
        assert_eq!(outcome, UploadOutcome::Disabled);

        let enabled = TelemetrySettings::default();
        let outcome = poll_ready(uploader.upload_batch(&enabled, &[])).expect("empty");
        assert_eq!(outcome, UploadOutcome::Empty);
    }
}
