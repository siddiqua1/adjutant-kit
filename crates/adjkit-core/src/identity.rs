//! Domain-agnostic identity primitives shared across plugins and storage.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum accepted length in bytes for [`PluginId`] and [`AccountId`].
const MAX_ID_LEN: usize = 64;

/// Validation errors for identity primitives.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdentityError {
    /// A plugin identifier was empty, too long, or contained invalid characters.
    #[error("invalid plugin id: {0}")]
    InvalidPluginId(String),
    /// An account identifier was empty, too long, or unsafe as a path segment.
    #[error("invalid account id: {0}")]
    InvalidAccountId(String),
}

/// Validated plugin identifier: lowercase ASCII `[a-z0-9]` first character,
/// followed by `[a-z0-9_-]`, at most 64 bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PluginId(String);

impl PluginId {
    /// Create a validated [`PluginId`].
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::InvalidPluginId`] when the input is empty,
    /// longer than 64 bytes, or contains disallowed characters.
    pub fn new(id: impl Into<String>) -> Result<Self, IdentityError> {
        let id = id.into();
        if id.is_empty() || id.len() > MAX_ID_LEN {
            return Err(IdentityError::InvalidPluginId(id));
        }

        let mut bytes = id.bytes();
        let first = bytes
            .next()
            .ok_or_else(|| IdentityError::InvalidPluginId(id.clone()))?;
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(IdentityError::InvalidPluginId(id));
        }
        if !bytes.all(is_allowed_plugin_rest) {
            return Err(IdentityError::InvalidPluginId(id));
        }
        Ok(Self(id))
    }

    /// Borrow the identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the wrapper and return the inner string.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

fn is_allowed_plugin_rest(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
}

fn is_allowed_account_rest(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte == b'.'
}

impl fmt::Display for PluginId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for PluginId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for PluginId {
    type Error = IdentityError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<String> for PluginId {
    type Error = IdentityError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PluginId> for String {
    fn from(value: PluginId) -> Self {
        value.into_inner()
    }
}

impl FromStr for PluginId {
    type Err = IdentityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

/// Validated account identifier safe to use as a single path segment.
///
/// Allows ASCII `[A-Za-z0-9_-]` and non-leading internal `.`, at most 64 bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountId(String);

impl AccountId {
    /// Create a validated [`AccountId`].
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::InvalidAccountId`] when the input is empty,
    /// longer than 64 bytes, starts with `.`, contains `..`, or contains
    /// characters outside `[A-Za-z0-9_.-]`.
    pub fn new(id: impl Into<String>) -> Result<Self, IdentityError> {
        let id = id.into();
        if id.is_empty() || id.len() > MAX_ID_LEN || id.contains("..") {
            return Err(IdentityError::InvalidAccountId(id));
        }

        let mut bytes = id.bytes();
        let first = bytes
            .next()
            .ok_or_else(|| IdentityError::InvalidAccountId(id.clone()))?;
        let valid_first = first.is_ascii_alphanumeric() || first == b'_' || first == b'-';
        if !valid_first {
            return Err(IdentityError::InvalidAccountId(id));
        }
        if !bytes.all(is_allowed_account_rest) {
            return Err(IdentityError::InvalidAccountId(id));
        }
        Ok(Self(id))
    }

    /// Borrow the identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the wrapper and return the inner string.
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for AccountId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for AccountId {
    type Error = IdentityError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<String> for AccountId {
    type Error = IdentityError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<AccountId> for String {
    fn from(value: AccountId) -> Self {
        value.into_inner()
    }
}

impl FromStr for AccountId {
    type Err = IdentityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

/// Application-level identity and naming metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppIdentity {
    /// Stable application identifier.
    pub app_id: String,
    /// Human-readable application name.
    pub display_name: String,
    /// Directory name used for persistent application data.
    pub dir_name: String,
    /// Directory name used for portable application data.
    pub portable_dir_name: String,
    /// Prefix used for environment variables.
    pub env_prefix: String,
}

/// Kind of telemetry or event source.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// Desktop proxy listener.
    DesktopProxy,
    /// Direct TLS listener.
    DirectTls,
    /// Android listener.
    AndroidListener,
    /// Passive traffic tap.
    PassiveTap,
    /// Local cache reader.
    LocalCache,
    /// Manual replay input.
    ManualReplay,
    /// Caller-defined source kind.
    Custom(String),
}

/// Identity metadata attached to a runtime source stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceIdentity {
    /// Category of the source.
    pub source_kind: SourceKind,
    /// Identifier of the specific listener or source instance.
    pub listener_id: String,
    /// Plugin responsible for the source, if any.
    pub plugin_id: Option<PluginId>,
    /// Device identifier associated with the source, if any.
    pub device_id: Option<String>,
    /// Account key associated with the source, if any.
    pub account_key: Option<String>,
    /// Fencing generation used to reject stale streams, if any.
    pub fencing_generation: Option<u64>,
    /// Monotonic sequence number within the source.
    pub sequence: u64,
}

