//! Starts this application again.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The program of this process.
#[derive(Debug)]
pub(crate) struct ThisProgram {
    /// Where the program was at the start. After an update, another file is in this place, and
    /// some systems then say where the old one went.
    path: Option<PathBuf>,
    /// Environment variable that tells a process that it replaces another one.
    restart_variable: String,
}

impl ThisProgram {
    pub(crate) fn new(env_prefix: &str) -> Self {
        Self {
            path: std::env::current_exe().ok(),
            restart_variable: format!("{env_prefix}_RESTARTED"),
        }
    }

    /// Returns whether this process replaces another one.
    pub(crate) fn is_restart(&self) -> bool {
        std::env::var_os(&self.restart_variable).is_some()
    }

    pub(crate) fn path(&self) -> io::Result<PathBuf> {
        let unknown = || io::Error::other("the system does not say where this program is");
        self.path.clone().ok_or_else(unknown)
    }

    /// Starts the program at `path` as the replacement of this process.
    ///
    /// On Unix, it takes over this process, so that the terminal still belongs to it. This only
    /// returns if that fails.
    pub(crate) fn start(&self, path: &Path, args: &[OsString]) -> io::Result<()> {
        let mut command = Command::new(path);
        command.args(args).env(&self.restart_variable, "1");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            Err(command.exec())
        }
        // Elsewhere, a new process takes over the console window.
        #[cfg(not(unix))]
        command.spawn().map(drop)
    }
}

#[cfg(feature = "updates")]
impl adjkit_release::Program for ThisProgram {
    fn path(&self) -> io::Result<PathBuf> {
        Self::path(self)
    }

    fn start(&self, path: &Path, args: &[OsString]) -> io::Result<()> {
        Self::start(self, path, args)
    }
}
