//! Resolving, relocating, and pruning the application data directory.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    /// The folder was given on the command line or in the environment, which would bring back
    /// the old folder at the next start.
    #[error(
        "the data directory is set by a start option or an environment variable, change it there"
    )]
    ChosenAtStart,
    /// The file that says where the data directory is exists, but it cannot be used.
    ///
    /// Repair or delete it. Going on without it would look as if all data was gone.
    #[error("cannot read `{}`, which says where the data directory is: {reason}", path.display())]
    UnusableConfig {
        /// Path of the bootstrap configuration file.
        path: PathBuf,
        /// What is wrong with it.
        reason: String,
    },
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
    /// Optional marker file beside the executable that also enables portable mode.
    pub portable_marker_name: Option<String>,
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
            portable_marker_name: None,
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
    /// Loads the configuration from `path`. If there is no such file, nothing is configured.
    ///
    /// # Errors
    ///
    /// Returns [`DataDirError::UnusableConfig`] if the file cannot be read or is damaged.
    pub fn load(path: &Path) -> Result<Self, DataDirError> {
        // Some editors add this to the start of a file.
        const BYTE_ORDER_MARK: &[u8] = "\u{feff}".as_bytes();

        let unusable = |reason: String| DataDirError::UnusableConfig {
            path: path.to_path_buf(),
            reason,
        };
        match fs::read(path) {
            Ok(bytes) => {
                let json = bytes.strip_prefix(BYTE_ORDER_MARK).unwrap_or(&bytes);
                serde_json::from_slice(json).map_err(|err| unusable(err.to_string()))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(unusable(err.to_string())),
        }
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
        write_private_bytes_atomic(path, &bytes)?;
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

impl DataDirInfo {
    /// Returns the folder for keys, and for settings of the system that have to be restored.
    ///
    /// It belongs to the person and this computer. So it is in the profile of the person, which
    /// other accounts of the computer cannot read, and it stays there when the data directory is
    /// moved or portable. Do not add its content to [`DataDirSpec::mutable_subdirs`].
    ///
    /// If the data directory was chosen at the start, everything is in that one.
    #[must_use]
    pub fn private_dir(&self) -> &Path {
        match self.source {
            DataDirSource::Explicit | DataDirSource::Env => &self.data_dir,
            DataDirSource::Portable | DataDirSource::BootstrapConfig | DataDirSource::DefaultOs => {
                let profile = self.bootstrap_config_path.parent();
                profile.unwrap_or(&self.data_dir)
            }
        }
    }
}

/// Creates `dir` and any missing parents, readable only by the current user on Unix.
///
/// Use it for folders that hold account data. An existing folder keeps its permissions.
///
/// Windows keeps the profile of a person private, so there it only creates the folder. Folders in
/// other places, such as `D:\Data`, can often be read by every account of the computer. Therefore
/// keys belong into [`DataDirInfo::private_dir`].
///
/// # Errors
///
/// Returns an [`io::Error`] if the directory cannot be created.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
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
    if let Some(parent) = non_empty_parent(path) {
        fs::create_dir_all(parent)?;
    }
    write_and_rename(
        path,
        bytes,
        fs::File::options().write(true).create_new(true),
    )
}

/// Like [`write_bytes_atomic`], but on Unix only the current user can read the file and any
/// folder this creates.
///
/// Use it for keys, credentials, and account data.
///
/// # Errors
///
/// Returns an [`io::Error`] if any filesystem operation fails.
pub fn write_private_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = non_empty_parent(path) {
        create_private_dir(parent)?;
    }
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    write_and_rename(path, bytes, &options)
}

fn non_empty_parent(path: &Path) -> Option<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

