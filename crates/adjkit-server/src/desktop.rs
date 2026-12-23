//! Talks to the system the application runs on.

use std::io::{self, IsTerminal as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use adjkit_core::windows_program;
#[cfg(unix)]
use tokio::signal::unix;
#[cfg(windows)]
use tokio::signal::windows;

/// How the person or the system says that the process should end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitSignal {
    /// Ctrl+C, or the request of another program.
    Asked,
    /// The window was closed, the person logs off, or the system shuts down. Windows ends the
    /// process soon after, whatever it does.
    #[cfg_attr(not(windows), allow(dead_code))]
    Closing,
}

/// Notices when the person or the system wants the process to end.
///
/// Without this, or after it was dropped, Windows ends the process at once. So keep it for as long
/// as there is something to clean up.
///
/// Logging off and shutting down only count for programs without `user32.dll` and `gdi32.dll`, see
/// the documentation of `SetConsoleCtrlHandler`. Libraries of this kit load both.
#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct ExitSignals {
    ctrl_c: windows::CtrlC,
    ctrl_break: windows::CtrlBreak,
    close: windows::CtrlClose,
    logoff: windows::CtrlLogoff,
    shutdown: windows::CtrlShutdown,
}

#[cfg(windows)]
impl ExitSignals {
    /// Starts to listen.
    pub(crate) fn listen() -> io::Result<Self> {
        Ok(Self {
            ctrl_c: windows::ctrl_c()?,
            ctrl_break: windows::ctrl_break()?,
            close: windows::ctrl_close()?,
            logoff: windows::ctrl_logoff()?,
            shutdown: windows::ctrl_shutdown()?,
        })
    }

    /// Waits for the next signal. Some that come in quick succession count as one.
    pub(crate) async fn next(&mut self) -> ExitSignal {
        tokio::select! {
            _ = self.ctrl_c.recv() => ExitSignal::Asked,
            _ = self.ctrl_break.recv() => ExitSignal::Asked,
            _ = self.close.recv() => ExitSignal::Closing,
            _ = self.logoff.recv() => ExitSignal::Closing,
            _ = self.shutdown.recv() => ExitSignal::Closing,
        }
    }
}

/// Notices when the person or the system wants the process to end.
///
/// A closed terminal still ends the process at once, so that `nohup` keeps working.
#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct ExitSignals {
    interrupt: unix::Signal,
    terminate: unix::Signal,
}

#[cfg(unix)]
impl ExitSignals {
    /// Starts to listen. Only works inside of a Tokio runtime.
    pub(crate) fn listen() -> io::Result<Self> {
        Ok(Self {
            interrupt: unix::signal(unix::SignalKind::interrupt())?,
            terminate: unix::signal(unix::SignalKind::terminate())?,
        })
    }

    /// Waits for the next signal. Some that come in quick succession count as one.
    pub(crate) async fn next(&mut self) -> ExitSignal {
        tokio::select! {
            _ = self.interrupt.recv() => ExitSignal::Asked,
            _ = self.terminate.recv() => ExitSignal::Asked,
        }
    }
}

/// Returns whether somebody sits in front of this process, as opposed to a script or a service.
pub(crate) fn is_interactive() -> bool {
    io::stdout().is_terminal() && std::env::var_os("CI").is_none()
}

/// Opens an address in the default browser.
pub(crate) fn open_browser(url: &str) {
    let (program, arguments): (PathBuf, &[&str]) = if cfg!(windows) {
        (windows_program("cmd"), &["/D", "/C", "start", ""])
    } else if cfg!(target_os = "macos") {
        ("open".into(), &[])
    } else {
        ("xdg-open".into(), &[])
    };
    let mut command = Command::new(program);
    command
        .args(arguments)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Some systems keep this process as long as the browser runs, so nothing may wait for it.
    std::thread::spawn(move || {
        let status = command.status();
        if !status.as_ref().is_ok_and(std::process::ExitStatus::success) {
            tracing::warn!(?status, "cannot open the browser");
        }
    });
}
