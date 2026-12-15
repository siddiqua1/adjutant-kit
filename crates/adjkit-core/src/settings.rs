//! Domain-agnostic settings schema, validation, override resolution, and storage.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::identity::PluginId;

/// Scope that owns a setting: either global or a specific plugin.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "scope", content = "plugin_id", rename_all = "snake_case")]
pub enum SettingScope {
    /// Application-wide setting.
    Global,
    /// Setting scoped to a single plugin.
    Plugin(PluginId),
}

/// Presentation tier for a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingTier {
    /// Everyday setting shown by default.
    Basic,
    /// Advanced setting requiring an explanation.
    Advanced,
}

/// One selectable option for an enum setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingOption {
    /// Stable option value stored in settings.
    pub value: String,
    /// Human-readable option label.
    pub label: String,
    /// Longer description of the option.
    pub description: String,
}

/// Kind and constraints of a setting value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SettingKind {
    /// Boolean toggle.
    Bool,
    /// Signed integer with optional inclusive bounds.
    Integer {
        /// Minimum accepted value.
        min: Option<i64>,
        /// Maximum accepted value.
        max: Option<i64>,
    },
    /// Floating-point number with optional inclusive bounds.
    Float {
        /// Minimum accepted value.
        min: Option<f64>,
        /// Maximum accepted value.
        max: Option<f64>,
    },
    /// String with an optional maximum character length.
    String {
        /// Maximum accepted character count.
        max_len: Option<usize>,
    },
    /// One of a fixed list of options.
    Enum(Vec<SettingOption>),
    /// Filesystem path.
    Path,
}

/// Concrete settings value.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum SettingValue {
    /// Boolean value.
    Bool(bool),
    /// Signed integer value.
    Integer(i64),
    /// Finite floating-point value.
    Float(f64),
    /// String value.
    String(String),
    /// Filesystem path value.
    Path(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
enum SettingValueRepr {
    Bool(bool),
    Integer(i64),
    Float(f64),
    String(String),
    Path(PathBuf),
}

impl<'de> Deserialize<'de> for SettingValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error as _;

        let repr = SettingValueRepr::deserialize(deserializer)?;
        match repr {
            SettingValueRepr::Bool(value) => Ok(Self::Bool(value)),
            SettingValueRepr::Integer(value) => Ok(Self::Integer(value)),
            SettingValueRepr::Float(value) => {
                if value.is_finite() {
                    Ok(Self::Float(value))
                } else {
                    Err(D::Error::custom("float setting value must be finite"))
                }
            }
            SettingValueRepr::String(value) => Ok(Self::String(value)),
            SettingValueRepr::Path(value) => Ok(Self::Path(value)),
        }
    }
}

impl SettingValue {
    /// Human-readable type name used in [`SettingError::TypeMismatch`].
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Integer(_) => "integer",
            Self::Float(_) => "float",
            Self::String(_) => "string",
            Self::Path(_) => "path",
        }
    }
}

/// Metadata describing a single configurable setting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingDescriptor {
    /// Unique key within the descriptor's scope.
    pub key: String,
    /// Scope that owns the setting.
    pub scope: SettingScope,
    /// Presentation tier.
    pub tier: SettingTier,
    /// Short display label.
    pub label: String,
    /// Brief summary of the setting.
    pub summary: String,
    /// Longer explanation; required for advanced settings.
    pub explanation: String,
    /// Kind and constraints for values.
    pub kind: SettingKind,
    /// Default value used when no override exists.
    pub default: SettingValue,
    /// Whether changing this setting requires a restart.
    pub requires_restart: bool,
}

