//! Points the system's proxy setting at the kit's proxy, and puts the old setting back later.
//!
//! [`SystemProxyGuard`] writes down what it is about to change before it changes anything. If
//! the application crashes, [`SystemProxyGuard::recover`] cleans up at the next start. Values
//! that the user or another program changed in the meantime are left alone.

use std::fmt;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use adjkit_core::{rename_with_retry, write_private_bytes_atomic};
use serde::{Deserialize, Serialize};

#[cfg(feature = "system-proxy")]
mod user;

#[cfg(feature = "system-proxy")]
pub use user::UserProxySettings;

/// Why the system proxy could not be set or restored.
#[derive(Debug, thiserror::Error)]
pub enum SystemProxyError {
    /// The kit can only change these settings on Windows. Users of other systems have to enter
    /// the proxy or PAC address themselves.
    #[error("the proxy settings of this system cannot be changed automatically")]
    Unsupported,
    /// The settings could not be read or changed.
    #[error("cannot access the system proxy settings: {0}")]
    Settings(#[source] io::Error),
    /// The file that remembers the old settings could not be used.
    #[error("cannot access `{}`: {source}", path.display())]
    StateFile {
        /// Path of the file.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
}

/// Which traffic the system sends to the proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemProxyTarget {
    /// Only the hosts named in a PAC script. This is the better choice, because everything else
    /// keeps working when the proxy does not.
    Pac {
        /// Address of the script.
        url: String,
    },
    /// Everything, for programs that ignore PAC scripts.
    ///
    /// Browsers still connect to this computer directly. Programs that do not get an error,
    /// unless `ProxyOptions::with_local_servers` allows it.
    AllTraffic {
        /// Address of the proxy.
        proxy: SocketAddr,
    },
}

/// One value of the proxy settings. The names are those that Windows uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxySetting {
    /// 1 when `ProxyServer` is in use, otherwise 0.
    ProxyEnable,
    /// Address of a fixed proxy.
    ProxyServer,
    /// Address of a PAC script. Takes precedence over a fixed proxy.
    AutoConfigUrl,
    /// 1 when the network may suggest a PAC script, otherwise 0. Takes precedence over both.
    AutoDetect,
}

/// The content of a [`ProxySetting`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SettingValue {
    /// A number.
    Number(u32),
    /// Text.
    Text(String),
}

/// Access to the proxy settings of the system.
///
/// `UserProxySettings` (feature `system-proxy`) is the real one. Tests use their own.
pub trait ProxySettings: Send + Sync {
    /// Returns a value, or `None` when it is not set.
    fn read(&self, setting: ProxySetting) -> io::Result<Option<SettingValue>>;

    /// Changes a value, or removes it when `value` is `None`.
    fn write(&self, setting: ProxySetting, value: Option<&SettingValue>) -> io::Result<()>;

    /// Tells running programs to load the settings again.
    fn announce(&self);
}

/// What [`SystemProxyGuard::recover`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The last run cleaned up after itself.
    NotNeeded,
    /// The last run did not clean up. The old settings are back.
    Restored,
    /// The last run did not clean up, and its state file is unreadable. The file was renamed,
    /// and the user should check the proxy settings.
    StateDamaged,
}

/// Keeps the system proxy pointed at a target until it is dropped.
///
/// All methods and the drop access the settings and a file, so call them where blocking is fine.
/// Only one process at a time may use the same state file.
#[must_use = "the old settings come back as soon as the guard is dropped"]
pub struct SystemProxyGuard {
    settings: Box<dyn ProxySettings>,
    state_file: PathBuf,
    /// Empty once everything is restored.
    changes: Vec<Change>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Change {
    setting: ProxySetting,
    previous: Option<SettingValue>,
    applied: Option<SettingValue>,
}

#[derive(Serialize, Deserialize)]
struct State {
    changes: Vec<Change>,
}

impl SystemProxyGuard {
    /// Points the system proxy at `target` and remembers the old settings in `state_file`.
    ///
    /// Starts with [`Self::recover`]. When a change fails, the ones before it are undone.
    pub fn enable(
        settings: impl ProxySettings + 'static,
        state_file: impl Into<PathBuf>,
        target: &SystemProxyTarget,
    ) -> Result<Self, SystemProxyError> {
        let state_file = state_file.into();
        Self::recover(&settings, &state_file)?;
        let changes = plan(&settings, target).map_err(SystemProxyError::Settings)?;
        save(&state_file, &changes)?;
        let guard = Self {
            settings: Box::new(settings),
            state_file,
            changes,
        };
        for change in &guard.changes {
            guard
                .settings
                .write(change.setting, change.applied.as_ref())
                .map_err(SystemProxyError::Settings)?;
        }
        guard.settings.announce();
        tracing::info!(?target, "system proxy set");
        Ok(guard)
    }

