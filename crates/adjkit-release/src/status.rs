//! What a release means for one installation.

use std::collections::BTreeMap;

use adjkit_core::identity::PluginId;
use serde::Serialize;

use crate::{
    Advisory, Affected, Artifact, DataPackRelease, ReleaseManifest, Severity, compare_versions,
    is_newer,
};

/// Versions that are in use on this computer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalVersions {
    /// Version of the application.
    pub core_version: String,
    /// Platform of the application, see [`crate::current_platform`].
    pub platform: String,
    /// Plugins that are enabled. Updates of other plugins do not matter here.
    pub plugins: BTreeMap<PluginId, LocalPlugin>,
}

/// An enabled plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalPlugin {
    /// Version of the plugin.
    pub version: String,
    /// Regions that the plugin needs data for.
    pub data: BTreeMap<String, LocalData>,
}

/// Data for one plugin and region.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalData {
    /// Version that is installed.
    pub installed: Option<String>,
    /// Checksum of the installed archive, if known.
    pub sha256: Option<String>,
    /// The only version that is any good, if the application knows. Without one, newer is better.
    pub wanted: Option<String>,
    /// Archive that turned out not to work here.
    pub refused: Option<RefusedPack>,
}

/// A data pack that does not work here. Downloading it again would not help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedPack {
    /// Checksum of the archive. A new pack gets a new chance.
    pub sha256: String,
    /// What was wrong with it.
    pub reason: String,
}

impl LocalData {
    /// Returns whether `pack` should replace the installed data.
    ///
    /// A newer pack is no good while the application needs exactly the older version. A pack that
    /// was published again under the same version replaces the earlier one.
    #[must_use]
    pub fn needs(&self, pack: &DataPackRelease) -> bool {
        let is_wanted = self
            .wanted
            .as_ref()
            .is_none_or(|wanted| *wanted == pack.version);
        if !is_wanted || self.refusal_of(pack).is_some() {
            return false;
        }
        match &self.installed {
            None => true,
            Some(installed) if *installed == pack.version => self
                .sha256
                .as_ref()
                .is_some_and(|sha256| !sha256.eq_ignore_ascii_case(&pack.artifact.sha256)),
            Some(_) if self.wanted.is_some() => true,
            Some(installed) => compare_versions(&pack.version, installed).is_ge(),
        }
    }

    fn refusal_of(&self, pack: &DataPackRelease) -> Option<&RefusedPack> {
        let refused = self.refused.as_ref()?;
        let is_same = refused.sha256.eq_ignore_ascii_case(&pack.artifact.sha256);
        is_same.then_some(refused)
    }

    fn is_good(&self) -> bool {
        self.installed.is_some() && (self.wanted.is_none() || self.wanted == self.installed)
    }
}

/// What a release means for this installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseStatus {
    /// When the manifest was made, in RFC 3339. If this is long ago, there may be newer versions
    /// that do not reach this computer.
    pub generated_at: String,
    /// Newest version of the application.
    pub core_version: String,
    /// What is new, for people.
    pub release_notes: Option<String>,
    /// Whether there is a newer application, because of its core or because of a plugin. An
    /// application with an older core is never an update.
    pub update_available: bool,
    /// Enabled plugins that are newer in the newest application, with their new versions.
    pub plugin_updates: BTreeMap<PluginId, String>,
    /// Newest application for this platform. An update without it cannot be installed yet.
    pub download: Option<Artifact>,
    /// Whether this version is too old to be supported.
    pub is_unsupported: bool,
    /// Advisories that affect this installation.
    pub advisories: Vec<Advisory>,
    /// The worst of these advisories.
    pub highest_severity: Option<Severity>,
}

impl ReleaseStatus {
    /// Compares a manifest with what is in use here.
    #[must_use]
    pub fn new(manifest: &ReleaseManifest, local: &LocalVersions) -> Self {
        let plugin_updates: BTreeMap<PluginId, String> = local
            .plugins
            .iter()
            .filter_map(|(plugin_id, plugin)| {
                let newest = &manifest.plugins.get(plugin_id)?.version;
                is_newer(newest, &plugin.version).then(|| (plugin_id.clone(), newest.clone()))
            })
            .collect();
        let advisories: Vec<Advisory> = manifest
            .advisories
            .iter()
            .filter(|advisory| advisory.matches(local))
            .cloned()
            .collect();
        let core = compare_versions(&manifest.core_version, &local.core_version);
        Self {
            generated_at: manifest.generated_at.clone(),
            core_version: manifest.core_version.clone(),
            release_notes: manifest.release_notes.clone(),
            update_available: core.is_gt() || (core.is_eq() && !plugin_updates.is_empty()),
            plugin_updates,
            download: manifest.downloads.get(&local.platform).cloned(),
            is_unsupported: manifest
                .min_supported_version
                .as_ref()
                .is_some_and(|oldest| is_newer(oldest, &local.core_version)),
            highest_severity: advisories.iter().map(|advisory| advisory.severity).max(),
            advisories,
        }
    }
}

