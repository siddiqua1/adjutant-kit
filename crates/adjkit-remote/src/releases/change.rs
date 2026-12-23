//! What a request to publish something may change.

use std::collections::BTreeMap;

use adjkit_core::PluginId;
use adjkit_release::{Artifact, DataPackRelease, PluginRelease, ReleaseManifest};
use serde::{Deserialize, Deserializer};

use crate::error::ApiError;

/// Changes to a release. What is missing stays as it is, and `null` removes something.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct ReleaseChange {
    core_version: Option<String>,
    release_notes: TextChange,
    min_supported_version: TextChange,
    downloads: BTreeMap<String, Option<Artifact>>,
    plugins: BTreeMap<PluginId, Option<PluginChange>>,
}

/// What happens to a text that a release does not need.
#[derive(Debug, Clone, Default)]
enum TextChange {
    #[default]
    Keep,
    Remove,
    Set(String),
}

impl<'de> Deserialize<'de> for TextChange {
    fn deserialize<D: Deserializer<'de>>(value: D) -> Result<Self, D::Error> {
        Ok(Option::deserialize(value)?.map_or(Self::Remove, Self::Set))
    }
}

impl TextChange {
    fn apply(self, current: &mut Option<String>) {
        match self {
            Self::Keep => {}
            Self::Remove => *current = None,
            Self::Set(text) => *current = Some(text),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct PluginChange {
    version: Option<String>,
    data_packs: BTreeMap<String, Option<DataPackRelease>>,
}

impl ReleaseChange {
    /// Returns the files that the change adds.
    pub(crate) fn files(&self) -> impl Iterator<Item = &Artifact> {
        let plugins = self.plugins.values().flatten();
        let packs = plugins.flat_map(|plugin| plugin.data_packs.values().flatten());
        let downloads = self.downloads.values().flatten();
        downloads.chain(packs.map(|pack| &pack.artifact))
    }

    /// Returns the release after this change. Its time and signature are still missing.
    pub(crate) fn apply(
        self,
        app_id: &str,
        current: Option<&ReleaseManifest>,
    ) -> Result<ReleaseManifest, ApiError> {
        let mut release = match (current, &self.core_version) {
            (Some(current), _) => current.clone(),
            (None, Some(version)) => ReleaseManifest::new(app_id, version, ""),
            (None, None) => {
                return Err(ApiError::unusable(
                    "the first release needs a `core_version`",
                ));
            }
        };
        // The files contain the application and its plugins. Old files must not be offered as
        // the new version, or applications would install them again and again.
        let mut is_new_build = false;
        if let Some(version) = self.core_version
            && version != release.core_version
        {
            is_new_build = true;
            release.core_version = version;
            release.release_notes = None;
        }
        self.release_notes.apply(&mut release.release_notes);
        self.min_supported_version
            .apply(&mut release.min_supported_version);

        for (plugin_id, change) in self.plugins {
            let Some(change) = change else {
                release.plugins.remove(&plugin_id);
                continue;
            };
            let known = release.plugins.remove(&plugin_id);
            let mut plugin = match (known, change.version) {
                (Some(mut plugin), Some(version)) => {
                    is_new_build |= plugin.version != version;
                    plugin.version = version;
                    plugin
                }
                (Some(plugin), None) => plugin,
                (None, Some(version)) => PluginRelease {
                    version,
                    data_packs: BTreeMap::new(),
                },
                (None, None) => {
                    let message = format!("the new plugin `{plugin_id}` needs a `version`");
                    return Err(ApiError::unusable(message));
                }
            };
            merge(&mut plugin.data_packs, change.data_packs);
            release.plugins.insert(plugin_id, plugin);
        }
        if is_new_build {
            release.downloads.clear();
        }
        merge(&mut release.downloads, self.downloads);
        Ok(release)
    }
}

fn merge<T>(current: &mut BTreeMap<String, T>, changes: BTreeMap<String, Option<T>>) {
    for (name, change) in changes {
        match change {
            Some(value) => current.insert(name, value),
            None => current.remove(&name),
        };
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn apply(change: Value, current: Option<&ReleaseManifest>) -> Result<ReleaseManifest, String> {
        let change: ReleaseChange = serde_json::from_value(change).map_err(|e| e.to_string())?;
        let release = change.apply("sample-app", current);
        release.map_err(|error| error.message)
    }

    fn file(name: &str) -> Value {
        json!({ "file_name": name, "sha256": "0".repeat(64), "size_bytes": 1 })
    }

    fn pack(version: &str) -> Value {
        json!({
            "version": version, "file_name": version, "sha256": "0".repeat(64), "size_bytes": 1
        })
    }

    fn first() -> ReleaseManifest {
        let first = json!({
            "core_version": "1.0.0",
            "release_notes": "first",
            "min_supported_version": "0.9.0",
            "downloads": { "windows-x86_64": file("app-1.exe"), "linux-x86_64": file("app-1") },
            "plugins": {
                "example-plugin": {
                    "version": "0.1.0", "data_packs": { "north": pack("1"), "south": pack("1") }
                }
            }
        });
        apply(first, None).expect("complete")
    }

    fn platforms(release: &ReleaseManifest) -> Vec<&str> {
        release.downloads.keys().map(String::as_str).collect()
    }

    #[test]
    fn data_can_change_without_the_rest() {
        let before = first();
        let packs = json!({ "south": pack("2"), "west": pack("1"), "north": null });
        let change = json!({ "plugins": { "example-plugin": { "data_packs": packs } } });
        let after = apply(change, Some(&before)).expect("valid");
        let packs = &after.plugins.values().next().expect("plugin").data_packs;
        let packs: Vec<_> = packs
            .iter()
            .map(|(region, pack)| (region.as_str(), pack.version.as_str()))
            .collect();
        assert_eq!(packs, [("south", "2"), ("west", "1")]);
        let unchanged = ReleaseManifest {
            plugins: before.plugins.clone(),
            ..after
        };
        assert_eq!(unchanged, before);
    }

    #[test]
    fn texts_can_be_replaced_and_removed() {
        let texts = |change: Value| {
            let release = apply(change, Some(&first())).expect("valid");
            (release.release_notes, release.min_supported_version)
        };
        let text = |text: &str| Some(text.to_owned());
        assert_eq!(texts(json!({})), (text("first"), text("0.9.0")));
        let change = json!({ "release_notes": null, "min_supported_version": "0.8.0" });
        assert_eq!(texts(change), (None, text("0.8.0")));
        let change = json!({ "release_notes": "second", "min_supported_version": null });
        assert_eq!(texts(change), (text("second"), None));
    }

    #[test]
    fn old_files_are_not_offered_as_a_new_version() {
        let first = first();
        // The same version for another platform.
        let change = json!({
            "core_version": "1.0.0",
            "downloads": { "macos-aarch64": file("app-1.dmg"), "linux-x86_64": null }
        });
        let release = apply(change, Some(&first)).expect("valid");
        assert_eq!(platforms(&release), ["macos-aarch64", "windows-x86_64"]);
        assert_eq!(release.release_notes.as_deref(), Some("first"));

        let change = json!({
            "core_version": "1.1.0", "downloads": { "windows-x86_64": file("app-2.exe") }
        });
        let release = apply(change, Some(&first)).expect("valid");
        assert_eq!(platforms(&release), ["windows-x86_64"]);
        assert_eq!(release.downloads["windows-x86_64"].file_name, "app-2.exe");
        assert_eq!(release.release_notes, None);
        assert_eq!(release.min_supported_version.as_deref(), Some("0.9.0"));

        // A plugin is part of the file as well.
        let change = json!({
            "plugins": { "example-plugin": { "version": "0.2.0" } },
            "downloads": { "linux-x86_64": file("app-3") }
        });
        let release = apply(change, Some(&first)).expect("valid");
        assert_eq!(platforms(&release), ["linux-x86_64"]);
        let change = json!({ "plugins": { "other-plugin": { "version": "0.1.0" } } });
        let release = apply(change, Some(&first)).expect("valid");
        assert_eq!(
            platforms(&release).len(),
            2,
            "the files do not have the new plugin yet"
        );
        assert_eq!(release.plugins.len(), 2);

        let change = json!({ "plugins": { "example-plugin": null } });
        let release = apply(change, Some(&first)).expect("valid");
        assert_eq!(release.plugins.len(), 0);
    }

    #[test]
    fn incomplete_changes_are_explained() {
        let error = apply(json!({ "release_notes": "x" }), None).unwrap_err();
        assert!(error.contains("core_version"), "{error}");
        let new_plugin = json!({ "plugins": { "other-plugin": {} } });
        let error = apply(new_plugin, Some(&first())).unwrap_err();
        assert!(error.contains("other-plugin"), "{error}");
        let error = apply(json!({ "core_versoin": "1.0.0" }), None).unwrap_err();
        assert!(error.contains("core_versoin"), "{error}");
    }
}
