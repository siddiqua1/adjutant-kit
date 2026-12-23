//! Which events an application may send, field by field.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Names of the fields of an event or object, with the rule for each value.
pub type Fields = BTreeMap<String, FieldRule>;

/// Lists every event an application may send and what each field may contain.
///
/// Anything that is not listed is refused, so private data cannot slip into an event by
/// accident. The client checks events before it stores them, and the server checks them again.
/// Both can read the schema from the same JSON file:
///
/// ```
/// use adjkit_obs::telemetry::{FieldRule, TelemetrySchema};
///
/// let schema = TelemetrySchema::new().event(
///     "search_finished",
///     [
///         ("elapsed_ms", FieldRule::Integer),
///         ("mode", FieldRule::one_of(["fast", "exact"])),
///         ("option_ids", FieldRule::list(FieldRule::Integer, 50)),
///     ],
/// );
/// let same: TelemetrySchema = serde_json::from_str(
///     r#"{
///         "search_finished": {
///             "elapsed_ms": "integer",
///             "mode": { "one_of": ["fast", "exact"] },
///             "option_ids": { "list": { "of": "integer", "max_items": 50 } }
///         }
///     }"#,
/// )
/// .expect("valid schema");
/// assert_eq!(schema, same);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TelemetrySchema {
    events: BTreeMap<String, Fields>,
}

/// What a field may contain. Every field may also be left out or `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldRule {
    /// `true` or `false`.
    Bool,
    /// A whole number.
    Integer,
    /// Any number.
    Number,
    /// One of these words.
    OneOf(Vec<String>),
    /// A short text on one line, such as a version. Never use it for something people typed.
    Text {
        /// Longest text that is allowed.
        max_chars: usize,
    },
    /// Several values of the same kind.
    List {
        /// Rule for each value.
        of: Box<Self>,
        /// Most values that are allowed.
        max_items: usize,
    },
    /// A group of fields.
    Object(Fields),
}

/// Why an event does not fit the [`TelemetrySchema`]. Names the field, never its value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchemaError {
    /// The schema has no event with this name.
    #[error("unknown event `{0}`")]
    UnknownEvent(String),
    /// The event has a field that the schema does not list.
    #[error("unknown field `{0}`")]
    UnknownField(String),
    /// The value of a field breaks its rule.
    #[error("field `{field}` is not {expected}")]
    InvalidValue {
        /// Path of the field, such as `hardware.os`.
        field: String,
        /// What the schema asks for.
        expected: String,
    },
}

impl TelemetrySchema {
    /// Creates a schema that allows nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            events: BTreeMap::new(),
        }
    }

    /// Allows an event with these fields.
    #[must_use]
    pub fn event<Name: Into<String>>(
        mut self,
        kind: impl Into<String>,
        fields: impl IntoIterator<Item = (Name, FieldRule)>,
    ) -> Self {
        self.events.insert(kind.into(), named(fields));
        self
    }

    /// Checks the payload of an event.
    ///
    /// # Errors
    ///
    /// Returns a [`SchemaError`] for the first problem.
    pub fn check(&self, kind: &str, payload: &Map<String, Value>) -> Result<(), SchemaError> {
        let fields = self
            .events
            .get(kind)
            .ok_or_else(|| SchemaError::UnknownEvent(kind.to_owned()))?;
        check_fields(fields, payload, "")
    }
}

impl FieldRule {
    /// Allows one of these words.
    #[must_use]
    pub fn one_of<Word: Into<String>>(words: impl IntoIterator<Item = Word>) -> Self {
        Self::OneOf(words.into_iter().map(Into::into).collect())
    }

    /// Allows a short text on one line.
    #[must_use]
    pub const fn text(max_chars: usize) -> Self {
        Self::Text { max_chars }
    }

    /// Allows several values of the same kind.
    #[must_use]
    pub fn list(of: Self, max_items: usize) -> Self {
        Self::List {
            of: Box::new(of),
            max_items,
        }
    }

    /// Allows a group of fields.
    #[must_use]
    pub fn object<Name: Into<String>>(fields: impl IntoIterator<Item = (Name, Self)>) -> Self {
        Self::Object(named(fields))
    }

    fn check(&self, value: &Value, path: &str) -> Result<(), SchemaError> {
        let is_valid = match (self, value) {
            (Self::Bool, Value::Bool(_)) | (Self::Number, Value::Number(_)) => true,
            (Self::Integer, Value::Number(number)) => number.is_i64() || number.is_u64(),
            (Self::OneOf(words), Value::String(word)) => words.contains(word),
            (Self::Text { max_chars }, Value::String(text)) => {
                text.chars().count() <= *max_chars && !text.contains(char::is_control)
            }
            (Self::List { of, max_items }, Value::Array(items)) if items.len() <= *max_items => {
                return items.iter().try_for_each(|item| of.check(item, path));
            }
            (Self::Object(fields), Value::Object(object)) => {
                return check_fields(fields, object, path);
            }
            _ => false,
        };
        if is_valid {
            return Ok(());
        }
        Err(SchemaError::InvalidValue {
            field: path.to_owned(),
            expected: self.description(),
        })
    }

