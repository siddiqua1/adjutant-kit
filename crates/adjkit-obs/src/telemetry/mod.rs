//! Usage statistics that contain nothing personal and can be turned off.
//!
//! 1. The application lists its events in a [`TelemetrySchema`]. Nothing else is accepted.
//! 2. [`Telemetry::record`] checks an event and keeps it in a file.
//! 3. [`Telemetry::start_uploads`] sends waiting events in the background. Without a connection
//!    they wait, and the oldest are dropped when there are too many.
//!
//! Turning telemetry off also deletes everything that was not sent yet.
//!
//! ```
//! use adjkit_obs::telemetry::{FieldRule, Telemetry, TelemetryConfig, TelemetrySchema};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let data_dir = tempfile::tempdir()?;
//! let schema = TelemetrySchema::new().event("search_finished", [("elapsed_ms", FieldRule::Integer)]);
//! let telemetry = Telemetry::open(
//!     TelemetryConfig::new("sample-app", "1.2.0", data_dir.path(), schema)
//!         .with_endpoint("https://telemetry.example.com"),
//! )?;
//! telemetry.record("search_finished", serde_json::json!({ "elapsed_ms": 1_250 }));
//!
//! // Shows people exactly what would be sent.
//! assert_eq!(telemetry.waiting(10)[0].event_kind, "search_finished");
//!
//! telemetry.set_enabled(false)?;
//! assert!(telemetry.waiting(10).is_empty());
//! # Ok(())
//! # }
//! ```

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::{fs, io};

use adjkit_core::data_dir::write_private_bytes_atomic;
use adjkit_core::identity::{PluginId, is_slug, random_id};
use adjkit_core::is_secure_url;
use adjkit_core::redact::{PrivacyViolation, RedactionPolicy};
use adjkit_core::time::utc_today;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::lock;

mod event;
mod hardware;
mod schema;
mod spool;
#[cfg(feature = "telemetry-http")]
mod upload;

pub use event::{MAX_EVENT_BYTES, TELEMETRY_SCHEMA_VERSION, TelemetryEvent};
pub use hardware::HardwareSummary;
pub use schema::{FieldRule, Fields, SchemaError, TelemetrySchema};
pub use spool::{SpoolLimits, TelemetrySpool};
#[cfg(feature = "telemetry-http")]
pub use upload::{TelemetryUploader, UPLOAD_TASK, UploadOutcome};

/// Something about telemetry did not work.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    /// A field that every event needs is malformed. Contains its name.
    #[error("telemetry field `{0}` is malformed")]
    InvalidField(&'static str),
    /// The payload cannot be written as a JSON object.
    #[error("telemetry payload is not a JSON object: {0}")]
    InvalidPayload(String),
    /// The event is larger than [`MAX_EVENT_BYTES`]. Contains its size.
    #[error("telemetry event is too large ({0} bytes)")]
    EventTooLarge(usize),
    /// The event does not fit the [`TelemetrySchema`].
    #[error("telemetry event does not fit its schema: {0}")]
    Schema(#[from] SchemaError),
    /// The event contains something that must not leave the computer.
    #[error("telemetry event has private content: {0}")]
    Private(#[from] PrivacyViolation),
    /// A file could not be written.
    #[error("cannot store telemetry: {0}")]
    Io(#[from] io::Error),
    /// The address of the server does not start with `https://`, so others could read the events
    /// on their way. Only a server on this computer may do without.
    #[error("telemetry is only sent to an address that starts with `https://`")]
    InsecureEndpoint,
    /// The server could not be reached or did not accept the events.
    #[error("telemetry upload failed: {0}")]
    Upload(String),
}

/// Settings for [`Telemetry::open`].
#[derive(Debug, Clone)]
pub struct TelemetryConfig {
    /// Identifies the application, see [`is_slug`].
    pub app_id: String,
    /// Version of the application.
    pub app_version: String,
    /// Folder for the choice of the person and for waiting events.
    pub dir: PathBuf,
    /// Address of the telemetry server, see [`is_secure_url`]. Without one, nothing is recorded.
    pub endpoint: Option<String>,
    /// Events that may be sent.
    pub schema: TelemetrySchema,
    /// Finds private content that slipped through the schema.
    pub redaction: Arc<RedactionPolicy>,
    /// Whether telemetry is on until the person decides otherwise.
    pub on_by_default: bool,
    /// Keeps telemetry off no matter what the person chose, for a command line option.
    pub forced_off: bool,
    /// How much may wait for an upload.
    pub limits: SpoolLimits,
}

impl TelemetryConfig {
    /// Creates a configuration that is on by default and stores its files in
    /// `<data_dir>/telemetry`.
    #[must_use]
    pub fn new(
        app_id: impl Into<String>,
        app_version: impl Into<String>,
        data_dir: &Path,
        schema: TelemetrySchema,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            app_version: app_version.into(),
            dir: data_dir.join("telemetry"),
            endpoint: None,
            schema,
            redaction: Arc::new(RedactionPolicy::for_current_user()),
            on_by_default: true,
            forced_off: false,
            limits: SpoolLimits::default(),
        }
    }

    /// Sets the address of the telemetry server, without the `/v1/…` part.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        let endpoint = endpoint.into();
        let endpoint = endpoint.trim().trim_end_matches('/');
        self.endpoint = (!endpoint.is_empty()).then(|| endpoint.to_owned());
        self
    }
}

/// Why nothing is recorded or sent, whatever the person chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryObstacle {
    /// The application was started with telemetry off.
    ForcedOff,
    /// There is no server to send events to.
    NoEndpoint,
}