fn write_and_rename(path: &Path, bytes: &[u8], options: &fs::OpenOptions) -> io::Result<()> {
    replace_file(path, |tmp_path| {
        let mut file = options.open(tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()
    })
}

/// Lets `write` create a file next to `path`, which then takes the place of `path`. So `path` is
/// always complete, even if this is interrupted.
fn replace_file(path: &Path, write: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .map_or_else(|| OsString::from("tmp"), OsStr::to_os_string);
    let tmp_name = format!("{}.{pid}.{seq}.tmp", file_name.to_string_lossy());
    let tmp_path = path.with_file_name(tmp_name);

    let result = write(&tmp_path).and_then(|()| rename_with_retry(&tmp_path, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Renames `from` onto `to`, waiting briefly when Windows reports that a file is in use.
///
/// Virus scanners and search indexers open new files for a moment, and Windows refuses to
/// replace an open file. Other systems never need the retry.
///
/// # Errors
///
/// Returns the last [`io::Error`] if the rename keeps failing for about half a second.
pub fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    const ATTEMPTS: u32 = 10;
    let mut attempt = 1;
    loop {
        match fs::rename(from, to) {
            Err(err) if attempt < ATTEMPTS && is_file_in_use(&err) => {
                std::thread::sleep(Duration::from_millis(10) * attempt);
                attempt += 1;
            }
            result => return result,
        }
    }
}

fn is_file_in_use(err: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    cfg!(windows)
        && matches!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
        )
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
///
/// # Errors
///
/// Returns [`DataDirError::UnusableConfig`] if nothing else decides and the bootstrap
/// configuration is damaged.
pub fn resolve_data_dir_with_env(
    spec: &DataDirSpec,
    explicit: Option<&Path>,
    env_override: Option<&Path>,
    exe_dir: Option<&Path>,
    config_root: &Path,
) -> Result<DataDirInfo, DataDirError> {
    let bootstrap_config_path = config_root.join(BOOTSTRAP_CONFIG_FILE);

    let (data_dir, source, portable) =
        if let Some(path) = explicit.filter(|path| !path.as_os_str().is_empty()) {
            (path.to_path_buf(), DataDirSource::Explicit, false)
        } else if let Some(path) = env_override.filter(|path| !path.as_os_str().is_empty()) {
            (path.to_path_buf(), DataDirSource::Env, false)
        } else if let Some(path) = exe_dir
            .filter(|dir| {
                dir.join(&spec.portable_dir_name).is_dir()
                    || spec
                        .portable_marker_name
                        .as_deref()
                        .is_some_and(|marker| dir.join(marker).exists())
            })
            .map(|dir| dir.join(&spec.portable_dir_name))
        {
            (path, DataDirSource::Portable, true)
        } else {
            let config = BootstrapConfig::load(&bootstrap_config_path)?;
            if let Some(path) = config.data_dir.filter(|path| !path.as_os_str().is_empty()) {
                (path, DataDirSource::BootstrapConfig, false)
            } else {
                (config_root.to_path_buf(), DataDirSource::DefaultOs, false)
            }
        };

    Ok(DataDirInfo {
        data_dir,
        portable,
        source,
        bootstrap_config_path,
    })
}

/// Resolves the data directory from the current process environment and executable location.
///
/// # Errors
///
/// Same as [`resolve_data_dir_with_env`].
pub fn resolve_data_dir(
    spec: &DataDirSpec,
    explicit: Option<&Path>,
) -> Result<DataDirInfo, DataDirError> {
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
/// The old folder is left in place. Files that are already newer in the target are kept, so
/// moving back to a folder used earlier does not lose data. Links in the old folder are left out,
/// and a link where a folder of the target should be is an error, because the data would end up
/// somewhere else.
///
/// Data that is written while this runs may be missing in the target. To include it, do the same
/// again when nothing writes any more, which only copies what has changed.
///
/// What is in [`DataDirInfo::private_dir`] stays where it is.
///
/// # Errors
///
/// Returns [`DataDirError::PortableRelocationUnsupported`] for portable data directories,
/// [`DataDirError::ChosenAtStart`] if the folder does not come from the bootstrap configuration,
/// [`DataDirError::InvalidTarget`] for empty, identical, or nested targets and for those with
/// links, [`DataDirError::Io`] if copying or writing fails, or [`DataDirError::Serialization`] if
/// the bootstrap configuration cannot be serialized.
pub fn relocate_data_dir(
    spec: &DataDirSpec,
    current: &DataDirInfo,
    target_dir: &Path,
) -> Result<DataDirInfo, DataDirError> {
    if current.portable {
        return Err(DataDirError::PortableRelocationUnsupported);
    }
    if matches!(current.source, DataDirSource::Explicit | DataDirSource::Env) {
        return Err(DataDirError::ChosenAtStart);
    }
    if target_dir.as_os_str().is_empty() {
        return Err(DataDirError::InvalidTarget(
            "target directory must not be empty".to_string(),
        ));
    }

    let current_location = real_location(&current.data_dir);
    let target_location = real_location(target_dir);
    if current_location == target_location {
        return Err(DataDirError::InvalidTarget(
            "target directory must differ from the current data directory".to_string(),
        ));
    }
    if target_location.starts_with(&current_location) {
        return Err(DataDirError::InvalidTarget(
            "target directory must not be inside the current data directory".to_string(),
        ));
    }

    // The saved path must keep working when the app later starts from another folder.
    let target_path = std::path::absolute(target_dir)?;
    create_private_dir(&target_path)?;

    for subdir in &spec.mutable_subdirs {
        let source = current.data_dir.join(subdir);
        if source.is_dir() {
            copy_dir_keeping_newer(&source, &target_path.join(subdir))?;
        }
    }

    let config = BootstrapConfig {
        data_dir: Some(target_path.clone()),
    };
    config.save(&current.bootstrap_config_path)?;

    Ok(DataDirInfo {
        data_dir: target_path,
        portable: false,
        source: DataDirSource::BootstrapConfig,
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

/// Returns where `path` really points, for comparing two paths.
///
/// Resolves links and `..` as far as the path exists, then appends the parts that do not exist
/// yet. Both sides of a comparison must come from here: a resolved Windows path looks
/// different from the same path typed by a user.
fn real_location(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let (mut location, missing) = absolute
        .ancestors()
        .find_map(|existing| {
            let resolved = fs::canonicalize(existing).ok()?;
            Some((resolved, absolute.strip_prefix(existing).ok()?))
        })
        .unwrap_or_else(|| (PathBuf::new(), absolute.as_path()));

    for component in missing.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                location.pop();
            }
            other => location.push(other),
        }
    }
    if cfg!(windows) {
        location = PathBuf::from(location.to_string_lossy().to_lowercase());
    }
    location
}

/// Copies a folder tree, skipping links and any file that is already as new in `destination`.
fn copy_dir_keeping_newer(source: &Path, destination: &Path) -> Result<(), DataDirError> {
    // Also true for the junctions of Windows.
    if fs::symlink_metadata(destination).is_ok_and(|meta| meta.file_type().is_symlink()) {
        let reason = format!("`{}` is a link", destination.display());
        return Err(DataDirError::InvalidTarget(reason));
    }
    create_private_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_keeping_newer(&from, &to)?;
        } else if file_type.is_file() && is_newer(&from, &to) {
            replace_file(&to, |tmp_path| copy_with_time(&from, tmp_path))?;
        }
    }
    Ok(())
}

/// Copies a file and the time of its last change, so that any later change is newer than the copy.
fn copy_with_time(from: &Path, to: &Path) -> io::Result<()> {
    /// Changes that are closer together can leave the same time, because some file systems only
    /// count every other second.
    const CLOCK_STEP: Duration = Duration::from_secs(2);

    // Before copying, because the file can change while it is read.
    let original = fs::metadata(from)?;
    let mut modified = original.modified()?;
    let age = SystemTime::now().duration_since(modified);
    if age.map_or(true, |age| age < CLOCK_STEP) && !original.permissions().readonly() {
        // The next change might not be visible in the time, so this file is copied again anyway.
        modified -= CLOCK_STEP * 2;
    }
    fs::copy(from, to)?;
    set_modified(to, modified)
}

/// Sets the time of the last change, also for files that are write-protected.
fn set_modified(path: &Path, time: SystemTime) -> io::Result<()> {
    let mut options = fs::File::options();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        options.access_mode(FILE_WRITE_ATTRIBUTES);
    }
    #[cfg(not(windows))]
    options.read(true);
    options.open(path)?.set_modified(time)
}

/// Whether `from` changed after `to`; also true when `to` is missing or has no known time.
fn is_newer(from: &Path, to: &Path) -> bool {
    let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified());
    match (modified(from), modified(to)) {
        (Ok(from), Ok(to)) => from > to,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BOOTSTRAP_CONFIG_FILE, BootstrapConfig, DataDirError, DataDirInfo, DataDirSource,
        DataDirSpec, create_private_dir, default_config_root_from_env, prune_by_age_and_size,
        prune_old_entries, relocate_data_dir, resolve_data_dir_with_env, set_modified,
        write_bytes_atomic, write_private_bytes_atomic,
    };
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};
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
    fn a_damaged_bootstrap_config_is_not_ignored() {
        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().join("config.json");
        let load = || BootstrapConfig::load(&path);
        assert_eq!(load().expect("missing"), BootstrapConfig::default());

        let expected = BootstrapConfig {
            data_dir: Some(temp.path().join("custom-data")),
        };
        expected.save(&path).expect("save");
        assert_eq!(load().expect("saved"), expected);

        let saved = fs::read_to_string(&path).expect("read");
        fs::write(&path, format!("\u{feff}{saved}")).expect("write as some editors do");
        assert_eq!(load().expect("same content"), expected);

        for damaged in ["", "not valid json", r#"{"data_dir": 1}"#] {
            fs::write(&path, damaged).expect("write damaged");
            let error = resolve_data_dir_with_env(&make_spec(), None, None, None, temp.path())
                .expect_err("the data is somewhere else");
            assert!(error.to_string().contains("config.json"), "{error}");
        }
        // Not needed here, so it does not matter.
        let explicit = Some(temp.path());
        resolve_data_dir_with_env(&make_spec(), explicit, None, None, temp.path())
            .expect("chosen at the start");
    }

    #[test]
    fn keys_stay_in_the_profile_unless_a_folder_was_chosen() {
        let info = |source| DataDirInfo {
            data_dir: PathBuf::from("data"),
            portable: source == DataDirSource::Portable,
            source,
            bootstrap_config_path: PathBuf::from("profile").join(BOOTSTRAP_CONFIG_FILE),
        };
        for (source, expected) in [
            (DataDirSource::Explicit, "data"),
            (DataDirSource::Env, "data"),
            (DataDirSource::Portable, "profile"),
            (DataDirSource::BootstrapConfig, "profile"),
            (DataDirSource::DefaultOs, "profile"),
        ] {
            assert_eq!(info(source).private_dir(), Path::new(expected));
        }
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
        )
        .expect("explicit");
        assert_eq!(info.data_dir, explicit);
        assert_eq!(info.source, DataDirSource::Explicit);
        assert!(!info.portable);

        let info =
            resolve_data_dir_with_env(&spec, None, Some(&env_dir), Some(&exe_dir), &config_root)
                .expect("environment");
        assert_eq!(info.data_dir, env_dir);
        assert_eq!(info.source, DataDirSource::Env);
        assert!(!info.portable);

        let info = resolve_data_dir_with_env(&spec, None, None, Some(&exe_dir), &config_root)
            .expect("portable");
        assert_eq!(info.data_dir, portable_dir);
        assert_eq!(info.source, DataDirSource::Portable);
        assert!(info.portable);

        let marker_exe = temp.path().join("marker-exe");
        fs::create_dir_all(&marker_exe).expect("marker exe dir");
        fs::write(marker_exe.join("portable"), b"").expect("marker file");
        let mut marker_spec = make_spec();
        marker_spec.portable_marker_name = Some("portable".to_owned());
        let info =
            resolve_data_dir_with_env(&marker_spec, None, None, Some(&marker_exe), &config_root)
                .expect("portable via marker");
        assert_eq!(info.data_dir, marker_exe.join("sample-app-data"));
        assert_eq!(info.source, DataDirSource::Portable);
        assert!(info.portable);

        let non_portable_exe = temp.path().join("other-exe");
        fs::create_dir_all(&non_portable_exe).expect("other exe dir");
        let info =
            resolve_data_dir_with_env(&spec, None, None, Some(&non_portable_exe), &config_root)
                .expect("configured");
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
        )
        .expect("default");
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
        assert_eq!(info.source, DataDirSource::BootstrapConfig);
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
            BootstrapConfig::load(&bootstrap_path).expect("saved"),
            BootstrapConfig {
                data_dir: Some(target)
            }
        );
    }

    /// Creates a link that needs no special rights, which is a junction on Windows.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("link");
        #[cfg(windows)]
        {
            let status = std::process::Command::new(crate::windows_program("cmd"))
                .args(["/c", "mklink", "/J"])
                .args([link, target])
                .stdout(std::process::Stdio::null())
                .status()
                .expect("cmd");
            assert!(status.success());
        }
    }

    #[test]
    fn relocate_does_not_follow_links_in_the_target() {
        let temp = TempDir::new().expect("tempdir");
        let dir = |name: &str| {
            let dir = temp.path().join(name);
            fs::create_dir_all(&dir).expect("create");
            dir
        };
        let current = DataDirInfo {
            data_dir: dir("current"),
            portable: false,
            source: DataDirSource::DefaultOs,
            bootstrap_config_path: temp.path().join(BOOTSTRAP_CONFIG_FILE),
        };
        fs::write(dir("current/cache").join("a.bin"), b"a").expect("write");
        let (target, other) = (dir("target"), dir("other"));
        link_dir(&other, &target.join("cache"));

        let error = relocate_data_dir(&make_spec(), &current, &target).expect_err("a link");
        assert!(matches!(error, DataDirError::InvalidTarget(_)), "{error}");
        assert!(!other.join("a.bin").exists());
        assert!(!current.bootstrap_config_path.exists());

        // The target itself is what the person chose, so it may be one.
        let linked = temp.path().join("linked");
        link_dir(&other, &linked);
        relocate_data_dir(&make_spec(), &current, &linked).expect("relocate");
        let names: Vec<_> = fs::read_dir(other.join("cache"))
            .expect("copied")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["a.bin"], "no temporary files are left");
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

        for source in [DataDirSource::Explicit, DataDirSource::Env] {
            let chosen = DataDirInfo {
                source,
                ..current.clone()
            };
            let err = relocate_data_dir(&spec, &chosen, &temp.path().join("target"))
                .expect_err("would come back at the next start");
            assert!(matches!(err, DataDirError::ChosenAtStart));
        }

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
    fn relocate_accepts_a_sibling_whose_name_extends_the_current_one() {
        let temp = TempDir::new().expect("tempdir");
        let current_dir = temp.path().join("data");
        fs::create_dir_all(current_dir.join("cache")).expect("cache");
        fs::write(current_dir.join("cache").join("a.bin"), b"a").expect("write");
        let current = DataDirInfo {
            data_dir: current_dir,
            portable: false,
            source: DataDirSource::DefaultOs,
            bootstrap_config_path: temp.path().join(BOOTSTRAP_CONFIG_FILE),
        };

        // `x/../data-2` also checks that `..` is resolved before the folders are compared.
        let target = temp.path().join("x").join("..").join("data-2");
        relocate_data_dir(&make_spec(), &current, &target).expect("relocate");
        assert!(
            temp.path()
                .join("data-2")
                .join("cache")
                .join("a.bin")
                .exists()
        );
    }

    /// Moves the data from the folder `old` to the folder `new`.
    fn relocate_in(dir: &Path) {
        let current = DataDirInfo {
            data_dir: dir.join("old"),
            portable: false,
            source: DataDirSource::DefaultOs,
            bootstrap_config_path: dir.join(BOOTSTRAP_CONFIG_FILE),
        };
        relocate_data_dir(&make_spec(), &current, &dir.join("new")).expect("relocate");
    }

    fn write_changed_at(path: &Path, text: &str, time: SystemTime) {
        fs::create_dir_all(path.parent().expect("parent")).expect("create");
        fs::write(path, text).expect("write");
        set_modified(path, time).expect("set time");
    }

    fn modified(path: &Path) -> SystemTime {
        let metadata = fs::metadata(path).expect("metadata");
        metadata.modified().expect("time")
    }

    fn ago(secs: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(secs)
    }

    #[test]
    fn relocating_back_keeps_files_that_are_newer_in_the_target() {
        let temp = TempDir::new().expect("tempdir");
        let (old, new) = (temp.path().join("old"), temp.path().join("new"));
        write_changed_at(&old.join("cache/kept"), "older copy", ago(100));
        write_changed_at(&new.join("cache/kept"), "newer copy", ago(10));
        write_changed_at(&old.join("cache/updated"), "newer copy", ago(10));
        write_changed_at(&new.join("cache/updated"), "older copy", ago(100));

        relocate_in(temp.path());
        for name in ["kept", "updated"] {
            let text = fs::read_to_string(new.join("cache").join(name)).expect("read");
            assert_eq!(text, "newer copy", "{name}");
        }
    }

    #[test]
    fn relocating_again_only_copies_what_has_changed() {
        let temp = TempDir::new().expect("tempdir");
        let original = temp.path().join("old/cache/state.txt");
        let copy = temp.path().join("new/cache/state.txt");
        let relocated = || {
            relocate_in(temp.path());
            fs::read_to_string(&copy).expect("read")
        };

        write_changed_at(&original, "first", ago(3600));
        assert_eq!(relocated(), "first");
        assert_eq!(modified(&copy), modified(&original));

        write_changed_at(&copy, "still there", modified(&original));
        assert_eq!(relocated(), "still there");

        // As if a slow copy had still been running when the file changed.
        write_changed_at(&original, "second", ago(3000));
        assert_eq!(relocated(), "second");

        // Both changes are too close together for the clock.
        let now = SystemTime::now();
        for text in ["third", "fourth"] {
            write_changed_at(&original, text, now);
            assert_eq!(relocated(), text);
        }
    }

    #[test]
    fn write_protected_files_can_be_relocated() {
        let temp = TempDir::new().expect("tempdir");
        let times = [("old", ago(3600)), ("new", SystemTime::now())];
        for (name, time) in times {
            let original = temp.path().join("old/cache").join(name);
            write_changed_at(&original, name, time);
            let mut permissions = fs::metadata(&original).expect("metadata").permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&original, permissions).expect("protect");
        }
        for _ in 0..2 {
            relocate_in(temp.path());
            for (name, _) in times {
                let original = temp.path().join("old/cache").join(name);
                let copy = temp.path().join("new/cache").join(name);
                assert_eq!(modified(&copy), modified(&original), "{name}");
                assert_eq!(fs::read_to_string(&copy).expect("read"), name);
            }
        }
        temp.close()
            .expect("write protection does not get in the way");
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_is_briefly_in_use_is_still_replaced() {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 1;

        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().join("state.json");
        write_bytes_atomic(&path, b"first").expect("write first");
        // Like a virus scanner: others may read the file, but not replace it.
        let reader = fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .expect("open");
        let closer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            drop(reader);
        });
        write_bytes_atomic(&path, b"second").expect("write second");
        closer.join().expect("join");
        assert_eq!(fs::read(&path).expect("read"), b"second");
    }

    #[test]
    fn private_files_are_written_and_hidden_from_other_users() {
        let temp = TempDir::new().expect("tempdir");
        let dir = temp.path().join("keys");
        let path = dir.join("example.key");
        create_private_dir(&dir).expect("create");
        create_private_dir(&dir).expect("creating it again is fine");
        write_private_bytes_atomic(&path, b"first").expect("write");
        write_private_bytes_atomic(&path, b"second").expect("replace");
        assert_eq!(fs::read(&path).expect("read"), b"second");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode(dir.as_path()), 0o700);
            assert_eq!(mode(path.as_path()), 0o600);
        }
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
