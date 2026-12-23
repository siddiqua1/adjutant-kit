//! Replaces the executable of the running application.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{fmt, fs, io};

use adjkit_core::data_dir::rename_with_retry;
use adjkit_core::identity::random_id;

use crate::ReleaseError;

const BACKUP_SUFFIX: &str = ".old";
const STAGED_SUFFIX: &str = ".new";

/// The executable of the application and how to start it. Tests use something harmless.
pub trait Program: fmt::Debug + Send + Sync {
    /// Returns where the executable is.
    ///
    /// # Errors
    ///
    /// Returns an error if the system does not say.
    fn path(&self) -> io::Result<PathBuf>;

    /// Starts the executable at `path` and does not wait for it.
    ///
    /// # Errors
    ///
    /// Returns an error if it does not start.
    fn start(&self, path: &Path, args: &[OsString]) -> io::Result<()>;
}

/// The program that calls this.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunningProgram;

impl Program for RunningProgram {
    fn path(&self) -> io::Result<PathBuf> {
        std::env::current_exe()
    }

    fn start(&self, path: &Path, args: &[OsString]) -> io::Result<()> {
        Command::new(path).args(args).spawn().map(drop)
    }
}

/// A replaced executable that can still go back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacedExecutable {
    executable: PathBuf,
    backup: PathBuf,
}

impl ReplacedExecutable {
    /// Moves `staged` to `executable`, and keeps the previous file next to it with the ending
    /// `.old`.
    ///
    /// Windows does not delete or overwrite the file of a running program, but it can be
    /// renamed. [`remove_leftovers`] deletes it after the next start.
    ///
    /// This runs whatever it gets, so check the checksum of `staged` first.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be moved. The previous file is in its place then.
    pub fn replace(executable: &Path, staged: &Path) -> Result<Self, ReleaseError> {
        #[cfg(unix)]
        make_executable(staged)?;
        let backup = with_suffix(executable, BACKUP_SUFFIX);
        rename_with_retry(executable, &backup).map_err(ReleaseError::io(executable))?;
        let replaced = Self {
            executable: executable.to_path_buf(),
            backup,
        };
        if let Err(error) = rename_with_retry(staged, executable) {
            replaced.undo()?;
            return Err(ReleaseError::io(staged)(error));
        }
        Ok(replaced)
    }

    /// Returns where the new executable is.
    #[must_use]
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Puts the previous file back.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be moved.
    pub fn undo(&self) -> Result<(), ReleaseError> {
        rename_with_retry(&self.backup, &self.executable)
            .map_err(ReleaseError::io(&self.executable))
    }
}

/// Deletes what earlier updates left next to `executable`.
///
/// The previous version may still be running for a moment after an update. Its file stays then,
/// so call this again later.
pub fn remove_leftovers(executable: &Path) {
    let Some((folder, name)) = executable.parent().zip(executable.file_name()) else {
        return;
    };
    let _ = fs::remove_file(with_suffix(executable, BACKUP_SUFFIX));
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if is_staged(&entry.file_name(), name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Returns a new path next to `executable` for downloading its replacement.
///
/// Files can only be swapped within a disk, so a temporary folder does not work.
/// [`remove_leftovers`] finds the file if the download is never finished.
#[must_use]
pub fn staging_path(executable: &Path) -> PathBuf {
    with_suffix(executable, &format!(".{}{STAGED_SUFFIX}", random_id()))
}

fn is_staged(name: &OsStr, executable: &OsStr) -> bool {
    let (name, executable) = (name.to_string_lossy(), executable.to_string_lossy());
    name.strip_prefix(&*executable)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(STAGED_SUFFIX))
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Allows a downloaded file to run.
#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), ReleaseError> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(ReleaseError::io(path))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_else(|error| error.kind().to_string())
    }

    #[test]
    fn a_replaced_executable_can_go_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, old) = (dir.path().join("app.exe"), dir.path().join("app.exe.old"));
        let staged = staging_path(&app);
        fs::write(&app, "version 1").expect("write");
        fs::write(&old, "version 0").expect("write");
        fs::write(&staged, "version 2").expect("write");

        let replaced = ReplacedExecutable::replace(&app, &staged).expect("replace");
        assert_eq!(replaced.executable(), app);
        assert_eq!(
            (read(&app), read(&old)),
            ("version 2".into(), "version 1".into())
        );
        assert!(!staged.exists());

        replaced.undo().expect("undo");
        assert_eq!(read(&app), "version 1");
        assert!(!old.exists());
    }

    #[test]
    fn the_executable_stays_if_there_is_no_new_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = dir.path().join("app");
        fs::write(&app, "version 1").expect("write");
        assert!(ReplacedExecutable::replace(&app, &dir.path().join("missing")).is_err());
        assert_eq!(read(&app), "version 1");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn only_leftovers_of_updates_are_deleted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = dir.path().join("app.exe");
        let keep = ["app.exe", "app.exe.new", "app.exe.config", "other.exe.old"];
        for name in keep {
            fs::write(dir.path().join(name), name).expect("write");
        }
        fs::write(dir.path().join("app.exe.old"), "").expect("write");
        fs::write(staging_path(&app), "").expect("write");
        remove_leftovers(&app);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), keep.len());
        for name in keep {
            assert!(dir.path().join(name).exists(), "{name}");
        }
        remove_leftovers(Path::new(""));
    }

    #[cfg(unix)]
    #[test]
    fn the_new_executable_can_run() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, staged) = (dir.path().join("app"), dir.path().join("staged"));
        fs::write(&app, "").expect("write");
        fs::write(&staged, "").expect("write");
        ReplacedExecutable::replace(&app, &staged).expect("replace");
        assert_eq!(
            fs::metadata(&app).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
}
