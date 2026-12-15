//! Resolving, relocating, and pruning the application data directory.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Name of the bootstrap configuration file stored in the configuration root.
pub const BOOTSTRAP_CONFIG_FILE: &str = "config.json";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Errors returned by data directory operations.
#[derive(Debug, thiserror::Error)]
pub enum DataDirError {
    /// An underlying filesystem operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// A portable data directory cannot be relocated.
    #[error("cannot relocate a portable data directory")]
    PortableRelocationUnsupported,
    /// The requested relocation target is invalid.
    #[error("invalid target directory: {0}")]
    InvalidTarget(String),
    /// Serializing or deserializing configuration failed.
    #[error("serialization error: {0}")]
    Serialization(String),
}

/// Describes application directory naming and configuration conventions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDirSpec {
    /// Directory name used under the OS configuration root.
    pub app_dir_name: String,
    /// Directory name used for a portable data directory beside the executable.
    pub portable_dir_name: String,
    /// Optional environment variable that overrides the data directory.
    pub env_override_var: Option<String>,
    /// Subdirectories that hold mutable data and are copied during relocation.
    pub mutable_subdirs: Vec<String>,
}

impl DataDirSpec {
    /// Creates a new specification with the given directory names.
    #[must_use]
    pub fn new(app_dir_name: impl Into<String>, portable_dir_name: impl Into<String>) -> Self {
        Self {
            app_dir_name: app_dir_name.into(),
            portable_dir_name: portable_dir_name.into(),
            env_override_var: None,
            mutable_subdirs: Vec::new(),
        }
    }
}

/// Persistent bootstrap configuration stored in the configuration root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapConfig {
    /// Explicitly configured data directory, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
}

impl BootstrapConfig {
    /// Loads the configuration from `path`, returning the default on missing or invalid input.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Saves the configuration atomically to `path`.
    ///
    /// # Errors
    ///
    /// Returns [`DataDirError::Serialization`] if the configuration cannot be serialized, or
    /// [`DataDirError::Io`] if the file cannot be written.
    pub fn save(&self, path: &Path) -> Result<(), DataDirError> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| DataDirError::Serialization(err.to_string()))?;
        write_bytes_atomic(path, &bytes)?;
        Ok(())
    }
}

/// Source that determined the active data directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataDirSource {
    /// Explicitly provided by the caller.
    Explicit,
    /// Provided by an environment variable override.
    Env,
    /// Portable directory located beside the executable.
    Portable,
    /// Loaded from the bootstrap configuration file.
    BootstrapConfig,
    /// Default OS configuration root.
    DefaultOs,
}

/// Resolved data directory information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataDirInfo {
    /// Active data directory.
    pub data_dir: PathBuf,
    /// Whether the active directory is portable.
    pub portable: bool,
    /// How the active directory was selected.
    pub source: DataDirSource,
    /// Location of the bootstrap configuration file.
    pub bootstrap_config_path: PathBuf,
}

