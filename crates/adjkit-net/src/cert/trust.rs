use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::process::Command;

use adjkit_core::windows_program;
use ring::digest::SHA1_FOR_LEGACY_USE_ONLY;

use super::{CertStore, hex};

/// Whether the system trusted the CA before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustOutcome {
    /// Nothing had to be done.
    AlreadyTrusted,
    /// The CA is trusted now.
    Installed,
}

/// Why the CA is not trusted.
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    /// The kit can only do this on Windows. Users of other systems have to install the
    /// certificate file themselves.
    #[error("certificates cannot be installed automatically on this system")]
    Unsupported,
    /// The certificate tool of the system could not be started.
    #[error("cannot run the certificate tool: {0}")]
    Run(#[source] io::Error),
    /// The certificate was not installed, for example because the user said no.
    #[error("the certificate was not installed: {0}")]
    Refused(String),
}

/// Runs programs. Tests use their own version, so that they do not change the system.
pub trait RunCommand {
    /// Runs a program without a window and waits until it ends.
    fn run(&self, program: &str, arguments: &[&OsStr]) -> io::Result<CommandOutput>;
}

/// What a program returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Whether it reported success.
    pub success: bool,
    /// What it printed.
    pub text: String,
}

/// Runs real programs. On Windows, only those that come with the system.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemCommands;

impl RunCommand for SystemCommands {
    fn run(&self, program: &str, arguments: &[&OsStr]) -> io::Result<CommandOutput> {
        let program = if cfg!(windows) {
            windows_program(program)
        } else {
            PathBuf::from(program)
        };
        let mut command = Command::new(program);
        command.args(arguments);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let output = command.output()?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Ok(CommandOutput {
            success: output.status.success(),
            text,
        })
    }
}

impl CertStore {
    /// Makes the current Windows user trust this CA. Needs no administrator rights.
    ///
    /// Windows asks the user to confirm, and this blocks until they answer. Run it on a thread
    /// for blocking work, and only after the application is up.
    pub fn ensure_trusted(&self, commands: &dyn RunCommand) -> Result<TrustOutcome, TrustError> {
        if cfg!(windows) {
            self.trust_with_certutil(commands)
        } else {
            Err(TrustError::Unsupported)
        }
    }

    fn trust_with_certutil(&self, commands: &dyn RunCommand) -> Result<TrustOutcome, TrustError> {
        let certutil =
            |arguments: &[&OsStr]| commands.run("certutil", arguments).map_err(TrustError::Run);
        let root = OsStr::new("Root");
        let for_user = OsStr::new("-user");
        // The tool only finds certificates by this older kind of fingerprint.
        let thumbprint = hex(&SHA1_FOR_LEGACY_USE_ONLY, &self.der, "");
        let thumbprint = OsStr::new(&thumbprint);

        // An administrator may have installed the CA for all users.
        if certutil(&["-store".as_ref(), for_user, root, thumbprint])?.success
            || certutil(&["-store".as_ref(), root, thumbprint])?.success
        {
            return Ok(TrustOutcome::AlreadyTrusted);
        }

        // Remove the CA of an earlier installation, which nobody can use any more. This fails
        // when there is none, which is the normal case.
        let name = OsStr::new(&self.common_name);
        certutil(&["-delstore".as_ref(), for_user, root, name])?;

        let path = self.certificate_path.as_os_str();
        let result = certutil(&["-addstore".as_ref(), for_user, root, path])?;
        if result.success {
            tracing::info!("installed the certificate authority for the current user");
            Ok(TrustOutcome::Installed)
        } else {
            Err(TrustError::Refused(result.text.trim().to_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tempfile::TempDir;

    use super::*;
    use crate::cert::CaName;

    /// Records the commands and answers them with a function.
    struct FakeCommands<F> {
        answer: F,
        log: Mutex<Vec<String>>,
    }

    impl<F: Fn(&str) -> bool> FakeCommands<F> {
        fn new(answer: F) -> Self {
            Self {
                answer,
                log: Mutex::default(),
            }
        }
    }

    impl<F: Fn(&str) -> bool> RunCommand for FakeCommands<F> {
        fn run(&self, program: &str, arguments: &[&OsStr]) -> io::Result<CommandOutput> {
            let mut line = program.to_owned();
            for argument in arguments {
                line.push(' ');
                line.push_str(argument.to_str().unwrap());
            }
            let success = (self.answer)(&line);
            self.log.lock().unwrap().push(line);
            Ok(CommandOutput {
                success,
                text: " no \n".to_owned(),
            })
        }
    }

    fn store(dir: &TempDir) -> (CertStore, String) {
        let name = CaName {
            common_name: "Sample App CA",
            organization: "Sample App",
        };
        let store = CertStore::open_or_create(dir.path(), name).unwrap();
        let thumbprint = hex(&SHA1_FOR_LEGACY_USE_ONLY, store.certificate_der(), "");
        (store, thumbprint)
    }

    #[test]
    fn a_trusted_ca_is_left_alone() {
        let dir = TempDir::new().unwrap();
        let (store, thumbprint) = store(&dir);
        for trusted in ["-store -user Root", "-store Root"] {
            let trusted = format!("certutil {trusted} {thumbprint}");
            let commands = FakeCommands::new(|line| line == trusted);
            assert_eq!(
                store.trust_with_certutil(&commands).unwrap(),
                TrustOutcome::AlreadyTrusted
            );
            assert_eq!(commands.log.lock().unwrap().last(), Some(&trusted));
        }
    }

    #[test]
    fn an_unknown_ca_replaces_older_ones_of_the_same_name() {
        let dir = TempDir::new().unwrap();
        let (store, thumbprint) = store(&dir);
        let commands = FakeCommands::new(|line| line.contains("-addstore"));
        assert_eq!(
            store.trust_with_certutil(&commands).unwrap(),
            TrustOutcome::Installed
        );
        assert_eq!(
            *commands.log.lock().unwrap(),
            [
                format!("certutil -store -user Root {thumbprint}"),
                format!("certutil -store Root {thumbprint}"),
                "certutil -delstore -user Root Sample App CA".to_owned(),
                format!(
                    "certutil -addstore -user Root {}",
                    dir.path().join("ca.crt").display()
                ),
            ]
        );
    }

    #[test]
    fn a_refusal_is_an_error() {
        let dir = TempDir::new().unwrap();
        let (store, _) = store(&dir);
        let error = store
            .trust_with_certutil(&FakeCommands::new(|_| false))
            .unwrap_err();
        assert!(matches!(error, TrustError::Refused(reason) if reason == "no"));
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_are_unsupported() {
        let dir = TempDir::new().unwrap();
        let (store, _) = store(&dir);
        let commands = FakeCommands::new(|_| true);
        assert!(matches!(
            store.ensure_trusted(&commands),
            Err(TrustError::Unsupported)
        ));
        assert!(commands.log.lock().unwrap().is_empty());
    }
}