/// What a settings page needs to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TelemetryStatus {
    /// What the person chose.
    pub enabled: bool,
    /// Set if the choice makes no difference.
    pub obstacle: Option<TelemetryObstacle>,
    /// Whether the person has seen and closed the notice about telemetry.
    pub notice_dismissed: bool,
    /// How many events were not sent yet.
    pub waiting_events: usize,
}

/// The choice of the person, kept in a file.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Choice {
    enabled: bool,
    #[serde(default)]
    notice_dismissed: bool,
}

impl Choice {
    fn load(path: &Path, on_by_default: bool) -> Self {
        let choice = |enabled| Self {
            enabled,
            notice_dismissed: false,
        };
        let content = match fs::read(path) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return choice(on_by_default),
            Err(_) => Vec::new(),
        };
        serde_json::from_slice(&content).unwrap_or_else(|error| {
            // The person may have turned telemetry off, so off is the only safe guess.
            tracing::warn!(%error, "telemetry settings are damaged, telemetry stays off");
            choice(false)
        })
    }
}

/// Records events and sends them, unless the person turned telemetry off.
///
/// Clones share everything.
#[derive(Debug, Clone)]
pub struct Telemetry {
    shared: Arc<Shared>,
    plugin_id: Option<PluginId>,
}

#[derive(Debug)]
struct Shared {
    config: TelemetryConfig,
    run_id: String,
    choice: Mutex<Choice>,
    spool: TelemetrySpool,
    #[cfg(feature = "telemetry-http")]
    upload: std::sync::OnceLock<adjkit_sched::TaskHandle>,
    /// Stops a running upload.
    #[cfg(feature = "telemetry-http")]
    turned_off: tokio::sync::Notify,
}

impl Telemetry {
    /// Reads the choice of the person and the events that wait since the last run.
    ///
    /// # Errors
    ///
    /// Returns an error if the application id, its version, or the address of the server cannot
    /// be used.
    pub fn open(config: TelemetryConfig) -> Result<Self, TelemetryError> {
        if !is_slug(&config.app_id) {
            return Err(TelemetryError::InvalidField("app_id"));
        }
        if !event::is_version(&config.app_version) {
            return Err(TelemetryError::InvalidField("app_version"));
        }
        if let Some(endpoint) = &config.endpoint
            && !is_secure_url(endpoint)
        {
            return Err(TelemetryError::InsecureEndpoint);
        }
        let choice = Choice::load(&choice_path(&config), config.on_by_default);
        let path = config.dir.join("waiting.jsonl");
        let spool = TelemetrySpool::open(path, config.limits, &config.schema, &config.redaction);
        if !choice.enabled
            && let Err(error) = spool.clear()
        {
            tracing::warn!(%error, "cannot delete old telemetry events");
        }
        Ok(Self {
            shared: Arc::new(Shared {
                config,
                run_id: random_id(),
                choice: Mutex::new(choice),
                spool,
                #[cfg(feature = "telemetry-http")]
                upload: std::sync::OnceLock::new(),
                #[cfg(feature = "telemetry-http")]
                turned_off: tokio::sync::Notify::new(),
            }),
            plugin_id: None,
        })
    }