/// Where work may be executed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionTarget {
    /// Local CPU execution.
    LocalCpu,
    /// Local GPU execution with an optional device index.
    LocalGpu {
        /// Zero-based GPU device index, when a specific device is requested.
        device_index: Option<u32>,
    },
    /// Local hybrid CPU/GPU execution.
    LocalHybrid {
        /// Whether CPU resources may be used.
        cpu: bool,
        /// Number of GPU devices to use.
        gpu_count: u32,
    },
    /// Execution on a remote endpoint.
    Remote {
        /// Identifier of the remote endpoint.
        endpoint_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plugin_id_accepts_valid_values() {
        for valid in ["a", "example-plugin", "plugin_1", "0abc", &"a".repeat(64)] {
            let id = PluginId::new(valid).expect("valid plugin id");
            assert_eq!(id.as_str(), valid);
            assert_eq!(id.to_string(), valid);
            assert_eq!(id.clone().into_inner(), valid);
        }
    }

    #[test]
    fn plugin_id_rejects_invalid_values() {
        for invalid in [
            "",
            "Example",
            "-plugin",
            "_plugin",
            "plugin.name",
            "plugin name",
            "a/b",
            &"a".repeat(65),
        ] {
            assert!(matches!(
                PluginId::new(invalid),
                Err(IdentityError::InvalidPluginId(_))
            ));
        }
    }

    #[test]
    fn account_id_accepts_valid_values() {
        for valid in ["acct-alpha", "Device_01", "a.b", "0", &"a".repeat(64)] {
            let id = AccountId::new(valid).expect("valid account id");
            assert_eq!(id.as_str(), valid);
            assert_eq!(id.to_string(), valid);
            assert_eq!(id.clone().into_inner(), valid);
        }
    }

    #[test]
    fn account_id_rejects_unsafe_values() {
        for invalid in [
            "",
            ".hidden",
            "..",
            "a..b",
            "../escape",
            "a/b",
            "a\\b",
            "a b",
            "a\tb",
            "a\0b",
            &"a".repeat(65),
            "acct/alpha",
        ] {
            assert!(matches!(
                AccountId::new(invalid),
                Err(IdentityError::InvalidAccountId(_))
            ));
        }
    }

    #[test]
    fn conversions_match_validation() {
        let plugin = PluginId::try_from("example-plugin").expect("plugin");
        assert_eq!(String::from(plugin.clone()), "example-plugin");
        assert_eq!("example-plugin".parse::<PluginId>().expect("parse"), plugin);
        assert_eq!(plugin.as_ref(), "example-plugin");

        let account = AccountId::try_from(String::from("acct-alpha")).expect("account");
        assert_eq!(String::from(account.clone()), "acct-alpha");
        assert_eq!("acct-alpha".parse::<AccountId>().expect("parse"), account);
        assert_eq!(account.as_ref(), "acct-alpha");
    }

    #[test]
    fn serde_round_trip_and_validation() {
        let plugin = PluginId::new("example-plugin").expect("plugin");
        let encoded = serde_json::to_string(&plugin).expect("serialize");
        assert_eq!(encoded, "\"example-plugin\"");
        let decoded: PluginId = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, plugin);

        let account = AccountId::new("acct-alpha").expect("account");
        let encoded = serde_json::to_string(&account).expect("serialize");
        assert_eq!(encoded, "\"acct-alpha\"");
        let decoded: AccountId = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, account);

        assert!(serde_json::from_str::<PluginId>("\"Bad\"").is_err());
        assert!(serde_json::from_str::<AccountId>("\"../escape\"").is_err());
    }

    #[test]
    fn execution_target_json_round_trip() {
        let targets = [
            (ExecutionTarget::LocalCpu, json!({"kind": "local_cpu"})),
            (
                ExecutionTarget::LocalGpu {
                    device_index: Some(1),
                },
                json!({"kind": "local_gpu", "device_index": 1}),
            ),
            (
                ExecutionTarget::LocalGpu { device_index: None },
                json!({"kind": "local_gpu", "device_index": null}),
            ),
            (
                ExecutionTarget::LocalHybrid {
                    cpu: true,
                    gpu_count: 2,
                },
                json!({"kind": "local_hybrid", "cpu": true, "gpu_count": 2}),
            ),
            (
                ExecutionTarget::Remote {
                    endpoint_id: "endpoint-01".to_owned(),
                },
                json!({"kind": "remote", "endpoint_id": "endpoint-01"}),
            ),
        ];
        for (target, expected) in targets {
            let value = serde_json::to_value(&target).expect("serialize");
            assert_eq!(value, expected);
            let decoded: ExecutionTarget = serde_json::from_value(value).expect("deserialize");
            assert_eq!(decoded, target);
        }
    }

    #[test]
    fn source_identity_json_round_trip() {
        let source = SourceIdentity {
            source_kind: SourceKind::DesktopProxy,
            listener_id: "listener-01".to_owned(),
            plugin_id: Some(PluginId::new("example-plugin").expect("plugin")),
            device_id: Some("device-01".to_owned()),
            account_key: Some("acct-alpha".to_owned()),
            fencing_generation: Some(3),
            sequence: 42,
        };
        let value = serde_json::to_value(&source).expect("serialize");
        assert_eq!(value["source_kind"], json!("desktop_proxy"));
        assert_eq!(value["plugin_id"], json!("example-plugin"));
        let decoded: SourceIdentity = serde_json::from_value(value).expect("deserialize");
        assert_eq!(decoded, source);

        let custom = SourceKind::Custom("sample-app".to_owned());
        let decoded: SourceKind =
            serde_json::from_value(serde_json::to_value(&custom).expect("serialize"))
                .expect("deserialize");
        assert_eq!(decoded, custom);
    }

    #[test]
    fn app_identity_round_trip() {
        let identity = AppIdentity {
            app_id: "sample-app".to_owned(),
            display_name: "Sample App".to_owned(),
            dir_name: "sample-app".to_owned(),
            portable_dir_name: "sample-app-portable".to_owned(),
            env_prefix: "SAMPLE_APP".to_owned(),
        };
        let encoded = serde_json::to_string(&identity).expect("serialize");
        let decoded: AppIdentity = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, identity);
    }
}
