//! One telemetry event and the checks it has to pass.

use adjkit_core::identity::{PluginId, is_slug};
use adjkit_core::redact::RedactionPolicy;
use adjkit_core::time::parse_rfc3339_epoch_secs;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{TelemetryError, TelemetrySchema};

/// Version of the event format.
pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;
/// Largest event, written as JSON, that is accepted.
pub const MAX_EVENT_BYTES: usize = 16 * 1024;

const RANDOM_ID_LEN: usize = 32;
const MAX_VERSION_LEN: usize = 64;

/// Something that happened in an application, without anything about who uses it.
///
/// The only time is the day, and the only identifiers are random ones that change with every
/// start of the application. Two events can be linked to the same run but not to a person or
/// computer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryEvent {
    /// Always [`TELEMETRY_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Random id of this event, so that a repeated upload is not counted twice.
    pub event_id: String,
    /// Random id of this run of the application.
    pub run_id: String,
    /// Day in UTC, as `YYYY-MM-DD`.
    pub observed_day: String,
    /// Application that sent the event.
    pub app_id: String,
    /// Version of the application.
    pub app_version: String,
    /// Plugin that the event is about, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<PluginId>,
    /// Name of the event in the [`TelemetrySchema`].
    pub event_kind: String,
    /// Fields that the [`TelemetrySchema`] lists for this event.
    #[serde(default)]
    pub payload: Map<String, Value>,
}

impl TelemetryEvent {
    /// Checks the event and returns it as one line of JSON.
    ///
    /// Clients call this before they store an event, servers before they accept one.
    ///
    /// # Errors
    ///
    /// Returns a [`TelemetryError`] if the event is malformed or too large, does not fit
    /// `schema`, or contains something that `policy` considers private.
    pub fn check(
        &self,
        schema: &TelemetrySchema,
        policy: &RedactionPolicy,
    ) -> Result<String, TelemetryError> {
        let is_random_id =
            |id: &str| id.len() == RANDOM_ID_LEN && id.bytes().all(|byte| byte.is_ascii_hexdigit());
        let checks = [
            (
                "schema_version",
                self.schema_version == TELEMETRY_SCHEMA_VERSION,
            ),
            ("event_id", is_random_id(&self.event_id)),
            ("run_id", is_random_id(&self.run_id)),
            ("observed_day", is_day(&self.observed_day)),
            ("app_id", is_slug(&self.app_id)),
            ("app_version", is_version(&self.app_version)),
        ];
        if let Some((field, _)) = checks.iter().find(|(_, is_valid)| !is_valid) {
            return Err(TelemetryError::InvalidField(field));
        }
        schema.check(&self.event_kind, &self.payload)?;

        let line = serde_json::to_string(self)
            .map_err(|error| TelemetryError::InvalidPayload(error.to_string()))?;
        if line.len() > MAX_EVENT_BYTES {
            return Err(TelemetryError::EventTooLarge(line.len()));
        }
        policy.scan_for_violations("telemetry event", line.as_bytes())?;
        Ok(line)
    }
}

fn is_day(text: &str) -> bool {
    text.len() == "YYYY-MM-DD".len()
        && parse_rfc3339_epoch_secs(&format!("{text}T00:00:00Z")).is_some()
}

pub(super) fn is_version(text: &str) -> bool {
    (1..=MAX_VERSION_LEN).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+-_".contains(&byte))
}

#[cfg(test)]
pub(super) mod tests {
    use adjkit_core::identity::random_id;
    use serde_json::json;

    use super::*;
    use crate::telemetry::FieldRule;

    pub(crate) fn schema() -> TelemetrySchema {
        TelemetrySchema::new().event(
            "search_finished",
            [
                ("elapsed_ms", FieldRule::Integer),
                ("note", FieldRule::text(20_000)),
            ],
        )
    }

    pub(crate) fn event(payload: Value) -> TelemetryEvent {
        let Value::Object(payload) = payload else {
            panic!("payloads are objects");
        };
        TelemetryEvent {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            event_id: random_id(),
            run_id: random_id(),
            observed_day: "2026-02-28".to_owned(),
            app_id: "sample-app".to_owned(),
            app_version: "1.2.3-beta+4".to_owned(),
            plugin_id: Some("example-plugin".parse().expect("valid id")),
            event_kind: "search_finished".to_owned(),
            payload,
        }
    }

    fn check(event: &TelemetryEvent) -> Result<String, String> {
        event
            .check(&schema(), &RedactionPolicy::standard())
            .map_err(|error| error.to_string())
    }

    #[test]
    fn valid_events_become_one_line_of_json() {
        let event = event(json!({ "elapsed_ms": 12 }));
        let line = check(&event).expect("valid");
        assert!(!line.contains('\n'));
        assert_eq!(
            serde_json::from_str::<TelemetryEvent>(&line).unwrap(),
            event
        );
    }

    #[test]
    fn malformed_events_are_refused() {
        type Change = fn(&mut TelemetryEvent);
        let changes: [(&str, Change); 9] = [
            ("schema_version", |event| event.schema_version = 2),
            ("event_id", |event| event.event_id = "1".to_owned()),
            ("run_id", |event| event.run_id = "g".repeat(32)),
            ("observed_day", |event| {
                "2026-02-29".clone_into(&mut event.observed_day);
            }),
            ("observed_day", |event| {
                "today".clone_into(&mut event.observed_day);
            }),
            ("app_id", |event| "../sample".clone_into(&mut event.app_id)),
            ("app_version", |event| event.app_version.clear()),
            ("app_version", |event| {
                "1 of 2".clone_into(&mut event.app_version);
            }),
            ("unknown event `other`", |event| {
                "other".clone_into(&mut event.event_kind);
            }),
        ];
        for (expected, change) in changes {
            let mut event = event(json!({}));
            change(&mut event);
            let error = check(&event).expect_err(expected);
            assert!(error.contains(expected), "{error}");
        }
        let unknown = check(&event(json!({ "user": "someone" }))).unwrap_err();
        assert!(unknown.contains("unknown field `user`"), "{unknown}");
        let large = check(&event(json!({ "note": "x".repeat(MAX_EVENT_BYTES) }))).unwrap_err();
        assert!(large.contains("too large"), "{large}");
        let extra = r#"{ "schema_version": 1, "computer": "x" }"#;
        assert!(serde_json::from_str::<TelemetryEvent>(extra).is_err());
    }

    #[test]
    fn private_text_is_refused_even_in_allowed_fields() {
        for note in [
            "Bearer abcdef123456",
            r"C:\Users\someone\file.txt",
            "/home/someone/file.txt",
            "password=hunter22",
        ] {
            let error = check(&event(json!({ "note": note }))).expect_err(note);
            assert!(error.contains("private"), "{error}");
        }
    }
}
