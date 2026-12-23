//! Settings that the user interface can show and change.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use adjkit_core::{
    SettingError, SettingScope, SettingValue, SettingsRegistry, SettingsSnapshot, SettingsStore,
    SettingsValues,
};
use tokio::sync::watch;

use crate::lock;

/// The described settings of an application together with their current values.
///
/// Clones share the same values. Changes are checked, written to a file, and announced.
#[derive(Debug, Clone)]
pub struct Settings {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    registry: SettingsRegistry,
    store: SettingsStore,
    values: Mutex<SettingsValues>,
    changed: watch::Sender<()>,
}

impl Settings {
    /// Reads the values that differ from the defaults.
    ///
    /// A damaged file is kept with the ending `.damaged` and the defaults are used, because an
    /// application that does not start cannot be repaired by its settings page.
    #[must_use]
    pub fn open(registry: SettingsRegistry, path: impl Into<PathBuf>) -> Self {
        let store = SettingsStore::new(path);
        let values = store.load().unwrap_or_else(|error| {
            let mut damaged = store.path().as_os_str().to_owned();
            damaged.push(".damaged");
            let is_kept = std::fs::rename(store.path(), &damaged).is_ok();
            tracing::warn!(%error, is_kept, "cannot read the settings, using the defaults");
            SettingsValues::default()
        });
        Self {
            shared: Arc::new(Shared {
                registry,
                store,
                values: Mutex::new(values),
                changed: watch::Sender::new(()),
            }),
        }
    }

    /// Returns the value of a setting, or its default.
    ///
    /// # Errors
    ///
    /// Returns [`SettingError::UnknownKey`] if there is no such setting.
    pub fn get(&self, scope: &SettingScope, key: &str) -> Result<SettingValue, SettingError> {
        let Shared {
            registry, values, ..
        } = &*self.shared;
        let descriptor = registry
            .get(scope, key)
            .ok_or_else(|| SettingError::UnknownKey {
                scope: scope.clone(),
                key: key.to_owned(),
            })?;
        // A value from an older version may not be allowed any more.
        Ok(registry
            .resolve(scope, key, &lock(values))
            .unwrap_or_else(|_| descriptor.default.clone()))
    }

    /// Changes a setting. Without a value it goes back to its default.
    ///
    /// # Errors
    ///
    /// Returns an error if the setting does not exist, does not allow this value, or cannot be
    /// stored. The old value stays in all of these cases.
    pub fn set(
        &self,
        scope: SettingScope,
        key: &str,
        value: Option<SettingValue>,
    ) -> Result<(), SettingError> {
        let shared = &*self.shared;
        {
            let mut values = lock(&shared.values);
            let mut new = values.clone();
            if let Some(value) = value {
                shared.registry.validate_value(&scope, key, &value)?;
                new.set(scope, key, value);
            } else {
                self.shared
                    .registry
                    .get(&scope, key)
                    .ok_or_else(|| SettingError::UnknownKey {
                        scope: scope.clone(),
                        key: key.to_owned(),
                    })?;
                new.remove(&scope, key);
            }
            shared.store.save(&new)?;
            *values = new;
        }
        shared.changed.send_replace(());
        Ok(())
    }

    /// Returns all settings with their descriptions and values.
    #[must_use]
    pub fn snapshot(&self) -> SettingsSnapshot {
        self.shared.registry.snapshot(&lock(&self.shared.values))
    }

    /// Returns a receiver that is notified after every change.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.shared.changed.subscribe()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use adjkit_core::{SettingDescriptor, SettingKind, SettingTier};

    use super::*;

    /// One global setting `limit` from 1 to 9.
    pub(crate) fn registry() -> SettingsRegistry {
        let mut registry = SettingsRegistry::new();
        registry
            .register(SettingDescriptor {
                key: "limit".to_owned(),
                scope: SettingScope::Global,
                tier: SettingTier::Basic,
                label: "Limit".to_owned(),
                summary: "How much is allowed.".to_owned(),
                explanation: String::new(),
                kind: SettingKind::Integer {
                    min: Some(1),
                    max: Some(9),
                },
                default: SettingValue::Integer(5),
                requires_restart: false,
            })
            .expect("valid descriptor");
        registry
    }

    fn limit(settings: &Settings) -> SettingValue {
        settings
            .get(&SettingScope::Global, "limit")
            .expect("known setting")
    }

    #[test]
    fn values_are_checked_stored_and_announced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config").join("settings.json");
        let settings = Settings::open(registry(), &path);
        let changes = settings.subscribe();
        let set = |value| settings.set(SettingScope::Global, "limit", value);

        assert!(set(Some(SettingValue::Integer(10))).is_err());
        assert!(settings.set(SettingScope::Global, "other", None).is_err());
        assert!(!changes.has_changed().expect("open"));
        assert_eq!(limit(&settings), SettingValue::Integer(5));

        set(Some(SettingValue::Integer(7))).expect("allowed");
        assert!(changes.has_changed().expect("open"));
        assert_eq!(
            limit(&Settings::open(registry(), &path)),
            SettingValue::Integer(7)
        );
        set(None).expect("allowed");
        assert_eq!(
            limit(&Settings::open(registry(), &path)),
            SettingValue::Integer(5)
        );
    }

    #[test]
    fn old_values_and_damaged_files_do_not_stop_the_application() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let old = r#"{"global":{"limit":{"type":"integer","value":99}}}"#;
        std::fs::write(&path, old).expect("write");
        assert_eq!(
            limit(&Settings::open(registry(), &path)),
            SettingValue::Integer(5)
        );

        std::fs::write(&path, "{\"glob").expect("write");
        let settings = Settings::open(registry(), &path);
        assert_eq!(limit(&settings), SettingValue::Integer(5));
        settings
            .set(
                SettingScope::Global,
                "limit",
                Some(SettingValue::Integer(6)),
            )
            .expect("stored");
        let kept = std::fs::read_to_string(dir.path().join("settings.json.damaged"));
        assert_eq!(kept.expect("kept"), "{\"glob");
    }
}