/// Errors produced by settings registration, validation, resolution, and storage.
#[derive(Debug, Error)]
pub enum SettingError {
    /// A descriptor with the same scope and key is already registered.
    #[error("duplicate setting `{key}` in scope {scope:?}")]
    DuplicateKey {
        /// Scope of the duplicate setting.
        scope: SettingScope,
        /// Duplicate key.
        key: String,
    },
    /// No descriptor is registered for the scope and key.
    #[error("unknown setting `{key}` in scope {scope:?}")]
    UnknownKey {
        /// Requested scope.
        scope: SettingScope,
        /// Requested key.
        key: String,
    },
    /// Value type does not match the descriptor kind.
    #[error("setting `{key}` expects type {expected}")]
    TypeMismatch {
        /// Setting key.
        key: String,
        /// Expected type name.
        expected: &'static str,
    },
    /// Value violates a constraint of the descriptor kind.
    #[error("setting `{key}` is out of range: {detail}")]
    OutOfRange {
        /// Setting key.
        key: String,
        /// Description of the violated bound.
        detail: String,
    },
    /// Value is not one of the allowed enum options.
    #[error("setting `{key}` has invalid option `{value}`")]
    InvalidOption {
        /// Setting key.
        key: String,
        /// Rejected value.
        value: String,
    },
    /// Descriptor metadata or default value is invalid.
    #[error("invalid descriptor for setting `{key}`: {reason}")]
    InvalidDescriptor {
        /// Setting key.
        key: String,
        /// Reason the descriptor was rejected.
        reason: String,
    },
    /// Underlying storage failure.
    #[error("settings storage error: {0}")]
    Io(String),
}

/// Persisted setting overrides, separated by global and plugin scope.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SettingsValues {
    /// Global overrides keyed by setting key.
    #[serde(default)]
    pub global: BTreeMap<String, SettingValue>,
    /// Plugin overrides keyed by plugin identifier and setting key.
    #[serde(default)]
    pub plugins: BTreeMap<PluginId, BTreeMap<String, SettingValue>>,
}

impl SettingsValues {
    /// Look up a value in the requested scope.
    #[must_use]
    pub fn get(&self, scope: &SettingScope, key: &str) -> Option<&SettingValue> {
        match scope {
            SettingScope::Global => self.global.get(key),
            SettingScope::Plugin(plugin_id) => self
                .plugins
                .get(plugin_id)
                .and_then(|values| values.get(key)),
        }
    }

    /// Insert or replace a value in the requested scope.
    pub fn set(&mut self, scope: SettingScope, key: impl Into<String>, value: SettingValue) {
        let key = key.into();
        match scope {
            SettingScope::Global => {
                self.global.insert(key, value);
            }
            SettingScope::Plugin(plugin_id) => {
                self.plugins
                    .entry(plugin_id)
                    .or_default()
                    .insert(key, value);
            }
        }
    }

    /// Remove and return a value from the requested scope.
    pub fn remove(&mut self, scope: &SettingScope, key: &str) -> Option<SettingValue> {
        match scope {
            SettingScope::Global => self.global.remove(key),
            SettingScope::Plugin(plugin_id) => {
                let removed = self
                    .plugins
                    .get_mut(plugin_id)
                    .and_then(|values| values.remove(key));
                if removed.is_some() && self.plugins.get(plugin_id).is_some_and(BTreeMap::is_empty)
                {
                    self.plugins.remove(plugin_id);
                }
                removed
            }
        }
    }
}

/// Snapshot of registered descriptors paired with effective resolved values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsSnapshot {
    /// All registered descriptors in deterministic order.
    pub descriptors: Vec<SettingDescriptor>,
    /// Effective values for every registered descriptor.
    pub values: SettingsValues,
}

/// Registry of setting descriptors with validation and resolution helpers.
#[derive(Debug, Clone, Default)]
pub struct SettingsRegistry {
    descriptors: BTreeMap<SettingScope, BTreeMap<String, SettingDescriptor>>,
}

