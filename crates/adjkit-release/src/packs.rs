//! Data packs that are installed on this computer.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use adjkit_core::data_dir::{rename_with_retry, write_bytes_atomic};
use adjkit_core::identity::{PluginId, is_slug, random_id};
use serde::{Deserialize, Serialize};

use crate::checksum::HashingReader;
use crate::{
    Artifact, Checksum, DataPackRelease, ReleaseError, compare_versions, is_newer, is_version,
    unpack,
};

/// Versions that are kept for each plugin and region: the one in use and one to go back to.
const KEPT_VERSIONS: usize = 2;
/// Names of the store itself start with a dot, which no version does.
const INDEX_FILE: &str = ".packs.json";
/// Something unfinished or unwanted that can be deleted at any time.
const TEMPORARY_PREFIX: &str = ".tmp-";
/// A version that is being replaced. It goes back if its replacement did not arrive.
const REPLACED_PREFIX: &str = ".old-";

/// Decides whether a data pack works with this version of the application.
///
/// Gets the unpacked pack before anything uses it. If it returns an error, the pack is not
/// installed and the current one stays.
pub type PackCheck =
    dyn Fn(&InstalledPack) -> Result<(), Box<dyn Error + Send + Sync>> + Send + Sync;

/// A data pack on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPack {
    /// Plugin that uses the data.
    pub plugin_id: PluginId,
    /// Region of the data.
    pub region: String,
    /// Version of the data.
    pub version: String,
    /// Checksum of the archive, unless it was lost.
    pub sha256: Option<String>,
    /// Folder with the files.
    pub dir: PathBuf,
}

/// Keeps the data packs of an application in one folder.
///
/// Every version has a folder of its own, `<root>/<plugin>/<region>/<version>`. A new version
/// appears there complete or not at all, even if the computer loses power in the middle. The
/// previous version stays, so that work that still reads it can finish.
///
/// All methods block. Clones share the same folder.
#[derive(Clone)]
pub struct PackStore {
    root: PathBuf,
    check: Option<Arc<PackCheck>>,
    changing: Arc<Mutex<()>>,
}

impl fmt::Debug for PackStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PackStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl PackStore {
    /// Opens a folder, which does not have to exist yet. Cleans up after a crash.
    #[must_use]
    pub fn open(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        for plugin in subfolders(&root) {
            for region in subfolders(&plugin) {
                repair(&region);
            }
        }
        Self {
            root,
            check: None,
            changing: Arc::default(),
        }
    }

    /// Lets the application refuse packs that it cannot use, see [`PackCheck`].
    #[must_use]
    pub fn with_check(
        mut self,
        check: impl Fn(&InstalledPack) -> Result<(), Box<dyn Error + Send + Sync>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.check = Some(Arc::new(check));
        self
    }

    /// Returns the pack that is in use for a plugin and region.
    #[must_use]
    pub fn current(&self, plugin_id: &PluginId, region: &str) -> Option<InstalledPack> {
        let folder = self.folder(plugin_id, region).ok()?;
        let _changing = self.lock();
        let index = Index::load(&folder);
        let version = if is_installed(&folder, &index.current) {
            index.current.clone()
        } else {
            // Without the index, the newest version is the best guess.
            versions(&folder).pop()?
        };
        Some(InstalledPack {
            plugin_id: plugin_id.clone(),
            region: region.to_owned(),
            sha256: index.sha256.get(&version).cloned(),
            dir: folder.join(&version),
            version,
        })
    }