/// What a settings page shows about the data for one plugin and region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DataPackStatus {
    /// Plugin that uses the data.
    pub plugin_id: PluginId,
    /// Region of the data.
    pub region: String,
    /// Version that is installed.
    pub installed: Option<String>,
    /// The only version that is any good, if the application knows.
    pub wanted: Option<String>,
    /// Version that the release server has.
    pub offered: Option<String>,
    /// What this adds up to.
    pub state: DataPackState,
    /// Why the offered version does not work here.
    pub problem: Option<String>,
}

/// Whether the data for a plugin and region is good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataPackState {
    /// The installed data is the right one.
    Current,
    /// The release server has better data.
    UpdateAvailable,
    /// The release server has other data, but it does not work here.
    Refused,
    /// There is no data, or not the version that is needed, and the release server does not have
    /// it either.
    Missing,
}

/// Compares all data that is needed here with what a manifest offers, if there is one.
#[must_use]
pub fn data_pack_status(
    manifest: Option<&ReleaseManifest>,
    local: &LocalVersions,
) -> Vec<DataPackStatus> {
    let status = |plugin_id: &PluginId, region: &String, data: &LocalData| {
        let offered = manifest.and_then(|manifest| manifest.data_pack(plugin_id, region));
        let refusal = offered.and_then(|pack| data.refusal_of(pack));
        let state = if offered.is_some_and(|pack| data.needs(pack)) {
            DataPackState::UpdateAvailable
        } else if refusal.is_some() {
            DataPackState::Refused
        } else if data.is_good() {
            DataPackState::Current
        } else {
            DataPackState::Missing
        };
        DataPackStatus {
            plugin_id: plugin_id.clone(),
            region: region.clone(),
            installed: data.installed.clone(),
            wanted: data.wanted.clone(),
            offered: offered.map(|pack| pack.version.clone()),
            state,
            problem: refusal.map(|refusal| refusal.reason.clone()),
        }
    };
    local
        .plugins
        .iter()
        .flat_map(|(plugin_id, plugin)| {
            let data = plugin.data.iter();
            data.map(move |(region, data)| status(plugin_id, region, data))
        })
        .collect()
}

impl ReleaseManifest {
    /// Returns the newest data for a plugin and region.
    #[must_use]
    pub fn data_pack(&self, plugin_id: &PluginId, region: &str) -> Option<&DataPackRelease> {
        self.plugins.get(plugin_id)?.data_packs.get(region)
    }
}

impl Advisory {
    /// Returns whether people with these versions need to know.
    #[must_use]
    pub fn matches(&self, local: &LocalVersions) -> bool {
        self.affects.is_empty() || self.affects.iter().any(|affected| affected.matches(local))
    }
}