    /// Restores what a crashed run left behind.
    ///
    /// Call this at every start, also when the system proxy is not wanted this time.
    pub fn recover(
        settings: &dyn ProxySettings,
        state_file: &Path,
    ) -> Result<Recovery, SystemProxyError> {
        let failed = |source| state_file_error(state_file, source);
        let bytes = match fs::read(state_file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Recovery::NotNeeded);
            }
            Err(error) => return Err(failed(error)),
        };
        match serde_json::from_slice::<State>(&bytes) {
            Ok(state) => {
                undo(settings, &state.changes).map_err(SystemProxyError::Settings)?;
                discard(state_file);
                tracing::info!("restored the system proxy after an unclean exit");
                Ok(Recovery::Restored)
            }
            Err(error) => {
                // Keep the file for a closer look, but never let it block every later start.
                let mut aside = state_file.as_os_str().to_owned();
                aside.push(".damaged");
                rename_with_retry(state_file, Path::new(&aside)).map_err(failed)?;
                // Only the position, because the message can quote the content.
                tracing::warn!(
                    line = error.line(),
                    column = error.column(),
                    "the saved system proxy settings are unreadable"
                );
                Ok(Recovery::StateDamaged)
            }
        }
    }

    /// Tells running programs to load the settings again.
    ///
    /// Windows keeps a copy of the PAC script. Call this whenever
    /// [`PacHostRegistry::subscribe`](crate::pac::PacHostRegistry::subscribe) reports a change.
    pub fn announce(&self) {
        self.settings.announce();
    }

    /// Restores the old settings now and reports whether it worked.
    ///
    /// Dropping the guard does the same, but only logs errors. After an error the state file
    /// stays, so that [`Self::recover`] can try again.
    pub fn restore(mut self) -> Result<(), SystemProxyError> {
        self.restore_once()
    }

    fn restore_once(&mut self) -> Result<(), SystemProxyError> {
        let changes = std::mem::take(&mut self.changes);
        if changes.is_empty() {
            return Ok(());
        }
        undo(&*self.settings, &changes).map_err(SystemProxyError::Settings)?;
        discard(&self.state_file);
        tracing::info!("system proxy restored");
        Ok(())
    }
}

impl Drop for SystemProxyGuard {
    fn drop(&mut self) {
        if let Err(error) = self.restore_once() {
            tracing::error!(%error, "the system proxy could not be restored");
        }
    }
}

impl fmt::Debug for SystemProxyGuard {
    /// Leaves out the old values, because the address of a PAC script can contain a password.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let changed: Vec<_> = self.changes.iter().map(|change| change.setting).collect();
        formatter
            .debug_struct("SystemProxyGuard")
            .field("changed", &changed)
            .finish_non_exhaustive()
    }
}

/// Works out which values have to change, without changing any.
fn plan(settings: &dyn ProxySettings, target: &SystemProxyTarget) -> io::Result<Vec<Change>> {
    use ProxySetting::{AutoConfigUrl, AutoDetect, ProxyEnable, ProxyServer};
    use SettingValue::{Number, Text};

    let wanted = match target {
        SystemProxyTarget::Pac { url } => vec![
            (AutoConfigUrl, Some(Text(url.clone()))),
            (ProxyEnable, Some(Number(0))),
            (AutoDetect, Some(Number(0))),
        ],
        // A PAC script would win over the fixed proxy, so it has to go.
        SystemProxyTarget::AllTraffic { proxy } => vec![
            (ProxyServer, Some(Text(proxy.to_string()))),
            (ProxyEnable, Some(Number(1))),
            (AutoConfigUrl, None),
            (AutoDetect, Some(Number(0))),
        ],
    };
    let mut current = Vec::new();
    for (setting, _) in &wanted {
        current.push(settings.read(*setting)?);
    }

    // The settings already name our proxy: an earlier run left them, and its state file is gone.
    // Restoring that would leave the system without a working proxy.
    if current[0] == wanted[0].1 {
        current[0] = None;
        if wanted[1].1 == Some(Number(1)) {
            current[1] = Some(Number(0));
        }
    }

    Ok(wanted
        .into_iter()
        .zip(current)
        .filter(|((_, applied), previous)| applied != previous)
        .map(|((setting, applied), previous)| Change {
            setting,
            previous,
            applied,
        })
        .collect())
}

/// Puts back every value that is still the way we left it. Tries all of them before it returns
/// the first error.
fn undo(settings: &dyn ProxySettings, changes: &[Change]) -> io::Result<()> {
    let mut result = Ok(());
    for change in changes {
        let restored = settings.read(change.setting).and_then(|current| {
            if current == change.applied {
                return settings.write(change.setting, change.previous.as_ref());
            }
            // Also the normal case after a failed `enable`, for values it did not get to.
            tracing::debug!(setting = ?change.setting, "left a proxy setting that is not ours");
            Ok(())
        });
        result = result.and(restored);
    }
    settings.announce();
    result
}

fn save(state_file: &Path, changes: &[Change]) -> Result<(), SystemProxyError> {
    let state = State {
        changes: changes.to_vec(),
    };
    serde_json::to_vec_pretty(&state)
        .map_err(io::Error::from)
        .and_then(|bytes| write_private_bytes_atomic(state_file, &bytes))
        .map_err(|source| state_file_error(state_file, source))
}

/// Deletes the state file after everything is restored. A leftover file does no harm, because
/// restoring again finds no value that is still ours.
fn discard(state_file: &Path) {
    if let Err(error) = fs::remove_file(state_file) {
        tracing::warn!(%error, "could not delete the saved system proxy settings");
    }
}

fn state_file_error(path: &Path, source: io::Error) -> SystemProxyError {
    SystemProxyError::StateFile {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests;