    /// Unpacks an archive and uses it from now on.
    ///
    /// # Errors
    ///
    /// Returns an error if the archive is not exactly the file that `release` describes, cannot
    /// be unpacked, or is refused by the [`PackCheck`]. The current pack stays in use then.
    pub fn install(
        &self,
        plugin_id: &PluginId,
        region: &str,
        release: &DataPackRelease,
        archive: impl Read,
    ) -> Result<InstalledPack, ReleaseError> {
        let folder = self.folder(plugin_id, region)?;
        let version = &release.version;
        if !is_version(version) {
            return Err(ReleaseError::InvalidField("version".to_owned()));
        }
        let unpacked = Temporary::new(&folder);
        let mut archive = HashingReader::new(archive);
        unpack(&mut archive, &unpacked.path)?;
        // Anything after the packed files belongs to the file as well.
        io::copy(&mut archive, &mut io::sink()).map_err(ReleaseError::io(&unpacked.path))?;
        let checksum = archive.finish();
        release.artifact.verify(&checksum)?;
        let mut pack = InstalledPack {
            plugin_id: plugin_id.clone(),
            region: region.to_owned(),
            version: version.clone(),
            sha256: Some(checksum.sha256.clone()),
            dir: unpacked.path.clone(),
        };
        if let Some(check) = &self.check {
            check(&pack).map_err(ReleaseError::PackRefused)?;
        }

        pack.dir = folder.join(version);
        let _changing = self.lock();
        settle_replaced(&folder);
        let replaced = folder.join(format!("{REPLACED_PREFIX}{version}"));
        let is_replacement = pack.dir.exists();
        if is_replacement {
            rename_with_retry(&pack.dir, &replaced).map_err(ReleaseError::io(&pack.dir))?;
        }
        let put_in_place = || -> io::Result<()> {
            rename_with_retry(&unpacked.path, &pack.dir)?;
            let mut index = Index::load(&folder);
            index.current.clone_from(version);
            index.sha256.insert(version.clone(), checksum.sha256);
            index.save(&folder)
        };
        if let Err(error) = put_in_place() {
            if pack.dir.exists() {
                discard(&pack.dir);
            }
            if is_replacement {
                let _ = rename_with_retry(&replaced, &pack.dir);
            }
            return Err(ReleaseError::io(&pack.dir)(error));
        }
        settle_replaced(&folder);
        prune(&folder, version);
        Ok(pack)
    }

    /// Installs a pack that is part of the application, unless the installed one is as new.
    ///
    /// Call this at the start, so that the application works before its first download.
    ///
    /// # Errors
    ///
    /// Returns an error if the archive cannot be installed, see [`Self::install`].
    pub fn install_baseline(
        &self,
        plugin_id: &PluginId,
        region: &str,
        version: &str,
        archive: &[u8],
    ) -> Result<InstalledPack, ReleaseError> {
        if let Some(current) = self.current(plugin_id, region)
            && !is_newer(version, &current.version)
        {
            return Ok(current);
        }
        let release = DataPackRelease {
            version: version.to_owned(),
            artifact: Artifact::new("baseline", &Checksum::of_bytes(archive)),
        };
        self.install(plugin_id, region, &release, archive)
    }

    /// Goes to another version that is still on this computer. Returns `None` if it is not.
    ///
    /// # Errors
    ///
    /// Returns an error if the change cannot be stored.
    pub fn switch_to(
        &self,
        plugin_id: &PluginId,
        region: &str,
        version: &str,
    ) -> Result<Option<InstalledPack>, ReleaseError> {
        let folder = self.folder(plugin_id, region)?;
        {
            let _changing = self.lock();
            if !is_version(version) || !is_installed(&folder, version) {
                return Ok(None);
            }
            let mut index = Index::load(&folder);
            version.clone_into(&mut index.current);
            index.save(&folder).map_err(ReleaseError::io(&folder))?;
        }
        Ok(self.current(plugin_id, region))
    }

