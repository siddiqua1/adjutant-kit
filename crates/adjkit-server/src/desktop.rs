//! Talks to the system the application runs on.

use std::io::{self, IsTerminal as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use adjkit_core::windows_program;

/// Waits until the person or the system wants the process to end.
///
/// This covers Ctrl+C, closing the console window, logging off, and shutting down. Windows ends
/// the process about five seconds after the window was closed.
///
/// # Errors
///
/// Returns an error if the system does not allow to listen for these signals.
pub(crate) async fn exit_signal() -> io::Result<()> {
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};
        let (mut interrupt, mut brk) = (ctrl_c()?, ctrl_break()?);
        let (mut close, mut logoff, mut shutdown) =
            (ctrl_close()?, ctrl_logoff()?, ctrl_shutdown()?);
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = brk.recv() => {}
            _ = close.recv() => {}
            _ = logoff.recv() => {}
            _ = shutdown.recv() => {}
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(any(unix, windows)))]
    tokio::signal::ctrl_c().await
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
