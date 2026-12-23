//! Settings of the server.

use std::collections::BTreeMap;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use adjkit_core::identity::is_slug;
use adjkit_obs::TelemetrySchema;
use adjkit_release::{SigningKey, is_file_name};
use serde::Deserialize;
use serde_json::Value;

use crate::RemoteError;

const DEFAULT_PORT: u16 = 8080;
/// Short tokens can be guessed.
const MIN_TOKEN_LEN: usize = 32;

/// Settings of the server, usually from a JSON file.
///
/// Names that do not exist are refused, so that a typing error does not go unnoticed. The file
/// `example-config.json` next to this crate shows everything.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteConfig {
    /// Where the program `adjkit-remote` listens. [`crate::router`] does not need it.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Folder for releases and events. Every application gets a folder of its own in it.
    pub data_dir: PathBuf,
    /// Number of reverse proxies in front of the server.
    ///
    /// A proxy hides who sent a request and passes the address on in a header, which anyone can
    /// fake. With the right number, the server only believes what its own proxies wrote. With 0,
    /// it ignores the header.
    #[serde(default)]
    pub trusted_proxies: usize,
    /// Applications by id. The server knows nothing about any other.
    pub apps: BTreeMap<String, AppConfig>,
}

/// Settings of one application.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AppConfig {
    /// Private key that signs releases. Without one, the server can only offer a release that
    /// was signed elsewhere.
    pub signing_key: Option<SecretSource>,
    /// Password for publishing releases, at least 32 characters long. Without one, there are no
    /// admin routes.
    pub admin_token: Option<SecretSource>,
    /// Which events the application may send. Without this, it cannot send any.
    pub telemetry: Option<IngestConfig>,
}

/// Which events the server accepts, and how many.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct IngestConfig {
    /// Events and their fields. Use the same as in the application.
    pub events: TelemetrySchema,
    /// Requests per minute from one address.
    pub requests_per_minute: u32,
    /// Largest request. Applications do not send refused events again, so this must have space
    /// for what they send at once, which is 800 KiB for `adjkit_obs::telemetry`.
    pub max_body_bytes: usize,
    /// Most events in one request. Must not be less than what applications send at once, which
    /// is 50 for `adjkit_obs::telemetry`.
    pub max_events_per_request: usize,
    /// Space for all events of the application. Once it is used up, new events are refused.
    pub max_total_bytes: u64,
    /// Days until events are deleted. This happens at the start of the server, and with the first
    /// events or the first request for numbers of a new day.
    pub keep_days: u32,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            events: TelemetrySchema::default(),
            requests_per_minute: 30,
            max_body_bytes: 1024 * 1024,
            max_events_per_request: 100,
            max_total_bytes: 512 * 1024 * 1024,
            keep_days: 365,
        }
    }
}

/// Where a secret is.
///
/// The configuration never contains the secret itself, because such files end up in backups and
/// repositories.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Value")]
pub enum SecretSource {
    /// A file with nothing else in it, written as `{ "file": "/run/secrets/token" }`.
    File(PathBuf),
    /// An environment variable, written as `{ "env": "SAMPLE_APP_TOKEN" }`.
    Env(String),
}

impl TryFrom<Value> for SecretSource {
    type Error = &'static str;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        // The message must not repeat the value, which may be the secret.
        const ERROR: &str = r#"expected {"file": "…"} or {"env": "…"} instead of a secret"#;
        let mut fields = match value {
            Value::Object(fields) if fields.len() == 1 => fields.into_iter(),
            _ => return Err(ERROR),
        };
        match fields.next() {
            Some((kind, Value::String(path))) if kind == "file" => Ok(Self::File(path.into())),
            Some((kind, Value::String(name))) if kind == "env" => Ok(Self::Env(name)),
            _ => Err(ERROR),
        }
    }
}

fn default_listen() -> SocketAddr {
    (Ipv4Addr::LOCALHOST, DEFAULT_PORT).into()
}