/// Writes `bytes` atomically to `path`.
///
/// Creates missing parent directories, writes to a unique temporary sibling, flushes and
/// syncs it, then renames it onto `path`.
///
/// # Errors
///
/// Returns an [`io::Error`] if any filesystem operation fails.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .map_or_else(|| OsString::from("tmp"), OsStr::to_os_string);
    let tmp_name = format!("{}.{pid}.{seq}.tmp", file_name.to_string_lossy());
    let tmp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(&tmp_name),
        _ => PathBuf::from(&tmp_name),
    };

    let result = (|| -> io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Computes the default configuration root from explicit environment inputs.
#[must_use]
pub fn default_config_root_from_env(
    app_dir_name: &str,
    local_app_data: Option<&OsStr>,
    app_data: Option<&OsStr>,
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
    is_windows: bool,
) -> PathBuf {
    if is_windows {
        if let Some(base) = local_app_data
            .filter(|value| !value.is_empty())
            .or_else(|| app_data.filter(|value| !value.is_empty()))
        {
            return Path::new(base).join(app_dir_name);
        }
        return PathBuf::from(app_dir_name);
    }

    if let Some(base) = xdg_data_home.filter(|value| !value.is_empty()) {
        return Path::new(base).join(app_dir_name);
    }
    if let Some(home_dir) = home.filter(|value| !value.is_empty()) {
        return Path::new(home_dir)
            .join(".local")
            .join("share")
            .join(app_dir_name);
    }
    PathBuf::from(app_dir_name)
}

/// Computes the default configuration root from the current process environment.
#[must_use]
pub fn default_config_root(app_dir_name: &str) -> PathBuf {
    let local_app_data = std::env::var_os("LOCALAPPDATA");
    let app_data = std::env::var_os("APPDATA");
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME");
    let home = std::env::var_os("HOME");

    default_config_root_from_env(
        app_dir_name,
        local_app_data.as_deref(),
        app_data.as_deref(),
        xdg_data_home.as_deref(),
        home.as_deref(),
        cfg!(windows),
    )
}

/// Resolves the data directory using explicit environment inputs.
#[must_use]
pub fn resolve_data_dir_with_env(
    spec: &DataDirSpec,
    explicit: Option<&Path>,
    env_override: Option<&Path>,
    exe_dir: Option<&Path>,
    config_root: &Path,
) -> DataDirInfo {
    let bootstrap_config_path = config_root.join(BOOTSTRAP_CONFIG_FILE);

    let (data_dir, source, portable) =
        if let Some(path) = explicit.filter(|path| !path.as_os_str().is_empty()) {
            (path.to_path_buf(), DataDirSource::Explicit, false)
        } else if let Some(path) = env_override.filter(|path| !path.as_os_str().is_empty()) {
            (path.to_path_buf(), DataDirSource::Env, false)
        } else if let Some(path) = exe_dir
            .map(|dir| dir.join(&spec.portable_dir_name))
            .filter(|path| path.is_dir())
        {
            (path, DataDirSource::Portable, true)
        } else {
            let config = BootstrapConfig::load(&bootstrap_config_path);
            if let Some(path) = config.data_dir.filter(|path| !path.as_os_str().is_empty()) {
                (path, DataDirSource::BootstrapConfig, false)
            } else {
                (config_root.to_path_buf(), DataDirSource::DefaultOs, false)
            }
        };

    DataDirInfo {
        data_dir,
        portable,
        source,
        bootstrap_config_path,
    }
}

/// Resolves the data directory from the current process environment and executable location.
#[must_use]
pub fn resolve_data_dir(spec: &DataDirSpec, explicit: Option<&Path>) -> DataDirInfo {
    let env_override = spec
        .env_override_var
        .as_deref()
        .and_then(std::env::var_os)
        .map(PathBuf::from);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let config_root = default_config_root(&spec.app_dir_name);

    resolve_data_dir_with_env(
        spec,
        explicit,
        env_override.as_deref(),
        exe_dir.as_deref(),
        &config_root,
    )
}

/// Relocates mutable data from `current` to `target_dir` and updates the bootstrap configuration.
///
/// # Errors
///
/// Returns [`DataDirError::PortableRelocationUnsupported`] for portable data directories,
/// [`DataDirError::InvalidTarget`] for empty, identical, or nested targets, [`DataDirError::Io`]
/// if copying or writing fails, or [`DataDirError::Serialization`] if the bootstrap configuration
/// cannot be serialized.
pub fn relocate_data_dir(
    spec: &DataDirSpec,
    current: &DataDirInfo,
    target_dir: &Path,
) -> Result<DataDirInfo, DataDirError> {
    if current.portable {
        return Err(DataDirError::PortableRelocationUnsupported);
    }
    if target_dir.as_os_str().is_empty() {
        return Err(DataDirError::InvalidTarget(
            "target directory must not be empty".to_string(),
        ));
    }

    let current_path = normalize_path(&current.data_dir);
    let target_path = normalize_path(target_dir);
    if current_path == target_path {
        return Err(DataDirError::InvalidTarget(
            "target directory must differ from the current data directory".to_string(),
        ));
    }
    if target_path.starts_with(&current_path) {
        return Err(DataDirError::InvalidTarget(
            "target directory must not be inside the current data directory".to_string(),
        ));
    }

    fs::create_dir_all(target_dir)?;
    let target_path = normalize_path(target_dir);

    for subdir in &spec.mutable_subdirs {
        let source = current.data_dir.join(subdir);
        if source.is_dir() {
            let destination = target_path.join(subdir);
            copy_dir_recursive(&source, &destination)?;
        }
    }

    let config = BootstrapConfig {
        data_dir: Some(target_path.clone()),
    };
    config.save(&current.bootstrap_config_path)?;

    Ok(DataDirInfo {
        data_dir: target_path,
        portable: false,
        source: DataDirSource::Explicit,
        bootstrap_config_path: current.bootstrap_config_path.clone(),
    })
}

/// Prunes entries in `dir` to retain only the newest `max_keep` entries.
///
/// Entries are ordered oldest first by modified time and then by filename. Both files and
/// directories are removed. Missing directories return `Ok(0)`.
///
/// # Errors
///
/// Returns an [`io::Error`] if reading or removing an entry fails.
pub fn prune_old_entries(dir: &Path, max_keep: usize) -> io::Result<usize> {
    let read_dir = match fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };

    let mut entries: Vec<(SystemTime, OsString, PathBuf, bool)> = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let metadata = entry.metadata()?;
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        entries.push((modified, entry.file_name(), entry.path(), metadata.is_dir()));
    }

    entries.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

    if entries.len() <= max_keep {
        return Ok(0);
    }

    let remove_count = entries.len() - max_keep;
    let mut removed = 0;
    for (_, _, path, is_dir) in entries.into_iter().take(remove_count) {
        if is_dir {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        removed += 1;
    }
    Ok(removed)
}