    /// Returns a handle that marks its events as coming from a plugin.
    #[must_use]
    pub fn for_plugin(&self, plugin_id: PluginId) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            plugin_id: Some(plugin_id),
        }
    }

    /// Records an event if telemetry is active.
    ///
    /// Never fails: a refused event is logged as a warning, because telemetry must not get in
    /// the way of the application.
    pub fn record(&self, event_kind: &str, payload: impl Serialize) {
        if let Err(error) = self.try_record(event_kind, payload) {
            tracing::warn!(event_kind, %error, "telemetry event was not recorded");
        }
    }

    /// Records an event if telemetry is active, and says what is wrong with it otherwise.
    ///
    /// Use this in tests, to make sure that events fit the schema.
    ///
    /// # Errors
    ///
    /// Returns a [`TelemetryError`] if the event is refused or cannot be stored.
    pub fn try_record(
        &self,
        event_kind: &str,
        payload: impl Serialize,
    ) -> Result<(), TelemetryError> {
        let config = &self.shared.config;
        if !self.is_active() {
            return Ok(());
        }
        let payload = match serde_json::to_value(payload) {
            Ok(Value::Object(payload)) => payload,
            Ok(_) => return Err(TelemetryError::InvalidPayload("wrong type".to_owned())),
            Err(error) => return Err(TelemetryError::InvalidPayload(error.to_string())),
        };
        let event = TelemetryEvent {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            event_id: random_id(),
            run_id: self.shared.run_id.clone(),
            observed_day: utc_today(),
            app_id: config.app_id.clone(),
            app_version: config.app_version.clone(),
            plugin_id: self.plugin_id.clone(),
            event_kind: event_kind.to_owned(),
            payload,
        };
        let line = event.check(&config.schema, &config.redaction)?;
        {
            // Keeps the lock while writing, so that nothing is left behind when the person turns
            // telemetry off at the same moment.
            let choice = lock(&self.shared.choice);
            if !choice.enabled {
                return Ok(());
            }
            self.shared.spool.push(&event, line)?;
        }
        #[cfg(feature = "telemetry-http")]
        self.wake_uploads();
        Ok(())
    }

    /// Returns whether events are recorded and sent.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.obstacle().is_none() && lock(&self.shared.choice).enabled
    }

    fn obstacle(&self) -> Option<TelemetryObstacle> {
        let config = &self.shared.config;
        if config.forced_off {
            Some(TelemetryObstacle::ForcedOff)
        } else if config.endpoint.is_none() {
            Some(TelemetryObstacle::NoEndpoint)
        } else {
            None
        }
    }

    /// Returns what a settings page needs to show.
    #[must_use]
    pub fn status(&self) -> TelemetryStatus {
        let choice = *lock(&self.shared.choice);
        TelemetryStatus {
            enabled: choice.enabled,
            obstacle: self.obstacle(),
            notice_dismissed: choice.notice_dismissed,
            waiting_events: self.shared.spool.len(),
        }
    }

    /// Returns up to `max` events that were not sent yet, to show people what they contain.
    #[must_use]
    pub fn waiting(&self, max: usize) -> Vec<TelemetryEvent> {
        self.shared.spool.peek(max)
    }

    /// Turns telemetry on or off for good. Off also deletes all waiting events and stops an
    /// upload that is running.
    ///
    /// # Errors
    ///
    /// Returns an error if the choice cannot be stored. It is respected until the application
    /// ends even then.
    pub fn set_enabled(&self, enabled: bool) -> Result<(), TelemetryError> {
        self.change(|choice| choice.enabled = enabled)
    }

    /// Remembers that the person has seen the notice about telemetry.
    ///
    /// # Errors
    ///
    /// Returns an error if this cannot be stored.
    pub fn dismiss_notice(&self) -> Result<(), TelemetryError> {
        self.change(|choice| choice.notice_dismissed = true)
    }

    fn change(&self, change: impl FnOnce(&mut Choice)) -> Result<(), TelemetryError> {
        let mut choice = lock(&self.shared.choice);
        change(&mut choice);
        let cleared = if choice.enabled {
            Ok(())
        } else {
            #[cfg(feature = "telemetry-http")]
            self.shared.turned_off.notify_waiters();
            self.shared.spool.clear()
        };
        let content = serde_json::to_vec_pretty(&*choice)
            .map_err(|error| TelemetryError::Io(io::Error::other(error)))?;
        // The choice matters more, so it is stored even if the events cannot be deleted.
        write_private_bytes_atomic(&choice_path(&self.shared.config), &content)?;
        Ok(cleared?)
    }
}