impl RemoteConfig {
    /// Reads the settings from a JSON file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or is malformed.
    pub fn load(path: &Path) -> Result<Self, RemoteError> {
        let text = fs::read_to_string(path).map_err(RemoteError::io(path))?;
        serde_json::from_str(&text).map_err(RemoteError::Config)
    }

    pub(crate) fn validate(&self) -> Result<(), RemoteError> {
        for (app_id, app) in &self.apps {
            // The id is also the name of a folder.
            if !is_slug(app_id) || !is_file_name(app_id) {
                return Err(RemoteError::InvalidSetting("apps".to_owned()));
            }
            let invalid = |name: &str| Err(RemoteError::InvalidSetting(setting(app_id, name)));
            if app.admin_token.is_some() && app.signing_key.is_none() {
                return invalid("signing_key");
            }
            let Some(ingest) = &app.telemetry else {
                continue;
            };
            if ingest.events == TelemetrySchema::default() {
                return invalid("telemetry.events");
            }
            let limits = [
                ("requests_per_minute", ingest.requests_per_minute == 0),
                ("max_body_bytes", ingest.max_body_bytes == 0),
                ("max_events_per_request", ingest.max_events_per_request == 0),
                ("max_total_bytes", ingest.max_total_bytes == 0),
                ("keep_days", ingest.keep_days == 0),
            ];
            if let Some((name, _)) = limits.iter().find(|(_, is_zero)| *is_zero) {
                return invalid(&format!("telemetry.{name}"));
            }
        }
        Ok(())
    }
}

/// Returns the path of a setting for error messages.
pub(crate) fn setting(app_id: &str, name: &str) -> String {
    format!("apps.{app_id}.{name}")
}

impl AppConfig {
    pub(crate) fn read_signing_key(&self, app_id: &str) -> Result<Option<SigningKey>, RemoteError> {
        let read = |source: &SecretSource| {
            let setting = setting(app_id, "signing_key");
            let key = SigningKey::from_base64(&source.read(setting.clone())?);
            key.map_err(|error| RemoteError::Secret {
                setting,
                reason: error.to_string(),
            })
        };
        self.signing_key.as_ref().map(read).transpose()
    }

    pub(crate) fn read_admin_token(&self, app_id: &str) -> Result<Option<String>, RemoteError> {
        let read = |source: &SecretSource| {
            let setting = setting(app_id, "admin_token");
            let token = source.read(setting.clone())?;
            if token.len() < MIN_TOKEN_LEN {
                let reason = format!("it has less than {MIN_TOKEN_LEN} characters");
                return Err(RemoteError::Secret { setting, reason });
            }
            Ok(token)
        };
        self.admin_token.as_ref().map(read).transpose()
    }
}

impl SecretSource {
    /// Reads the secret. `setting` tells people where to look if that fails.
    pub(crate) fn read(&self, setting: String) -> Result<String, RemoteError> {
        self.read_with(setting, |name| std::env::var(name).ok())
    }