/// Prunes files in `dir` by age and total size.
///
/// Removes files older than `max_age_secs` relative to `now_epoch_secs`, then removes the oldest
/// remaining files until total bytes are at most `max_total_bytes`. Missing directories return
/// `Ok(0)`.
///
/// # Errors
///
/// Returns an [`io::Error`] if reading or removing a file fails.
pub fn prune_by_age_and_size(
    dir: &Path,
    max_age_secs: u64,
    max_total_bytes: u64,
    now_epoch_secs: u64,
) -> io::Result<usize> {
    let read_dir = match fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };

    let mut files: Vec<(u64, OsString, PathBuf, u64)> = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }
        let modified_secs = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        files.push((
            modified_secs,
            entry.file_name(),
            entry.path(),
            metadata.len(),
        ));
    }

    let mut removed = 0;
    let mut kept: Vec<(u64, OsString, PathBuf, u64)> = Vec::new();
    for file in files {
        if now_epoch_secs.saturating_sub(file.0) > max_age_secs {
            fs::remove_file(&file.2)?;
            removed += 1;
        } else {
            kept.push(file);
        }
    }

    let mut total_bytes = kept
        .iter()
        .fold(0_u64, |sum, file| sum.saturating_add(file.3));
    if total_bytes > max_total_bytes {
        kept.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        for file in kept {
            if total_bytes <= max_total_bytes {
                break;
            }
            fs::remove_file(&file.2)?;
            total_bytes = total_bytes.saturating_sub(file.3);
            removed += 1;
        }
    }

    Ok(removed)
}

fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }

    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };

    let mut normalized = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !normalized.has_root() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&source_path, &destination_path)?;
        } else {
            fs::copy(&source_path, &destination_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BOOTSTRAP_CONFIG_FILE, BootstrapConfig, DataDirError, DataDirInfo, DataDirSource,
        DataDirSpec, default_config_root_from_env, prune_by_age_and_size, prune_old_entries,
        relocate_data_dir, resolve_data_dir_with_env, write_bytes_atomic,
    };
    use std::ffi::OsStr;
    use std::fs;
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tempfile::TempDir;

    fn make_spec() -> DataDirSpec {
        let mut spec = DataDirSpec::new("sample-app", "sample-app-data");
        spec.env_override_var = Some("SAMPLE_APP_DATA_DIR".to_string());
        spec.mutable_subdirs = vec!["cache".to_string(), "logs".to_string()];
        spec
    }

    #[test]
    fn atomic_write_creates_parent_and_replaces_content() {
        let temp = TempDir::new().expect("tempdir");
        let target = temp.path().join("nested").join("state.json");

        write_bytes_atomic(&target, b"first").expect("write first");
        assert_eq!(fs::read(&target).expect("read"), b"first");

        write_bytes_atomic(&target, b"second").expect("write second");
        assert_eq!(fs::read(&target).expect("read"), b"second");

        let siblings: Vec<_> = fs::read_dir(target.parent().expect("parent"))
            .expect("read parent")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(siblings.len(), 1);
        assert_eq!(siblings[0], OsStr::new("state.json"));
    }

    #[test]
    fn bootstrap_config_roundtrips_and_defaults() {
        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().join("config.json");

        assert_eq!(BootstrapConfig::load(&path), BootstrapConfig::default());

        let expected = BootstrapConfig {
            data_dir: Some(temp.path().join("custom-data")),
        };
        expected.save(&path).expect("save");
        assert_eq!(BootstrapConfig::load(&path), expected);

        fs::write(&path, b"not valid json").expect("write invalid");
        assert_eq!(BootstrapConfig::load(&path), BootstrapConfig::default());
    }

    #[test]
    fn default_config_root_uses_platform_environment() {
        let app = "sample-app";
        assert_eq!(
            default_config_root_from_env(
                app,
                Some(OsStr::new("/win/local")),
                Some(OsStr::new("/win/roaming")),
                Some(OsStr::new("/xdg")),
                Some(OsStr::new("/home/user")),
                true,
            ),
            PathBuf::from("/win/local").join(app)
        );
        assert_eq!(
            default_config_root_from_env(
                app,
                None,
                Some(OsStr::new("/win/roaming")),
                None,
                Some(OsStr::new("/home/user")),
                true,
            ),
            PathBuf::from("/win/roaming").join(app)
        );
        assert_eq!(
            default_config_root_from_env(
                app,
                None,
                None,
                Some(OsStr::new("/xdg")),
                Some(OsStr::new("/home/user")),
                false,
            ),
            PathBuf::from("/xdg").join(app)
        );
        assert_eq!(
            default_config_root_from_env(
                app,
                None,
                None,
                None,
                Some(OsStr::new("/home/user")),
                false,
            ),
            PathBuf::from("/home/user")
                .join(".local")
                .join("share")
                .join(app)
        );
        assert_eq!(
            default_config_root_from_env(app, None, None, None, None, false),
            PathBuf::from(app)
        );
    }

    #[test]
    fn resolve_priorities_are_observed_in_order() {
        let temp = TempDir::new().expect("tempdir");
        let spec = make_spec();

        let config_root = temp.path().join("config-root");
        fs::create_dir_all(&config_root).expect("config root");
        let bootstrap_dir = temp.path().join("bootstrap-data");
        BootstrapConfig {
            data_dir: Some(bootstrap_dir.clone()),
        }
        .save(&config_root.join(BOOTSTRAP_CONFIG_FILE))
        .expect("save bootstrap");

        let exe_dir = temp.path().join("exe");
        let portable_dir = exe_dir.join("sample-app-data");
        fs::create_dir_all(&portable_dir).expect("portable dir");

        let explicit = temp.path().join("explicit");
        let env_dir = temp.path().join("env-override");

        let info = resolve_data_dir_with_env(
            &spec,
            Some(&explicit),
            Some(&env_dir),
            Some(&exe_dir),
            &config_root,
        );
        assert_eq!(info.data_dir, explicit);
        assert_eq!(info.source, DataDirSource::Explicit);
        assert!(!info.portable);

        let info =
            resolve_data_dir_with_env(&spec, None, Some(&env_dir), Some(&exe_dir), &config_root);
        assert_eq!(info.data_dir, env_dir);
        assert_eq!(info.source, DataDirSource::Env);
        assert!(!info.portable);

        let info = resolve_data_dir_with_env(&spec, None, None, Some(&exe_dir), &config_root);
        assert_eq!(info.data_dir, portable_dir);
        assert_eq!(info.source, DataDirSource::Portable);
        assert!(info.portable);

        let non_portable_exe = temp.path().join("other-exe");
        fs::create_dir_all(&non_portable_exe).expect("other exe dir");
        let info =
            resolve_data_dir_with_env(&spec, None, None, Some(&non_portable_exe), &config_root);
        assert_eq!(info.data_dir, bootstrap_dir);
        assert_eq!(info.source, DataDirSource::BootstrapConfig);
        assert!(!info.portable);
        assert_eq!(
            info.bootstrap_config_path,
            config_root.join(BOOTSTRAP_CONFIG_FILE)
        );

        let empty_config_root = temp.path().join("empty-config-root");
        let info = resolve_data_dir_with_env(
            &spec,
            None,
            None,
            Some(&non_portable_exe),
            &empty_config_root,
        );
        assert_eq!(info.data_dir, empty_config_root);
        assert_eq!(info.source, DataDirSource::DefaultOs);
        assert!(!info.portable);
        assert_eq!(
            info.bootstrap_config_path,
            empty_config_root.join(BOOTSTRAP_CONFIG_FILE)
        );
    }

    #[test]
    fn relocate_copies_mutable_subdirs_and_updates_config() {
        let temp = TempDir::new().expect("tempdir");
        let spec = make_spec();
        let current_dir = temp.path().join("current");
        fs::create_dir_all(current_dir.join("cache").join("nested")).expect("cache");
        fs::write(
            current_dir.join("cache").join("nested").join("entry.bin"),
            b"payload",
        )
        .expect("write entry");
        fs::create_dir_all(current_dir.join("logs")).expect("logs");
        fs::write(current_dir.join("logs").join("app.log"), b"line").expect("write log");
        fs::create_dir_all(current_dir.join("ignored")).expect("ignored");
        fs::write(current_dir.join("ignored").join("skip.txt"), b"skip").expect("write ignored");

        let bootstrap_path = temp.path().join("config").join(BOOTSTRAP_CONFIG_FILE);
        let current = DataDirInfo {
            data_dir: current_dir.clone(),
            portable: false,
            source: DataDirSource::DefaultOs,
            bootstrap_config_path: bootstrap_path.clone(),
        };
        let target = temp.path().join("relocated");

        let info = relocate_data_dir(&spec, &current, &target).expect("relocate");
        assert_eq!(info.data_dir, target.clone());
        assert!(!info.portable);
        assert_eq!(info.source, DataDirSource::Explicit);
        assert_eq!(info.bootstrap_config_path, bootstrap_path);
        assert_eq!(
            fs::read(target.join("cache").join("nested").join("entry.bin")).expect("copied cache"),
            b"payload"
        );
        assert_eq!(
            fs::read(target.join("logs").join("app.log")).expect("copied log"),
            b"line"
        );
        assert!(!target.join("ignored").exists());
        assert_eq!(
            BootstrapConfig::load(&bootstrap_path),
            BootstrapConfig {
                data_dir: Some(target)
            }
        );
    }

    #[test]
    fn relocate_rejects_invalid_targets() {
        let temp = TempDir::new().expect("tempdir");
        let spec = make_spec();
        let current_dir = temp.path().join("current");
        fs::create_dir_all(&current_dir).expect("current");
        let bootstrap_path = temp.path().join(BOOTSTRAP_CONFIG_FILE);
        let current = DataDirInfo {
            data_dir: current_dir.clone(),
            portable: false,
            source: DataDirSource::DefaultOs,
            bootstrap_config_path: bootstrap_path.clone(),
        };

        let portable = DataDirInfo {
            portable: true,
            ..current.clone()
        };
        let err = relocate_data_dir(&spec, &portable, &temp.path().join("target"))
            .expect_err("portable rejected");
        assert!(matches!(err, DataDirError::PortableRelocationUnsupported));

        let err = relocate_data_dir(&spec, &current, PathBuf::new().as_path())
            .expect_err("empty rejected");
        assert!(matches!(err, DataDirError::InvalidTarget(_)));

        let same = current_dir.clone();
        let err = relocate_data_dir(&spec, &current, &same).expect_err("same rejected");
        assert!(matches!(err, DataDirError::InvalidTarget(_)));

        let nested = current_dir.join("nested").join("child");
        let err = relocate_data_dir(&spec, &current, &nested).expect_err("nested rejected");
        assert!(matches!(err, DataDirError::InvalidTarget(_)));
        assert!(!nested.exists());
        assert!(!bootstrap_path.exists());
    }

    #[test]
    fn prune_old_entries_removes_oldest_files_and_dirs() {
        let temp = TempDir::new().expect("tempdir");
        let missing = temp.path().join("missing");
        assert_eq!(prune_old_entries(&missing, 2).expect("missing"), 0);

        let dir = temp.path().join("entries");
        fs::create_dir_all(&dir).expect("entries dir");
        fs::write(dir.join("a.txt"), b"a").expect("a");
        thread::sleep(Duration::from_millis(20));
        fs::write(dir.join("b.txt"), b"b").expect("b");
        thread::sleep(Duration::from_millis(20));
        fs::write(dir.join("c.txt"), b"c").expect("c");
        thread::sleep(Duration::from_millis(20));
        fs::create_dir_all(dir.join("d_dir")).expect("d dir");

        let removed = prune_old_entries(&dir, 2).expect("prune");
        assert_eq!(removed, 2);
        assert!(!dir.join("a.txt").exists());
        assert!(!dir.join("b.txt").exists());
        assert!(dir.join("c.txt").exists());
        assert!(dir.join("d_dir").is_dir());

        assert_eq!(prune_old_entries(&dir, 10).expect("keep all"), 0);
    }

    #[test]
    fn prune_by_age_removes_old_files() {
        let temp = TempDir::new().expect("tempdir");
        let missing = temp.path().join("missing");
        assert_eq!(
            prune_by_age_and_size(&missing, 60, 1_000, 1_000).expect("missing"),
            0
        );

        let dir = temp.path().join("age");
        fs::create_dir_all(&dir).expect("age dir");
        fs::write(dir.join("a.tmp"), b"old").expect("a");
        fs::write(dir.join("b.tmp"), b"old").expect("b");

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("epoch")
            .as_secs()
            + 100;
        let removed = prune_by_age_and_size(&dir, 10, 1_000, now).expect("prune age");
        assert_eq!(removed, 2);
        assert!(!dir.join("a.tmp").exists());
        assert!(!dir.join("b.tmp").exists());
    }

    #[test]
    fn prune_by_size_removes_oldest_until_within_limit() {
        let temp = TempDir::new().expect("tempdir");
        let dir = temp.path().join("size");
        fs::create_dir_all(&dir).expect("size dir");
        fs::write(dir.join("a.bin"), b"aaaa").expect("a");
        thread::sleep(Duration::from_millis(20));
        fs::write(dir.join("b.bin"), b"bbbb").expect("b");
        thread::sleep(Duration::from_millis(20));
        fs::write(dir.join("c.bin"), b"cccc").expect("c");

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("epoch")
            .as_secs()
            + 1;
        let removed = prune_by_age_and_size(&dir, 3_600, 4, now).expect("prune size");
        assert_eq!(removed, 2);
        assert!(!dir.join("a.bin").exists());
        assert!(!dir.join("b.bin").exists());
        assert!(dir.join("c.bin").exists());
    }
}