    fn folder(&self, plugin_id: &PluginId, region: &str) -> Result<PathBuf, ReleaseError> {
        if !is_slug(region) {
            return Err(ReleaseError::InvalidField("region".to_owned()));
        }
        Ok(self.root.join(plugin_id.as_str()).join(region))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.changing.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Which version is in use, and what is known about the others.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    current: String,
    /// Checksums of the archives by version.
    #[serde(default)]
    sha256: BTreeMap<String, String>,
}

impl Index {
    fn load(folder: &Path) -> Self {
        let Ok(content) = fs::read(folder.join(INDEX_FILE)) else {
            return Self::default();
        };
        serde_json::from_slice(&content).unwrap_or_else(|error| {
            tracing::warn!(%error, "the index of the data packs is damaged");
            Self::default()
        })
    }

    fn save(&mut self, folder: &Path) -> io::Result<()> {
        self.sha256
            .retain(|version, _| is_installed(folder, version));
        let content = serde_json::to_vec_pretty(self)?;
        write_bytes_atomic(&folder.join(INDEX_FILE), &content)
    }
}

/// A folder that is deleted unless it was moved away in the meantime.
struct Temporary {
    path: PathBuf,
}

impl Temporary {
    fn new(parent: &Path) -> Self {
        Self {
            path: parent.join(format!("{TEMPORARY_PREFIX}{}", random_id())),
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Finishes or undoes what a crash interrupted. Only for the start, because an installation that
/// is running has unfinished files as well.
fn repair(folder: &Path) {
    settle_replaced(folder);
    for path in entries(folder) {
        let name = file_name(&path);
        if name.starts_with(TEMPORARY_PREFIX) {
            let _ = fs::remove_dir_all(&path);
        } else if name.starts_with(INDEX_FILE) && name.strip_suffix(".tmp").is_some() {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Deletes versions that were replaced, and puts them back if the replacement is missing.
fn settle_replaced(folder: &Path) {
    for path in entries(folder) {
        let name = file_name(&path);
        let Some(version) = name.strip_prefix(REPLACED_PREFIX) else {
            continue;
        };
        let place = folder.join(version);
        if place.exists() {
            discard(&path);
        } else if let Err(error) = rename_with_retry(&path, &place) {
            tracing::warn!(%error, version, "cannot restore a data pack");
        }
    }
}

/// Deletes the oldest versions, but never the current one.
fn prune(folder: &Path, current: &str) {
    let mut others = versions(folder);
    others.retain(|version| version != current);
    let surplus = (others.len() + 1).saturating_sub(KEPT_VERSIONS);
    for version in others.iter().take(surplus) {
        discard(&folder.join(version));
    }
}

/// Deletes a folder. Renames it first, so that there is never a version with missing files.
///
/// On Windows that fails while a file in it is open. The folder stays complete then, and the
/// next change tries again.
fn discard(path: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    let temporary = Temporary::new(parent);
    if let Err(error) = fs::rename(path, &temporary.path) {
        tracing::debug!(%error, "an old data pack is still in use");
    }
}

fn is_installed(folder: &Path, version: &str) -> bool {
    !version.is_empty() && is_version(version) && folder.join(version).is_dir()
}

/// Returns the versions in `folder`, oldest first.
fn versions(folder: &Path) -> Vec<String> {
    let mut versions: Vec<String> = subfolders(folder)
        .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
        .filter(|name| is_version(name))
        .collect();
    versions.sort_by(|left, right| compare_versions(left, right));
    versions
}

fn file_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

fn subfolders(folder: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    entries(folder).filter(|path| path.is_dir())
}

fn entries(folder: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let entries = fs::read_dir(folder).into_iter().flatten();
    entries.filter_map(|entry| Some(entry.ok()?.path()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::tests::raw_archive;

    const REGION: &str = "default";

    fn plugin() -> PluginId {
        "example-plugin".parse().expect("valid id")
    }

    /// An archive with one file, and its description.
    fn pack(version: &str, content: &str) -> (DataPackRelease, Vec<u8>) {
        let archive = raw_archive(1, &[(b"data.txt", content.as_bytes())], b"");
        let release = DataPackRelease {
            version: version.to_owned(),
            artifact: Artifact::new("data.pack", &Checksum::of_bytes(&archive)),
        };
        (release, archive)
    }

    fn install(store: &PackStore, version: &str, content: &str) -> InstalledPack {
        let (release, archive) = pack(version, content);
        store
            .install(&plugin(), REGION, &release, &archive[..])
            .expect("install")
    }

    /// Describes the pack that is in use.
    fn current(store: &PackStore) -> String {
        let Some(pack) = store.current(&plugin(), REGION) else {
            return "none".to_owned();
        };
        let content = fs::read_to_string(pack.dir.join("data.txt")).expect("read");
        let suffix = if pack.sha256.is_some() {
            ""
        } else {
            ", checksum lost"
        };
        format!("{}: {content}{suffix}", pack.version)
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = entries(folder).map(|path| file_name(&path)).collect();
        names.sort();
        names
    }

    fn region_folder(root: &Path) -> PathBuf {
        root.join("example-plugin").join(REGION)
    }

    #[test]
    fn the_newest_two_versions_stay() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PackStore::open(dir.path());
        assert_eq!(current(&store), "none");
        for version in ["9", "10", "11"] {
            let pack = install(&store, version, version);
            assert_eq!(pack.dir, region_folder(dir.path()).join(version));
            assert_eq!(current(&store), format!("{version}: {version}"));
        }
        assert_eq!(
            names(&region_folder(dir.path())),
            [INDEX_FILE, "10", "11"],
            "nothing else is left"
        );
        assert_eq!(current(&PackStore::open(dir.path())), "11: 11");
        assert_eq!(store.current(&plugin(), "other"), None);
        assert_eq!(store.current(&plugin(), "../default"), None);
    }

    #[test]
    fn an_older_version_can_be_used_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PackStore::open(dir.path());
        install(&store, "10", "ten");
        install(&store, "11", "eleven");
        let pack = store.switch_to(&plugin(), REGION, "10").expect("switch");
        assert_eq!(pack.expect("still there").version, "10");
        assert_eq!(current(&store), "10: ten");
        for missing in ["9", "", "..", ".packs.json"] {
            assert_eq!(store.switch_to(&plugin(), REGION, missing).unwrap(), None);
        }
        assert_eq!(current(&store), "10: ten");

        // The version in use survives even if it is the oldest.
        install(&store, "12", "twelve");
        store.switch_to(&plugin(), REGION, "11").unwrap();
        install(&store, "9", "nine");
        assert_eq!(current(&store), "9: nine");
        assert_eq!(names(&region_folder(dir.path())), [INDEX_FILE, "12", "9"]);
    }

    #[test]
    fn a_version_can_be_published_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PackStore::open(dir.path());
        install(&store, "10", "with a mistake");
        install(&store, "10", "without");
        assert_eq!(current(&store), "10: without");
        assert_eq!(names(&region_folder(dir.path())), [INDEX_FILE, "10"]);
    }

    #[test]
    fn nothing_changes_if_a_pack_is_not_what_it_should_be() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PackStore::open(dir.path()).with_check(|pack| {
            assert!(pack.dir.join("data.txt").exists(), "already unpacked");
            if pack.version == "12" {
                return Err("needs a newer application".into());
            }
            Ok(())
        });
        install(&store, "10", "ten");
        let refused = |release: &DataPackRelease, archive: &[u8]| {
            let error = store
                .install(&plugin(), REGION, release, archive)
                .expect_err("must be refused");
            assert_eq!(current(&store), "10: ten");
            assert_eq!(names(&region_folder(dir.path())), [INDEX_FILE, "10"]);
            error
        };

        let (release, mut archive) = pack("11", "eleven");
        let (_, other) = pack("11", "e1even");
        assert!(matches!(
            refused(&release, &other),
            ReleaseError::WrongChecksum | ReleaseError::WrongSize { .. }
        ));
        archive.push(0);
        assert!(matches!(
            refused(&release, &archive),
            ReleaseError::WrongSize { .. }
        ));
        archive.truncate(archive.len() / 2);
        refused(&release, &archive);
        let (release, archive) = pack("12", "twelve");
        let error = refused(&release, &archive);
        assert!(error.to_string().contains("newer application"), "{error}");
        let (release, archive) = pack("../11", "eleven");
        refused(&release, &archive);
        assert!(
            store
                .install(&plugin(), "../default", &release, &archive[..])
                .is_err()
        );
    }

    /// Puts something in the way of the index, so that the last step of an installation fails.
    #[test]
    fn a_failure_in_the_last_step_brings_the_old_version_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PackStore::open(dir.path());
        install(&store, "10", "ten");
        let folder = region_folder(dir.path());
        fs::remove_file(folder.join(INDEX_FILE)).expect("remove");
        fs::create_dir_all(folder.join(INDEX_FILE).join("full")).expect("block");

        for version in ["10", "11"] {
            let (release, archive) = pack(version, "new");
            let result = store.install(&plugin(), REGION, &release, &archive[..]);
            assert!(result.is_err());
            assert_eq!(names(&folder), [INDEX_FILE, "10"], "{version}");
            let content = fs::read_to_string(folder.join("10").join("data.txt")).unwrap();
            assert_eq!(content, "ten");
        }
    }

    #[test]
    fn a_crash_at_any_step_leaves_a_complete_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = region_folder(dir.path());
        let crashed = |name: &str, content: &str| {
            fs::create_dir_all(folder.join(name)).unwrap();
            fs::write(folder.join(name).join("data.txt"), content).unwrap();
        };

        // While unpacking the first version.
        crashed(".tmp-1", "part of ten");
        assert_eq!(current(&PackStore::open(dir.path())), "none");
        assert_eq!(entries(&folder).count(), 0);

        // After the old version was moved away and before the new one was there.
        crashed(".old-10", "ten");
        crashed(".tmp-1", "new ten");
        fs::write(folder.join(".packs.json.1.1.tmp"), "{").unwrap();
        let store = PackStore::open(dir.path());
        assert_eq!(names(&folder), ["10"]);
        assert_eq!(current(&store), "10: ten, checksum lost");

        // After the new version was there and before the old one was gone.
        crashed(".old-10", "old ten");
        let store = PackStore::open(dir.path());
        assert_eq!(current(&store), "10: ten, checksum lost");
        assert_eq!(names(&folder), ["10"]);

        // Between the new version and the index: the next check installs it again.
        install(&store, "10", "ten");
        crashed("11", "eleven");
        assert_eq!(current(&PackStore::open(dir.path())), "10: ten");
    }

    #[test]
    fn a_damaged_index_does_not_hide_the_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PackStore::open(dir.path());
        install(&store, "9", "nine");
        install(&store, "10", "ten");
        let index = region_folder(dir.path()).join(INDEX_FILE);
        for content in ["{", r#"{ "current": "../9" }"#, r#"{ "current": "8" }"#] {
            fs::write(&index, content).expect("write");
            assert_eq!(current(&store), "10: ten, checksum lost", "{content}");
        }
    }

    #[test]
    fn the_baseline_only_replaces_older_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PackStore::open(dir.path());
        let baseline = |version: &str, content: &str| {
            let (_, archive) = pack(version, content);
            store
                .install_baseline(&plugin(), REGION, version, &archive)
                .expect("install");
            current(&store)
        };
        assert_eq!(baseline("10", "ten"), "10: ten");
        assert_eq!(baseline("10", "another ten"), "10: ten");
        assert_eq!(baseline("9", "nine"), "10: ten");
        assert_eq!(baseline("11", "eleven"), "11: eleven");
        assert!(
            store
                .install_baseline(&plugin(), REGION, "12", b"damaged")
                .is_err()
        );
        assert_eq!(current(&store), "11: eleven");
    }
}
