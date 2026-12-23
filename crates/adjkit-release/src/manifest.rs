//! What a release server offers.

use std::collections::BTreeMap;

use adjkit_core::identity::{PluginId, is_slug};
use adjkit_core::is_secure_url;
use adjkit_core::time::parse_rfc3339_epoch_secs;
use serde::{Deserialize, Serialize};

use crate::{Checksum, ReleaseError, is_file_name, is_version};

/// Version of the manifest format.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

const MAX_URL_LEN: usize = 2_048;
const SHA256_HEX_LEN: usize = 64;

/// Newest versions of one application, its plugins, and their data.
///
/// Fields that this version does not know are ignored, so that manifests can grow without
/// breaking applications that are already in use.
///
/// ```
/// use adjkit_release::ReleaseManifest;
///
/// let manifest = ReleaseManifest::from_json(
///     r#"{
///         "schema_version": 1,
///         "app_id": "sample-app",
///         "generated_at": "2026-01-31T12:00:00Z",
///         "core_version": "1.2.0",
///         "downloads": {
///             "windows-x86_64": {
///                 "file_name": "sample-app-1.2.0.exe",
///                 "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
///                 "size_bytes": 3
///             }
///         },
///         "plugins": {
///             "example-plugin": {
///                 "version": "0.3.0",
///                 "data_packs": {
///                     "default": {
///                         "version": "100",
///                         "file_name": "example-plugin-default-100.pack",
///                         "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
///                         "size_bytes": 3,
///                         "url": "https://downloads.example.com/100.pack"
///                     }
///                 }
///             }
///         }
///     }"#,
/// )?;
/// assert_eq!(manifest.downloads["windows-x86_64"].size_bytes, 3);
/// # Ok::<_, adjkit_release::ReleaseError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    /// Always [`MANIFEST_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Application that the manifest is for. One server may serve several.
    pub app_id: String,
    /// When the manifest was made, in RFC 3339. Applications refuse to go back to an older one.
    pub generated_at: String,
    /// Newest version of the application itself.
    pub core_version: String,
    /// What is new, for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    /// Oldest version of the application that still works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_supported_version: Option<String>,
    /// Executables of the newest version by platform, see [`current_platform`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub downloads: BTreeMap<String, Artifact>,
    /// Newest versions of the plugins.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<PluginId, PluginRelease>,
    /// Known problems and announcements.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<Advisory>,
}

/// A file that can be downloaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// Name of the file, see [`is_file_name`].
    pub file_name: String,
    /// SHA-256 checksum in hexadecimal digits.
    pub sha256: String,
    /// Size of the file.
    pub size_bytes: u64,
    /// Where to download the file, unless the release server has it. See [`is_secure_url`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Newest version of a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRelease {
    /// Version of the plugin in the newest application.
    pub version: String,
    /// Data for the plugin by region. Plugins with a single set of data can call it `default`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data_packs: BTreeMap<String, DataPackRelease>,
}

/// Newest data for one plugin and region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataPackRelease {
    /// Version of the data.
    pub version: String,
    /// Archive made by [`crate::pack_folder`].
    #[serde(flatten)]
    pub artifact: Artifact,
}

/// How bad a problem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Good to know.
    Info,
    /// Something works worse than usual.
    Degraded,
    /// Something does not work.
    Broken,
}

/// Tells people about a problem without a new version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advisory {
    /// Short name, so that people can hide an advisory they know. See [`is_slug`].
    pub id: String,
    /// How bad it is.
    pub severity: Severity,
    /// What people need to know, in a sentence or two.
    pub summary: String,
    /// Page with more information. See [`is_secure_url`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Who needs to know. One match is enough, and an empty list means everyone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affects: Vec<Affected>,
}

/// Versions with a problem. Everything that is given has to match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Affected {
    /// The application is older than this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_below: Option<String>,
    /// This plugin is enabled. The other conditions below are about this plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<PluginId>,
    /// The plugin is older than this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_below: Option<String>,
    /// The plugin uses this region.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The plugin has, or needs, one of these versions of its data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_versions: Vec<String>,
}

/// Returns the name of the platform that this program was built for, such as `windows-x86_64`.
#[must_use]
pub fn current_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