fn choice_path(config: &TelemetryConfig) -> PathBuf {
    config.dir.join("settings.json")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::telemetry::event::tests::schema;

    fn config(dir: &Path) -> TelemetryConfig {
        TelemetryConfig::new("sample-app", "1.0.0", dir, schema())
            .with_endpoint(" https://telemetry.example.com/ ")
    }

    fn open(config: TelemetryConfig) -> Telemetry {
        Telemetry::open(config).expect("valid config")
    }

    #[test]
    fn events_carry_the_day_and_random_ids_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let telemetry = open(config(dir.path()));
        telemetry.record("search_finished", json!({ "elapsed_ms": 5 }));
        let plugin = telemetry.for_plugin("example-plugin".parse().expect("valid id"));
        plugin.record("search_finished", json!({ "elapsed_ms": 6 }));

        let events = telemetry.waiting(10);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].run_id, events[1].run_id);
        assert_ne!(events[0].event_id, events[1].event_id);
        assert_eq!(events[0].observed_day, utc_today());
        assert_eq!(events[0].plugin_id, None);
        assert_eq!(
            events[1].plugin_id.as_ref().unwrap().as_str(),
            "example-plugin"
        );

        let next_run = open(config(dir.path()));
        next_run.record("search_finished", json!({}));
        let events = next_run.waiting(10);
        assert_eq!(events.len(), 3, "earlier events still wait");
        assert_ne!(events[0].run_id, events[2].run_id);
    }

    #[test]
    fn refused_events_do_not_disturb_the_application() {
        let dir = tempfile::tempdir().expect("tempdir");
        let telemetry = open(config(dir.path()));
        telemetry.record("unknown", json!({}));
        telemetry.record("search_finished", json!({ "note": "token=abcdef123456" }));
        telemetry.record("search_finished", "not an object");
        assert_eq!(telemetry.status().waiting_events, 0);
        assert!(matches!(
            telemetry.try_record("unknown", json!({})),
            Err(TelemetryError::Schema(SchemaError::UnknownEvent(_)))
        ));
        assert!(matches!(
            telemetry.try_record("search_finished", [1]),
            Err(TelemetryError::InvalidPayload(_))
        ));
    }

    #[test]
    fn turning_it_off_deletes_waiting_events_and_lasts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let telemetry = open(config(dir.path()));
        assert!(telemetry.status().enabled && telemetry.is_active());
        telemetry.record("search_finished", json!({}));
        telemetry.dismiss_notice().expect("store");
        assert_eq!(telemetry.status().waiting_events, 1);

        telemetry.set_enabled(false).expect("store");
        telemetry.record("search_finished", json!({}));
        assert_eq!(telemetry.status().waiting_events, 0);
        assert!(!dir.path().join("telemetry/waiting.jsonl").exists());

        let next_run = open(config(dir.path()));
        let status = next_run.status();
        assert!(!status.enabled && !next_run.is_active() && status.notice_dismissed);
        next_run.set_enabled(true).expect("store");
        next_run.record("search_finished", json!({}));
        assert_eq!(next_run.status().waiting_events, 1);
    }

    #[test]
    fn it_stays_off_when_the_choice_is_unreadable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let telemetry = open(config(dir.path()));
        telemetry.record("search_finished", json!({}));
        fs::write(dir.path().join("telemetry/settings.json"), "{ \"enab").expect("write");
        let status = open(config(dir.path())).status();
        assert!(!status.enabled);
        assert_eq!(status.waiting_events, 0);
    }

    #[test]
    fn nothing_is_recorded_without_a_server_or_when_forced_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let no_endpoint = config(dir.path()).with_endpoint(" ");
        let forced_off = TelemetryConfig {
            forced_off: true,
            ..config(dir.path())
        };
        let off_by_default = TelemetryConfig {
            on_by_default: false,
            ..config(dir.path())
        };
        for (config, obstacle) in [
            (no_endpoint, Some(TelemetryObstacle::NoEndpoint)),
            (forced_off, Some(TelemetryObstacle::ForcedOff)),
            (off_by_default, None),
        ] {
            let telemetry = open(config);
            telemetry.record("search_finished", json!({}));
            let status = telemetry.status();
            assert_eq!((status.obstacle, status.waiting_events), (obstacle, 0));
            assert!(!telemetry.is_active());
        }
    }

    #[test]
    fn bad_settings_are_found_at_the_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (app_id, app_version) in [("Sample App", "1.0.0"), ("sample-app", "")] {
            let config = TelemetryConfig::new(app_id, app_version, dir.path(), schema());
            assert!(matches!(
                Telemetry::open(config),
                Err(TelemetryError::InvalidField(_))
            ));
        }
        for endpoint in ["http://telemetry.example.com", "telemetry.example.com"] {
            let config = config(dir.path()).with_endpoint(endpoint);
            assert!(matches!(
                Telemetry::open(config),
                Err(TelemetryError::InsecureEndpoint)
            ));
        }
    }
}