    fn read_with(
        &self,
        setting: String,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<String, RemoteError> {
        let secret = match self {
            Self::File(path) => fs::read_to_string(path).map_err(|error| error.to_string()),
            // Someone may have written the secret in place of the name, so nobody sees that.
            Self::Env(name) => env(name).ok_or_else(|| "the variable is not set".to_owned()),
        };
        let secret = secret.and_then(|secret| match secret.trim() {
            "" => Err("it is empty".to_owned()),
            secret => Ok(secret.to_owned()),
        });
        secret.map_err(|reason| RemoteError::Secret { setting, reason })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<RemoteConfig, RemoteError> {
        let config: RemoteConfig = serde_json::from_str(text).map_err(RemoteError::Config)?;
        config.validate()?;
        Ok(config)
    }

    /// The configuration of an application with these settings.
    fn parse_app(settings: &str) -> Result<AppConfig, RemoteError> {
        let text = format!(r#"{{ "data_dir": "data", "apps": {{ "sample-app": {settings} }} }}"#);
        let mut config = parse(&text)?;
        Ok(config.apps.remove("sample-app").expect("configured"))
    }

    #[test]
    fn the_example_shows_every_setting() {
        let example: Value = serde_json::from_str(crate::EXAMPLE_CONFIG).expect("JSON");
        let config = parse(crate::EXAMPLE_CONFIG).expect("valid");
        let app = &config.apps["sample-app"];
        assert!(app.signing_key.is_some() && app.admin_token.is_some());
        let keys = |value: &Value| {
            let keys = value.as_object().expect("object").keys();
            keys.cloned().collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&example),
            ["apps", "data_dir", "listen", "trusted_proxies"]
        );
        // The limits in the example are the defaults, so that it also documents them.
        let telemetry = app.telemetry.as_ref().expect("telemetry");
        let defaults = IngestConfig {
            events: telemetry.events.clone(),
            ..IngestConfig::default()
        };
        assert_eq!(format!("{telemetry:?}"), format!("{defaults:?}"));
        assert_eq!(
            keys(&example["apps"]["sample-app"]["telemetry"]),
            [
                "events",
                "keep_days",
                "max_body_bytes",
                "max_events_per_request",
                "max_total_bytes",
                "requests_per_minute"
            ]
        );
    }

    #[test]
    fn mistakes_in_the_file_are_found() {
        assert!(parse_app("{}").is_ok());
        let events = r#""events": { "started": {} }"#;
        let mistakes = [
            (
                r#"{ "admin_tokn": { "env": "TOKEN" } }"#.to_owned(),
                "admin_tokn",
            ),
            (
                r#"{ "admin_token": { "env": "TOKEN" } }"#.to_owned(),
                "apps.sample-app.signing_key",
            ),
            (r#"{ "telemetry": {} }"#.to_owned(), "telemetry.events"),
            (
                format!(r#"{{ "telemetry": {{ {events}, "keep_days": 0 }} }}"#),
                "apps.sample-app.telemetry.keep_days",
            ),
        ];
        for (settings, expected) in mistakes {
            let error = parse_app(&settings).expect_err(&settings).to_string();
            assert!(error.contains(expected), "{error}");
        }
        for app_id in ["", "Sample", "../sample", "con"] {
            let text = format!(r#"{{ "data_dir": "data", "apps": {{ "{app_id}": {{}} }} }}"#);
            assert!(parse(&text).is_err(), "{app_id}");
        }
    }

    #[test]
    fn a_secret_in_the_file_is_refused_and_not_repeated() {
        let secrets = [
            r#""hunter2""#,
            r#"{ "value": "hunter2" }"#,
            r#"{ "env": ["hunter2"] }"#,
            r#"{ "env": "TOKEN", "value": "hunter2" }"#,
        ];
        for secret in secrets {
            let settings = format!(r#"{{ "signing_key": {secret} }}"#);
            let error = parse_app(&settings).expect_err(secret).to_string();
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn secrets_come_from_files_and_variables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("secret");
        let read = |source: &SecretSource| {
            let env = |name: &str| (name == "TOKEN").then(|| " from env\n".to_owned());
            let secret = source.read_with("apps.sample-app.admin_token".to_owned(), env);
            secret.map_err(|error| error.to_string())
        };
        let file = SecretSource::File(path.clone());
        let error = read(&file).unwrap_err();
        assert!(error.contains("apps.sample-app.admin_token"), "{error}");
        fs::write(&path, "from file\r\n").expect("write");
        assert_eq!(read(&file).as_deref(), Ok("from file"));
        fs::write(&path, " \n").expect("write");
        assert!(read(&file).is_err(), "empty");

        assert_eq!(
            read(&SecretSource::Env("TOKEN".to_owned())).as_deref(),
            Ok("from env")
        );
        let error = read(&SecretSource::Env("hunter2".to_owned())).unwrap_err();
        assert!(!error.contains("hunter2"), "{error}");
    }
}