impl ReleaseManifest {
    /// Creates a manifest that offers no files yet.
    #[must_use]
    pub fn new(
        app_id: impl Into<String>,
        core_version: impl Into<String>,
        generated_at: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            app_id: app_id.into(),
            generated_at: generated_at.into(),
            core_version: core_version.into(),
            release_notes: None,
            min_supported_version: None,
            downloads: BTreeMap::new(),
            plugins: BTreeMap::new(),
            advisories: Vec::new(),
        }
    }

    /// Reads and checks a manifest.
    ///
    /// This does not tell who wrote it; see [`crate::SignedManifest::verify`] for that.
    ///
    /// # Errors
    ///
    /// Returns an error if the text is not a manifest, has a newer format, or breaks a rule.
    pub fn from_json(text: &str) -> Result<Self, ReleaseError> {
        #[derive(Deserialize)]
        struct Format {
            schema_version: u32,
        }
        // Another format may look completely different, so its number is all that can be read.
        let Format { schema_version } = serde_json::from_str(text)?;
        if schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(ReleaseError::UnsupportedFormat(schema_version));
        }
        let manifest: Self = serde_json::from_str(text)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Checks that all names, versions, checksums, and addresses are well-formed.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::InvalidField`] with the path of the first bad field, or
    /// [`ReleaseError::UnsupportedFormat`].
    pub fn validate(&self) -> Result<(), ReleaseError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(ReleaseError::UnsupportedFormat(self.schema_version));
        }
        ensure(is_slug(&self.app_id), || "app_id".to_owned())?;
        ensure(self.generated_epoch_secs().is_some(), || {
            "generated_at".to_owned()
        })?;
        ensure(is_version(&self.core_version), || "core_version".to_owned())?;
        ensure(
            is_version_or_none(self.min_supported_version.as_ref()),
            || "min_supported_version".to_owned(),
        )?;
        for (platform, artifact) in &self.downloads {
            let path = format!("downloads.{platform}");
            ensure(is_slug(platform), || path.clone())?;
            artifact.validate(&path)?;
        }
        for (plugin_id, plugin) in &self.plugins {
            let path = format!("plugins.{plugin_id}");
            ensure(is_version(&plugin.version), || format!("{path}.version"))?;
            for (region, pack) in &plugin.data_packs {
                let path = format!("{path}.data_packs.{region}");
                ensure(is_slug(region), || path.clone())?;
                ensure(is_version(&pack.version), || format!("{path}.version"))?;
                pack.artifact.validate(&path)?;
            }
        }
        for advisory in &self.advisories {
            advisory.validate()?;
        }
        Ok(())
    }

    /// Returns when the manifest was made, in seconds since the Unix epoch.
    #[must_use]
    pub fn generated_epoch_secs(&self) -> Option<i64> {
        parse_rfc3339_epoch_secs(&self.generated_at)
    }

    /// Returns every file that the manifest mentions.
    pub fn artifacts(&self) -> impl Iterator<Item = &Artifact> {
        let packs = self
            .plugins
            .values()
            .flat_map(|plugin| plugin.data_packs.values());
        self.downloads
            .values()
            .chain(packs.map(|pack| &pack.artifact))
    }
}

impl Artifact {
    /// Describes a file that the release server has.
    #[must_use]
    pub fn new(file_name: impl Into<String>, checksum: &Checksum) -> Self {
        Self {
            file_name: file_name.into(),
            sha256: checksum.sha256.clone(),
            size_bytes: checksum.size_bytes,
            url: None,
        }
    }

    fn validate(&self, path: &str) -> Result<(), ReleaseError> {
        let is_sha256 = self.sha256.len() == SHA256_HEX_LEN
            && self.sha256.bytes().all(|byte| byte.is_ascii_hexdigit());
        ensure(is_file_name(&self.file_name), || {
            format!("{path}.file_name")
        })?;
        ensure(is_sha256, || format!("{path}.sha256"))?;
        ensure(self.size_bytes > 0, || format!("{path}.size_bytes"))?;
        ensure(is_url_or_none(self.url.as_ref()), || format!("{path}.url"))
    }
}

impl Advisory {
    fn validate(&self) -> Result<(), ReleaseError> {
        let path = format!("advisories.{}", self.id);
        ensure(is_slug(&self.id), || "advisories.id".to_owned())?;
        ensure(!self.summary.trim().is_empty(), || {
            format!("{path}.summary")
        })?;
        ensure(is_url_or_none(self.url.as_ref()), || format!("{path}.url"))?;
        ensure(self.affects.iter().all(Affected::is_valid), || {
            format!("{path}.affects")
        })
    }
}

impl Affected {
    fn is_valid(&self) -> bool {
        let needs_plugin =
            self.plugin_below.is_some() || self.region.is_some() || !self.data_versions.is_empty();
        // An entry without any condition is probably a typing error, and would match everyone.
        (self.plugin_id.is_some() || (self.core_below.is_some() && !needs_plugin))
            && is_version_or_none(self.core_below.as_ref())
            && is_version_or_none(self.plugin_below.as_ref())
            && self.region.as_ref().is_none_or(|region| is_slug(region))
            && self.data_versions.iter().all(|version| is_version(version))
    }
}

fn ensure(is_valid: bool, path: impl FnOnce() -> String) -> Result<(), ReleaseError> {
    if is_valid {
        Ok(())
    } else {
        Err(ReleaseError::InvalidField(path()))
    }
}

fn is_version_or_none(version: Option<&String>) -> bool {
    version.is_none_or(|version| is_version(version))
}

fn is_url_or_none(url: Option<&String>) -> bool {
    // People may download a file by hand, and then nothing compares its checksum.
    url.is_none_or(|url| url.len() <= MAX_URL_LEN && is_secure_url(url))
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::{Value, json};

    use super::*;

    const SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    /// A manifest that uses every field.
    pub(crate) fn complete() -> Value {
        json!({
            "schema_version": 1,
            "app_id": "sample-app",
            "generated_at": "2026-01-31T12:00:00Z",
            "core_version": "1.2.0",
            "release_notes": "Faster search",
            "min_supported_version": "1.0.0",
            "downloads": {
                "windows-x86_64": {
                    "file_name": "sample-app-1.2.0.exe", "sha256": SHA256, "size_bytes": 3
                }
            },
            "plugins": {
                "example-plugin": {
                    "version": "0.3.0",
                    "data_packs": {
                        "default": {
                            "version": "100",
                            "file_name": "data-100.pack",
                            "sha256": SHA256,
                            "size_bytes": 3,
                            "url": "https://downloads.example.com/data-100.pack"
                        }
                    }
                }
            },
            "advisories": [{
                "id": "slow-search",
                "severity": "degraded",
                "summary": "Searching is slow with new data.",
                "url": "https://example.com/slow-search",
                "affects": [
                    { "core_below": "1.1.0" },
                    { "plugin_id": "example-plugin", "region": "default", "data_versions": ["100"] }
                ]
            }]
        })
    }

    fn parse(manifest: &Value) -> Result<ReleaseManifest, ReleaseError> {
        ReleaseManifest::from_json(&manifest.to_string())
    }

    #[test]
    fn a_complete_manifest_keeps_its_content() {
        let manifest = parse(&complete()).expect("valid");
        assert_eq!(serde_json::to_value(&manifest).unwrap(), complete());
        let files: Vec<&str> = manifest
            .artifacts()
            .map(|artifact| artifact.file_name.as_str())
            .collect();
        assert_eq!(files, ["sample-app-1.2.0.exe", "data-100.pack"]);
    }

    #[test]
    fn newer_manifests_may_have_more_fields_but_not_another_format() {
        let mut manifest = complete();
        manifest["mascot"] = json!("owl");
        manifest["advisories"][0]["affects"][0]["mood"] = json!("sleepy");
        assert!(parse(&manifest).is_ok());

        let other_format = json!({ "schema_version": 2, "app_id": ["changed"] });
        assert!(matches!(
            parse(&other_format),
            Err(ReleaseError::UnsupportedFormat(2))
        ));
        assert!(matches!(parse(&json!([])), Err(ReleaseError::Malformed(_))));
    }

    #[test]
    fn bad_fields_are_refused_by_name() {
        let pack = "/plugins/example-plugin/data_packs/default";
        let changes = [
            ("/app_id", json!("../sample"), "app_id"),
            ("/generated_at", json!("yesterday"), "generated_at"),
            ("/core_version", json!(".."), "core_version"),
            ("/min_supported_version", json!(""), "min_supported_version"),
            (
                "/downloads/windows-x86_64/file_name",
                json!("../../run.exe"),
                "downloads.windows-x86_64.file_name",
            ),
            (
                "/downloads/windows-x86_64/sha256",
                json!("abc"),
                "downloads.windows-x86_64.sha256",
            ),
            (
                "/downloads/windows-x86_64/size_bytes",
                json!(0),
                "downloads.windows-x86_64.size_bytes",
            ),
            (
                "/plugins/example-plugin/version",
                json!("a/b"),
                "plugins.example-plugin.version",
            ),
            (
                &format!("{pack}/version"),
                json!("../100"),
                "plugins.example-plugin.data_packs.default.version",
            ),
            (
                &format!("{pack}/url"),
                json!("file:///etc/passwd"),
                "plugins.example-plugin.data_packs.default.url",
            ),
            (
                &format!("{pack}/url"),
                json!("http://downloads.example.com/data-100.pack"),
                "plugins.example-plugin.data_packs.default.url",
            ),
            (
                "/advisories/0/summary",
                json!(" "),
                "advisories.slow-search.summary",
            ),
            (
                "/advisories/0/affects/0",
                json!({}),
                "advisories.slow-search.affects",
            ),
            (
                "/advisories/0/affects/0",
                json!({ "core_below": "1.0", "data_versions": ["100"] }),
                "advisories.slow-search.affects",
            ),
        ];
        for (pointer, value, field) in changes {
            let mut manifest = complete();
            *manifest.pointer_mut(pointer).expect(pointer) = value;
            match parse(&manifest) {
                Err(ReleaseError::InvalidField(actual)) => assert_eq!(actual, field),
                other => panic!("{field}: {other:?}"),
            }
        }

        for key in ["downloads", "data_packs"] {
            let renamed = complete().to_string();
            let renamed = match key {
                "downloads" => renamed.replace("windows-x86_64", "../windows"),
                _ => renamed.replace("\"default\":{", "\"../default\":{"),
            };
            let error = ReleaseManifest::from_json(&renamed).unwrap_err();
            assert!(error.to_string().contains(".."), "{error}");
        }
    }
}