    fn description(&self) -> String {
        match self {
            Self::Bool => "true or false".to_owned(),
            Self::Integer => "a whole number".to_owned(),
            Self::Number => "a number".to_owned(),
            Self::OneOf(words) => format!("one of: {}", words.join(", ")),
            Self::Text { max_chars } => {
                format!("one line of text with at most {max_chars} characters")
            }
            Self::List { max_items, .. } => format!("a list with at most {max_items} values"),
            Self::Object(_) => "a group of fields".to_owned(),
        }
    }
}

fn named<Name: Into<String>>(fields: impl IntoIterator<Item = (Name, FieldRule)>) -> Fields {
    fields
        .into_iter()
        .map(|(name, rule)| (name.into(), rule))
        .collect()
}

fn check_fields(
    fields: &Fields,
    values: &Map<String, Value>,
    parent: &str,
) -> Result<(), SchemaError> {
    for (name, value) in values {
        let path = if parent.is_empty() {
            name.clone()
        } else {
            format!("{parent}.{name}")
        };
        let Some(rule) = fields.get(name) else {
            return Err(SchemaError::UnknownField(path));
        };
        // This is how an empty `Option` in a struct is written.
        if !value.is_null() {
            rule.check(value, &path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> TelemetrySchema {
        TelemetrySchema::new().event(
            "search_finished",
            [
                ("elapsed_ms", FieldRule::Integer),
                ("rate", FieldRule::Number),
                ("gpu", FieldRule::Bool),
                ("mode", FieldRule::one_of(["fast", "exact"])),
                ("version", FieldRule::text(8)),
                ("ids", FieldRule::list(FieldRule::Integer, 2)),
                (
                    "machine",
                    FieldRule::object([("os", FieldRule::one_of(["linux"]))]),
                ),
            ],
        )
    }

    fn check(payload: Value) -> Result<(), String> {
        let Value::Object(payload) = payload else {
            panic!("payloads are objects");
        };
        schema()
            .check("search_finished", &payload)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn accepts_what_is_listed() {
        for payload in [
            json!({}),
            json!({
                "elapsed_ms": 12, "rate": 1.5, "gpu": true, "mode": "fast", "version": "1.2.3",
                "ids": [1, 2], "machine": { "os": "linux" },
            }),
            json!({ "elapsed_ms": u64::MAX, "rate": 3, "ids": [], "machine": {} }),
            json!({ "elapsed_ms": null, "ids": null, "machine": { "os": null } }),
        ] {
            assert_eq!(check(payload.clone()), Ok(()), "{payload}");
        }
    }

    #[test]
    fn refuses_everything_else_and_never_repeats_values() {
        for (payload, expected) in [
            (json!({ "name": "secret" }), "unknown field `name`"),
            (
                json!({ "machine": { "user": "secret" } }),
                "unknown field `machine.user`",
            ),
            (
                json!({ "machine": { "os": "secret" } }),
                "field `machine.os` is not one of: linux",
            ),
            (
                json!({ "elapsed_ms": 1.5 }),
                "field `elapsed_ms` is not a whole number",
            ),
            (
                json!({ "ids": [1, null] }),
                "field `ids` is not a whole number",
            ),
            (json!({ "name": null }), "unknown field `name`"),
            (
                json!({ "gpu": "secret" }),
                "field `gpu` is not true or false",
            ),
            (json!({ "rate": "secret" }), "field `rate` is not a number"),
            (
                json!({ "mode": "secret" }),
                "field `mode` is not one of: fast, exact",
            ),
            (
                json!({ "version": "secret-secret" }),
                "field `version` is not one line of text with at most 8 characters",
            ),
            (
                json!({ "version": "a\nb" }),
                "field `version` is not one line of text with at most 8 characters",
            ),
            (
                json!({ "ids": [1, 2, 3] }),
                "field `ids` is not a list with at most 2 values",
            ),
            (
                json!({ "ids": [1, "secret"] }),
                "field `ids` is not a whole number",
            ),
            (
                json!({ "machine": [] }),
                "field `machine` is not a group of fields",
            ),
        ] {
            assert_eq!(check(payload), Err(expected.to_owned()));
        }
        assert_eq!(
            schema().check("other", &Map::new()),
            Err(SchemaError::UnknownEvent("other".to_owned()))
        );
    }
}