impl SettingsRegistry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a descriptor after validating its metadata and default value.
    pub fn register(&mut self, descriptor: SettingDescriptor) -> Result<(), SettingError> {
        validate_descriptor_shape(&descriptor)?;

        if self
            .descriptors
            .get(&descriptor.scope)
            .is_some_and(|scope_map| scope_map.contains_key(&descriptor.key))
        {
            return Err(SettingError::DuplicateKey {
                scope: descriptor.scope,
                key: descriptor.key,
            });
        }

        self.descriptors
            .entry(descriptor.scope.clone())
            .or_default()
            .insert(descriptor.key.clone(), descriptor);
        Ok(())
    }

    /// List descriptors filtered by optional scope and tier.
    #[must_use]
    pub fn list(
        &self,
        scope: Option<&SettingScope>,
        tier: Option<SettingTier>,
    ) -> Vec<&SettingDescriptor> {
        let mut result = Vec::new();
        for (stored_scope, scope_map) in &self.descriptors {
            if scope.is_some_and(|filter| filter != stored_scope) {
                continue;
            }
            for descriptor in scope_map.values() {
                if tier.is_some_and(|filter| filter != descriptor.tier) {
                    continue;
                }
                result.push(descriptor);
            }
        }
        result
    }

    /// Look up a descriptor by scope and key.
    #[must_use]
    pub fn get(&self, scope: &SettingScope, key: &str) -> Option<&SettingDescriptor> {
        self.descriptors
            .get(scope)
            .and_then(|scope_map| scope_map.get(key))
    }

    /// Validate a value against the descriptor registered for the scope and key.
    pub fn validate_value(
        &self,
        scope: &SettingScope,
        key: &str,
        value: &SettingValue,
    ) -> Result<(), SettingError> {
        let descriptor = self
            .get(scope, key)
            .ok_or_else(|| SettingError::UnknownKey {
                scope: scope.clone(),
                key: key.to_owned(),
            })?;
        validate_against_descriptor(descriptor, value)
    }

    /// Resolve the effective value: a validated override if present, else the default.
    pub fn resolve(
        &self,
        scope: &SettingScope,
        key: &str,
        overrides: &SettingsValues,
    ) -> Result<SettingValue, SettingError> {
        let descriptor = self
            .get(scope, key)
            .ok_or_else(|| SettingError::UnknownKey {
                scope: scope.clone(),
                key: key.to_owned(),
            })?;
        if let Some(value) = overrides.get(scope, key) {
            validate_against_descriptor(descriptor, value)?;
            return Ok(value.clone());
        }
        Ok(descriptor.default.clone())
    }

    /// Build a snapshot of all descriptors and their effective resolved values.
    #[must_use]
    pub fn snapshot(&self, overrides: &SettingsValues) -> SettingsSnapshot {
        let mut descriptors = Vec::new();
        let mut values = SettingsValues::default();
        for scope_map in self.descriptors.values() {
            for descriptor in scope_map.values() {
                let resolved = self
                    .resolve(&descriptor.scope, &descriptor.key, overrides)
                    .unwrap_or_else(|_| descriptor.default.clone());
                values.set(descriptor.scope.clone(), descriptor.key.clone(), resolved);
                descriptors.push(descriptor.clone());
            }
        }
        SettingsSnapshot {
            descriptors,
            values,
        }
    }

    /// Create a typed view over global settings resolved with the given overrides.
    #[must_use]
    pub fn global_view<'a>(&'a self, overrides: &'a SettingsValues) -> GlobalSettingsView<'a> {
        GlobalSettingsView {
            registry: self,
            overrides,
        }
    }
}

/// Typed read access to resolved global settings.
#[derive(Debug, Clone, Copy)]
pub struct GlobalSettingsView<'a> {
    registry: &'a SettingsRegistry,
    overrides: &'a SettingsValues,
}