impl Affected {
    fn matches(&self, local: &LocalVersions) -> bool {
        let is_below = |limit: Option<&String>, version: &str| {
            limit.is_none_or(|limit| is_newer(limit, version))
        };
        if !is_below(self.core_below.as_ref(), &local.core_version) {
            return false;
        }
        let Some(plugin_id) = &self.plugin_id else {
            return true;
        };
        let Some(plugin) = local.plugins.get(plugin_id) else {
            return false;
        };
        let has_data = |(region, data): (&String, &LocalData)| {
            let mut versions = data.installed.iter().chain(&data.wanted);
            self.region.as_ref().is_none_or(|wanted| wanted == region)
                && (self.data_versions.is_empty()
                    || versions.any(|version| self.data_versions.contains(version)))
        };
        let any_data = self.region.is_none() && self.data_versions.is_empty();
        is_below(self.plugin_below.as_ref(), &plugin.version)
            && (any_data || plugin.data.iter().any(has_data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Checksum;
    use crate::manifest::tests::complete;

    fn manifest() -> ReleaseManifest {
        ReleaseManifest::from_json(&complete().to_string()).expect("valid")
    }

    fn plugin_id(id: &str) -> PluginId {
        id.parse().expect("valid id")
    }

    /// An installation where everything is up to date.
    fn local() -> LocalVersions {
        let data = LocalData {
            installed: Some("100".to_owned()),
            ..LocalData::default()
        };
        let plugin = LocalPlugin {
            version: "0.3.0".to_owned(),
            data: BTreeMap::from([("default".to_owned(), data)]),
        };
        LocalVersions {
            core_version: "1.2.0".to_owned(),
            platform: "windows-x86_64".to_owned(),
            plugins: BTreeMap::from([(plugin_id("example-plugin"), plugin)]),
        }
    }

    fn plugin(local: &mut LocalVersions) -> &mut LocalPlugin {
        let plugin = local.plugins.get_mut(&plugin_id("example-plugin"));
        plugin.expect("plugin")
    }

    fn pack_sha256(manifest: &ReleaseManifest) -> String {
        let pack = manifest.data_pack(&plugin_id("example-plugin"), "default");
        pack.expect("pack").artifact.sha256.clone()
    }

    fn data(local: &mut LocalVersions) -> &mut LocalData {
        plugin(local).data.get_mut("default").expect("region")
    }

    #[test]
    fn a_newer_core_is_always_an_update() {
        let status = ReleaseStatus::new(&manifest(), &local());
        assert!(!status.update_available);
        assert!(!status.is_unsupported);
        for (version, is_unsupported) in [("1.1.9", false), ("0.9.0", true)] {
            let local = LocalVersions {
                core_version: version.to_owned(),
                ..local()
            };
            let status = ReleaseStatus::new(&manifest(), &local);
            assert!(status.update_available, "{version}");
            assert_eq!(status.is_unsupported, is_unsupported, "{version}");
            assert!(status.download.is_some());
        }
        let newer = LocalVersions {
            core_version: "1.3.0-beta".to_owned(),
            ..local()
        };
        assert!(!ReleaseStatus::new(&manifest(), &newer).update_available);
    }

    #[test]
    fn plugins_matter_only_while_they_are_enabled() {
        let mut manifest = manifest();
        let release = manifest.plugins[&plugin_id("example-plugin")].clone();
        manifest.plugins.insert(plugin_id("other-plugin"), release);
        let mut local = local();
        assert!(!ReleaseStatus::new(&manifest, &local).update_available);

        "0.2.9".clone_into(&mut plugin(&mut local).version);
        let status = ReleaseStatus::new(&manifest, &local);
        assert!(status.update_available);
        let updates = [(plugin_id("example-plugin"), "0.3.0".to_owned())];
        assert_eq!(status.plugin_updates, BTreeMap::from(updates));

        let newer_core = LocalVersions {
            core_version: "1.3.0".to_owned(),
            ..local.clone()
        };
        let status = ReleaseStatus::new(&manifest, &newer_core);
        assert!(
            !status.update_available,
            "this would bring back an old core"
        );

        local.plugins.clear();
        assert!(!ReleaseStatus::new(&manifest, &local).update_available);
    }

    #[test]
    fn an_update_may_miss_a_file_for_this_platform() {
        let local = LocalVersions {
            core_version: "1.0.0".to_owned(),
            platform: "linux-aarch64".to_owned(),
            ..local()
        };
        let status = ReleaseStatus::new(&manifest(), &local);
        assert!(status.update_available);
        assert_eq!(status.download, None);
    }

    #[test]
    fn data_is_replaced_by_newer_data_or_by_the_version_that_is_wanted() {
        let pack = |version: &str| DataPackRelease {
            version: version.to_owned(),
            artifact: Artifact::new("data.pack", &Checksum::of_bytes(version.as_bytes())),
        };
        let old_sha256 = Some(Checksum::of_bytes(b"other").sha256);
        let same_sha256 = Some(Checksum::of_bytes(b"100").sha256.to_uppercase());
        let cases = [
            // installed, its checksum, wanted, offered, expected
            (None, None, None, "100", true),
            (Some("99"), None, None, "100", true),
            (Some("101"), None, None, "100", false),
            (Some("a1b2"), None, None, "c3d4", true),
            // Published again under the same version.
            (Some("100"), None, None, "100", false),
            (Some("100"), same_sha256.clone(), None, "100", false),
            (Some("100"), old_sha256.clone(), None, "100", true),
            (Some("100"), old_sha256, Some("100"), "100", true),
            // Only the wanted version is good, no matter which one is newer.
            (None, None, Some("99"), "100", false),
            (Some("98"), None, Some("99"), "100", false),
            (Some("98"), None, Some("100"), "99", false),
            (Some("101"), None, Some("100"), "100", true),
            (Some("99"), None, Some("100"), "100", true),
            (Some("100"), None, Some("100"), "100", false),
        ];
        for (installed, sha256, wanted, offered, expected) in cases {
            let data = LocalData {
                installed: installed.map(str::to_owned),
                sha256,
                wanted: wanted.map(str::to_owned),
                refused: None,
            };
            assert_eq!(data.needs(&pack(offered)), expected, "{data:?} {offered}");
        }
    }

    #[test]
    fn the_status_of_data_says_whether_it_is_good() {
        let (manifest, mut local) = (manifest(), local());
        let state = |manifest, local: &LocalVersions| {
            let status = data_pack_status(manifest, local);
            assert_eq!(status.len(), 1);
            (status[0].state, status[0].offered.clone())
        };
        let offered = Some("100".to_owned());
        assert_eq!(
            state(Some(&manifest), &local),
            (DataPackState::Current, offered.clone())
        );
        data(&mut local).wanted = Some("101".to_owned());
        assert_eq!(
            state(Some(&manifest), &local),
            (DataPackState::Missing, offered.clone())
        );
        data(&mut local).wanted = None;
        data(&mut local).installed = Some("99".to_owned());
        assert_eq!(
            state(Some(&manifest), &local),
            (DataPackState::UpdateAvailable, offered)
        );
        // Until there is a new file, another attempt would end the same way.
        data(&mut local).refused = Some(RefusedPack {
            sha256: pack_sha256(&manifest),
            reason: "too new".to_owned(),
        });
        let status = data_pack_status(Some(&manifest), &local);
        assert_eq!(status[0].state, DataPackState::Refused);
        assert_eq!(status[0].problem.as_deref(), Some("too new"));
        data(&mut local).refused.as_mut().unwrap().sha256 = "0".repeat(64);
        let status = data_pack_status(Some(&manifest), &local);
        assert_eq!(status[0].state, DataPackState::UpdateAvailable);

        assert_eq!(state(None, &local), (DataPackState::Current, None));
        data(&mut local).installed = None;
        assert_eq!(state(None, &local), (DataPackState::Missing, None));
    }

    #[test]
    fn advisories_reach_those_who_are_affected() {
        let affected = |affects: serde_json::Value| {
            let mut manifest = complete();
            manifest["advisories"][0]["affects"] = affects;
            let manifest = ReleaseManifest::from_json(&manifest.to_string()).expect("valid");
            let mut local = local();
            data(&mut local).wanted = Some("101".to_owned());
            let status = ReleaseStatus::new(&manifest, &local);
            assert_eq!(
                status.highest_severity,
                status.advisories.first().map(|_| Severity::Degraded)
            );
            !status.advisories.is_empty()
        };
        let plugin = "example-plugin";
        let cases = [
            (serde_json::json!([]), true),
            (serde_json::json!([{ "core_below": "1.2.1" }]), true),
            (serde_json::json!([{ "core_below": "1.2.0" }]), false),
            (serde_json::json!([{ "plugin_id": plugin }]), true),
            (serde_json::json!([{ "plugin_id": "other-plugin" }]), false),
            (
                serde_json::json!([{ "plugin_id": plugin, "plugin_below": "0.3.0" }]),
                false,
            ),
            // The installed version, the wanted version, and neither.
            (
                serde_json::json!([{ "plugin_id": plugin, "data_versions": ["100"] }]),
                true,
            ),
            (
                serde_json::json!([{ "plugin_id": plugin, "data_versions": ["99", "101"] }]),
                true,
            ),
            (
                serde_json::json!([{ "plugin_id": plugin, "data_versions": ["99"] }]),
                false,
            ),
            (
                serde_json::json!([
                    { "plugin_id": plugin, "region": "north", "data_versions": ["100"] }
                ]),
                false,
            ),
            // All conditions of one entry, but only one of several entries.
            (
                serde_json::json!([{ "plugin_id": plugin, "core_below": "1.0.0" }]),
                false,
            ),
            (
                serde_json::json!([{ "core_below": "1.0.0" }, { "plugin_id": plugin }]),
                true,
            ),
        ];
        for (affects, expected) in cases {
            assert_eq!(affected(affects.clone()), expected, "{affects}");
        }
    }
}