impl GlobalSettingsView<'_> {
    /// Resolve a global setting by key.
    pub fn get(&self, key: &str) -> Result<SettingValue, SettingError> {
        self.registry
            .resolve(&SettingScope::Global, key, self.overrides)
    }

    /// Resolve a global setting as a boolean.
    pub fn get_bool(&self, key: &str) -> Result<bool, SettingError> {
        match self.get(key)? {
            SettingValue::Bool(value) => Ok(value),
            _ => Err(SettingError::TypeMismatch {
                key: key.to_owned(),
                expected: "bool",
            }),
        }
    }

    /// Resolve a global setting as an integer.
    pub fn get_i64(&self, key: &str) -> Result<i64, SettingError> {
        match self.get(key)? {
            SettingValue::Integer(value) => Ok(value),
            _ => Err(SettingError::TypeMismatch {
                key: key.to_owned(),
                expected: "integer",
            }),
        }
    }

    /// Resolve a global setting as a float.
    pub fn get_f64(&self, key: &str) -> Result<f64, SettingError> {
        match self.get(key)? {
            SettingValue::Float(value) => Ok(value),
            _ => Err(SettingError::TypeMismatch {
                key: key.to_owned(),
                expected: "float",
            }),
        }
    }

    /// Resolve a global setting as a string slice.
    pub fn get_string(&self, key: &str) -> Result<String, SettingError> {
        match self.get(key)? {
            SettingValue::String(value) => Ok(value),
            _ => Err(SettingError::TypeMismatch {
                key: key.to_owned(),
                expected: "string",
            }),
        }
    }

    /// Resolve a global setting as a filesystem path.
    pub fn get_path(&self, key: &str) -> Result<PathBuf, SettingError> {
        match self.get(key)? {
            SettingValue::Path(value) => Ok(value),
            _ => Err(SettingError::TypeMismatch {
                key: key.to_owned(),
                expected: "path",
            }),
        }
    }
}

/// JSON file-backed settings store using atomic writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    /// Create a store anchored at the given file path.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Return the backing file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load overrides from disk, returning empty values when the file does not exist.
    pub fn load(&self) -> Result<SettingsValues, SettingError> {
        match std::fs::read_to_string(&self.path) {
            Ok(contents) => {
                serde_json::from_str(&contents).map_err(|err| SettingError::Io(err.to_string()))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(SettingsValues::default()),
            Err(err) => Err(SettingError::Io(err.to_string())),
        }
    }

    /// Serialize and atomically save overrides to disk.
    pub fn save(&self, values: &SettingsValues) -> Result<(), SettingError> {
        let bytes =
            serde_json::to_vec_pretty(values).map_err(|err| SettingError::Io(err.to_string()))?;
        crate::data_dir::write_bytes_atomic(&self.path, &bytes)
            .map_err(|err| SettingError::Io(err.to_string()))
    }
}

fn validate_descriptor_shape(descriptor: &SettingDescriptor) -> Result<(), SettingError> {
    let key = descriptor.key.clone();
    if key.trim().is_empty() {
        return Err(SettingError::InvalidDescriptor {
            key,
            reason: "key must not be empty".to_owned(),
        });
    }
    if descriptor.label.trim().is_empty() {
        return Err(SettingError::InvalidDescriptor {
            key,
            reason: "label must not be empty".to_owned(),
        });
    }
    if descriptor.summary.trim().is_empty() {
        return Err(SettingError::InvalidDescriptor {
            key,
            reason: "summary must not be empty".to_owned(),
        });
    }
    if descriptor.tier == SettingTier::Advanced && descriptor.explanation.trim().is_empty() {
        return Err(SettingError::InvalidDescriptor {
            key,
            reason: "advanced settings require a non-empty explanation".to_owned(),
        });
    }
    if let SettingKind::Enum(options) = &descriptor.kind {
        if options.is_empty() {
            return Err(SettingError::InvalidDescriptor {
                key,
                reason: "enum settings require at least one option".to_owned(),
            });
        }
        if options.iter().any(|option| option.value.trim().is_empty()) {
            return Err(SettingError::InvalidDescriptor {
                key,
                reason: "enum option values must not be empty".to_owned(),
            });
        }
    }

    validate_against_descriptor(descriptor, &descriptor.default).map_err(|err| {
        SettingError::InvalidDescriptor {
            key,
            reason: format!("invalid default value: {err}"),
        }
    })
}

fn validate_against_descriptor(
    descriptor: &SettingDescriptor,
    value: &SettingValue,
) -> Result<(), SettingError> {
    let key = descriptor.key.clone();
    match (&descriptor.kind, value) {
        (SettingKind::Bool, SettingValue::Bool(_)) | (SettingKind::Path, SettingValue::Path(_)) => {
            Ok(())
        }
        (SettingKind::Bool, _) => Err(SettingError::TypeMismatch {
            key,
            expected: "bool",
        }),
        (SettingKind::Integer { min, max }, SettingValue::Integer(actual)) => {
            if let Some(minimum) = min
                && actual < minimum
            {
                return Err(SettingError::OutOfRange {
                    key,
                    detail: format!("{actual} is below minimum {minimum}"),
                });
            }
            if let Some(maximum) = max
                && actual > maximum
            {
                return Err(SettingError::OutOfRange {
                    key,
                    detail: format!("{actual} exceeds maximum {maximum}"),
                });
            }
            Ok(())
        }
        (SettingKind::Integer { .. }, _) => Err(SettingError::TypeMismatch {
            key,
            expected: "integer",
        }),
        (SettingKind::Float { min, max }, SettingValue::Float(actual)) => {
            if !actual.is_finite() {
                return Err(SettingError::OutOfRange {
                    key,
                    detail: "value must be finite".to_owned(),
                });
            }
            if let Some(minimum) = min
                && actual < minimum
            {
                return Err(SettingError::OutOfRange {
                    key,
                    detail: format!("{actual} is below minimum {minimum}"),
                });
            }
            if let Some(maximum) = max
                && actual > maximum
            {
                return Err(SettingError::OutOfRange {
                    key,
                    detail: format!("{actual} exceeds maximum {maximum}"),
                });
            }
            Ok(())
        }
        (SettingKind::Float { .. }, _) => Err(SettingError::TypeMismatch {
            key,
            expected: "float",
        }),
        (SettingKind::String { max_len }, SettingValue::String(actual)) => {
            if let Some(maximum) = max_len {
                let length = actual.chars().count();
                if length > *maximum {
                    return Err(SettingError::OutOfRange {
                        key,
                        detail: format!("length {length} exceeds maximum {maximum}"),
                    });
                }
            }
            Ok(())
        }
        (SettingKind::Enum(options), SettingValue::String(actual)) => {
            if options.iter().any(|option| option.value == *actual) {
                Ok(())
            } else {
                Err(SettingError::InvalidOption {
                    key,
                    value: actual.clone(),
                })
            }
        }
        (SettingKind::String { .. } | SettingKind::Enum(_), _) => Err(SettingError::TypeMismatch {
            key,
            expected: "string",
        }),
        (SettingKind::Path, _) => Err(SettingError::TypeMismatch {
            key,
            expected: "path",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plugin_id() -> PluginId {
        PluginId::new("example-plugin").expect("plugin id")
    }

    fn bool_descriptor(key: &str, scope: SettingScope) -> SettingDescriptor {
        SettingDescriptor {
            key: key.to_owned(),
            scope,
            tier: SettingTier::Basic,
            label: "Toggle".to_owned(),
            summary: "A toggle.".to_owned(),
            explanation: String::new(),
            kind: SettingKind::Bool,
            default: SettingValue::Bool(false),
            requires_restart: false,
        }
    }

    fn int_descriptor(key: &str, min: Option<i64>, max: Option<i64>) -> SettingDescriptor {
        SettingDescriptor {
            key: key.to_owned(),
            scope: SettingScope::Global,
            tier: SettingTier::Basic,
            label: "Count".to_owned(),
            summary: "An integer count.".to_owned(),
            explanation: String::new(),
            kind: SettingKind::Integer { min, max },
            default: SettingValue::Integer(5),
            requires_restart: false,
        }
    }

    #[test]
    fn scoping_keeps_global_and_plugin_keys_separate() {
        let mut registry = SettingsRegistry::new();
        let plugin_scope = SettingScope::Plugin(plugin_id());
        registry
            .register(bool_descriptor("enabled", SettingScope::Global))
            .expect("register global");
        registry
            .register(bool_descriptor("enabled", plugin_scope.clone()))
            .expect("register plugin");
        assert!(matches!(
            registry.register(bool_descriptor("enabled", SettingScope::Global)),
            Err(SettingError::DuplicateKey { .. })
        ));

        assert_eq!(registry.list(None, None).len(), 2);
        assert_eq!(registry.list(Some(&SettingScope::Global), None).len(), 1);
        assert_eq!(registry.list(Some(&plugin_scope), None).len(), 1);
        assert!(registry.get(&SettingScope::Global, "enabled").is_some());
        assert!(registry.get(&plugin_scope, "enabled").is_some());
        assert!(registry.get(&plugin_scope, "missing").is_none());

        let mut values = SettingsValues::default();
        values.set(SettingScope::Global, "enabled", SettingValue::Bool(true));
        values.set(plugin_scope.clone(), "enabled", SettingValue::Bool(false));
        assert_eq!(
            values.get(&SettingScope::Global, "enabled"),
            Some(&SettingValue::Bool(true))
        );
        assert_eq!(
            values.get(&plugin_scope, "enabled"),
            Some(&SettingValue::Bool(false))
        );
        assert_eq!(
            values.remove(&plugin_scope, "enabled"),
            Some(SettingValue::Bool(false))
        );
        assert!(values.plugins.is_empty());
    }

    #[test]
    fn scoped_serde_round_trip() {
        let global = serde_json::to_value(SettingScope::Global).expect("serialize");
        assert_eq!(global, json!({"scope": "global"}));
        let plugin = SettingScope::Plugin(plugin_id());
        let encoded = serde_json::to_value(&plugin).expect("serialize");
        assert_eq!(
            encoded,
            json!({"scope": "plugin", "plugin_id": "example-plugin"})
        );
        let decoded: SettingScope = serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded, plugin);

        let value = SettingValue::Float(1.5);
        let encoded = serde_json::to_value(&value).expect("serialize");
        assert_eq!(encoded, json!({"type": "float", "value": 1.5}));
        let decoded: SettingValue = serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded, value);
    }

    #[test]
    fn advanced_settings_require_explanation() {
        let mut registry = SettingsRegistry::new();
        let mut advanced = bool_descriptor("advanced", SettingScope::Global);
        advanced.tier = SettingTier::Advanced;
        assert!(matches!(
            registry.register(advanced.clone()),
            Err(SettingError::InvalidDescriptor { .. })
        ));
        advanced.explanation = "   ".to_owned();
        assert!(registry.register(advanced.clone()).is_err());
        advanced.explanation = "Explain the tradeoff.".to_owned();
        registry.register(advanced).expect("valid advanced setting");
        assert_eq!(registry.list(None, Some(SettingTier::Advanced)).len(), 1);
        assert_eq!(
            registry.list(None, Some(SettingTier::Basic)),
            Vec::<&SettingDescriptor>::new()
        );
    }

    #[test]
    fn descriptor_shape_validation() {
        let mut registry = SettingsRegistry::new();

        let mut empty_key = bool_descriptor("", SettingScope::Global);
        empty_key.label = "Label".to_owned();
        assert!(registry.register(empty_key).is_err());

        let mut empty_label = bool_descriptor("k1", SettingScope::Global);
        empty_label.label = " ".to_owned();
        assert!(registry.register(empty_label).is_err());

        let mut empty_summary = bool_descriptor("k2", SettingScope::Global);
        empty_summary.summary = String::new();
        assert!(registry.register(empty_summary).is_err());

        let mut bad_default = bool_descriptor("k3", SettingScope::Global);
        bad_default.default = SettingValue::Integer(1);
        assert!(matches!(
            registry.register(bad_default),
            Err(SettingError::InvalidDescriptor { .. })
        ));

        let mut empty_enum = bool_descriptor("k4", SettingScope::Global);
        empty_enum.kind = SettingKind::Enum(Vec::new());
        empty_enum.default = SettingValue::String("a".to_owned());
        assert!(matches!(
            registry.register(empty_enum),
            Err(SettingError::InvalidDescriptor { .. })
        ));
    }

    #[test]
    fn validation_enforces_types_bounds_and_options() {
        let mut registry = SettingsRegistry::new();
        registry
            .register(int_descriptor("count", Some(1), Some(10)))
            .expect("register int");
        registry
            .register(SettingDescriptor {
                key: "ratio".to_owned(),
                scope: SettingScope::Global,
                tier: SettingTier::Basic,
                label: "Ratio".to_owned(),
                summary: "A ratio.".to_owned(),
                explanation: String::new(),
                kind: SettingKind::Float {
                    min: Some(0.0),
                    max: Some(1.0),
                },
                default: SettingValue::Float(0.5),
                requires_restart: false,
            })
            .expect("register float");
        registry
            .register(SettingDescriptor {
                key: "mode".to_owned(),
                scope: SettingScope::Global,
                tier: SettingTier::Basic,
                label: "Mode".to_owned(),
                summary: "A mode.".to_owned(),
                explanation: String::new(),
                kind: SettingKind::Enum(vec![SettingOption {
                    value: "fast".to_owned(),
                    label: "Fast".to_owned(),
                    description: "Fast mode.".to_owned(),
                }]),
                default: SettingValue::String("fast".to_owned()),
                requires_restart: false,
            })
            .expect("register enum");

        assert!(
            registry
                .validate_value(&SettingScope::Global, "count", &SettingValue::Integer(1))
                .is_ok()
        );
        assert!(matches!(
            registry.validate_value(&SettingScope::Global, "count", &SettingValue::Integer(0)),
            Err(SettingError::OutOfRange { .. })
        ));
        assert!(matches!(
            registry.validate_value(&SettingScope::Global, "count", &SettingValue::Integer(11)),
            Err(SettingError::OutOfRange { .. })
        ));
        assert!(matches!(
            registry.validate_value(&SettingScope::Global, "count", &SettingValue::Bool(true)),
            Err(SettingError::TypeMismatch { .. })
        ));
        assert!(matches!(
            registry.validate_value(
                &SettingScope::Global,
                "ratio",
                &SettingValue::Float(f64::NAN)
            ),
            Err(SettingError::OutOfRange { .. })
        ));
        assert!(matches!(
            registry.validate_value(
                &SettingScope::Global,
                "ratio",
                &SettingValue::Float(f64::INFINITY)
            ),
            Err(SettingError::OutOfRange { .. })
        ));
        assert!(
            registry
                .validate_value(&SettingScope::Global, "ratio", &SettingValue::Float(1.0))
                .is_ok()
        );
        assert!(matches!(
            registry.validate_value(
                &SettingScope::Global,
                "mode",
                &SettingValue::String("slow".to_owned())
            ),
            Err(SettingError::InvalidOption { .. })
        ));
        assert!(matches!(
            registry.validate_value(&SettingScope::Global, "missing", &SettingValue::Bool(true)),
            Err(SettingError::UnknownKey { .. })
        ));
    }

    #[test]
    fn string_max_length_is_enforced() {
        let mut registry = SettingsRegistry::new();
        registry
            .register(SettingDescriptor {
                key: "name".to_owned(),
                scope: SettingScope::Global,
                tier: SettingTier::Basic,
                label: "Name".to_owned(),
                summary: "A name.".to_owned(),
                explanation: String::new(),
                kind: SettingKind::String { max_len: Some(3) },
                default: SettingValue::String("abc".to_owned()),
                requires_restart: false,
            })
            .expect("register string");
        assert!(
            registry
                .validate_value(
                    &SettingScope::Global,
                    "name",
                    &SettingValue::String("abcd".to_owned())
                )
                .is_err()
        );
    }

    #[test]
    fn resolve_uses_default_or_valid_override() {
        let mut registry = SettingsRegistry::new();
        registry
            .register(int_descriptor("count", Some(1), Some(10)))
            .expect("register int");

        let empty = SettingsValues::default();
        assert_eq!(
            registry
                .resolve(&SettingScope::Global, "count", &empty)
                .expect("resolve default"),
            SettingValue::Integer(5)
        );

        let mut overrides = SettingsValues::default();
        overrides.set(SettingScope::Global, "count", SettingValue::Integer(7));
        assert_eq!(
            registry
                .resolve(&SettingScope::Global, "count", &overrides)
                .expect("resolve override"),
            SettingValue::Integer(7)
        );

        overrides.set(SettingScope::Global, "count", SettingValue::Integer(99));
        assert!(matches!(
            registry.resolve(&SettingScope::Global, "count", &overrides),
            Err(SettingError::OutOfRange { .. })
        ));

        assert!(matches!(
            registry.resolve(&SettingScope::Global, "missing", &empty),
            Err(SettingError::UnknownKey { .. })
        ));
    }

    #[test]
    fn snapshot_resolves_all_registered_settings() {
        let mut registry = SettingsRegistry::new();
        registry
            .register(bool_descriptor("enabled", SettingScope::Global))
            .expect("register global");
        registry
            .register(int_descriptor("count", Some(1), Some(10)))
            .expect("register int");

        let mut overrides = SettingsValues::default();
        overrides.set(SettingScope::Global, "enabled", SettingValue::Bool(true));
        let snapshot = registry.snapshot(&overrides);
        assert_eq!(snapshot.descriptors.len(), 2);
        assert_eq!(
            snapshot.values.get(&SettingScope::Global, "enabled"),
            Some(&SettingValue::Bool(true))
        );
        assert_eq!(
            snapshot.values.get(&SettingScope::Global, "count"),
            Some(&SettingValue::Integer(5))
        );
    }

    #[test]
    fn global_view_exposes_typed_accessors() {
        let mut registry = SettingsRegistry::new();
        registry
            .register(bool_descriptor("enabled", SettingScope::Global))
            .expect("register bool");
        registry
            .register(int_descriptor("count", None, None))
            .expect("register int");
        registry
            .register(SettingDescriptor {
                key: "ratio".to_owned(),
                scope: SettingScope::Global,
                tier: SettingTier::Basic,
                label: "Ratio".to_owned(),
                summary: "A ratio.".to_owned(),
                explanation: String::new(),
                kind: SettingKind::Float {
                    min: None,
                    max: None,
                },
                default: SettingValue::Float(0.25),
                requires_restart: false,
            })
            .expect("register float");
        registry
            .register(SettingDescriptor {
                key: "name".to_owned(),
                scope: SettingScope::Global,
                tier: SettingTier::Basic,
                label: "Name".to_owned(),
                summary: "A name.".to_owned(),
                explanation: String::new(),
                kind: SettingKind::String { max_len: None },
                default: SettingValue::String("sample-app".to_owned()),
                requires_restart: false,
            })
            .expect("register string");
        registry
            .register(SettingDescriptor {
                key: "data_path".to_owned(),
                scope: SettingScope::Global,
                tier: SettingTier::Basic,
                label: "Data path".to_owned(),
                summary: "A path.".to_owned(),
                explanation: String::new(),
                kind: SettingKind::Path,
                default: SettingValue::Path(PathBuf::from("/tmp/sample-app")),
                requires_restart: false,
            })
            .expect("register path");

        let mut overrides = SettingsValues::default();
        overrides.set(SettingScope::Global, "enabled", SettingValue::Bool(true));
        let view = registry.global_view(&overrides);
        assert!(view.get_bool("enabled").expect("bool"));
        assert_eq!(view.get_i64("count").expect("int"), 5);
        assert!((view.get_f64("ratio").expect("float") - 0.25).abs() < f64::EPSILON);
        assert_eq!(view.get_string("name").expect("string"), "sample-app");
        assert_eq!(
            view.get_path("data_path").expect("path"),
            PathBuf::from("/tmp/sample-app")
        );
        assert!(matches!(
            view.get_i64("enabled"),
            Err(SettingError::TypeMismatch { .. })
        ));
        assert_eq!(
            view.get("enabled").expect("value"),
            SettingValue::Bool(true)
        );
    }

    #[test]
    fn store_round_trip_and_missing_file_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let store = SettingsStore::new(&path);
        assert_eq!(store.path(), path.as_path());
        assert_eq!(
            store.load().expect("missing default"),
            SettingsValues::default()
        );

        let mut values = SettingsValues::default();
        values.set(SettingScope::Global, "enabled", SettingValue::Bool(true));
        values.set(
            SettingScope::Plugin(plugin_id()),
            "count",
            SettingValue::Integer(3),
        );
        store.save(&values).expect("save");
        let loaded = store.load().expect("load");
        assert_eq!(loaded, values);
    }
}
