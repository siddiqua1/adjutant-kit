//! Points the system's proxy setting at the kit's proxy, and puts the old setting back later.
//!
//! [`SystemProxyGuard`] writes down what it is about to change before it changes anything. If
//! the application crashes, [`SystemProxyGuard::recover`] cleans up at the next start.
//!
//! What the user or another program changed in the meantime is left alone. An old proxy on this
//! computer only comes back if its program still runs. Otherwise all other programs would be sent
//! to an address where nobody answers, as if there was no connection.
//!
//! Several applications can do this at the same time. But each of them only knows what was there
//! when it started. If the first one also ends first, nobody can bring back the proxy from before
//! that the others replaced, and there is none in the end.

use std::fmt;
use std::fs;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use adjkit_core::{rename_with_retry, write_private_bytes_atomic};
use serde::{Deserialize, Serialize};

mod local;
#[cfg(feature = "system-proxy")]
mod user;

#[cfg(feature = "system-proxy")]
pub use user::UserProxySettings;

/// A program on this computer answers at once. Windows needs two seconds to say that there is none.
const ANSWER_TIME: Duration = Duration::from_millis(300);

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

    /// Returns whether a program listens at an address of this computer.
    fn answers(&self, address: SocketAddr) -> bool {
        TcpStream::connect_timeout(&address, ANSWER_TIME).is_ok()
    }
}

/// What became of the old settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The last run cleaned up after itself.
    NotNeeded,
    /// The old settings are back.
    Restored,
    /// The old settings are back, except for a proxy or a script on this computer whose program
    /// does not run any more. It is off now.
    LeftOff,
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
    target: SystemProxyTarget,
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
    /// Starts with [`Self::recover`]. When a change fails, the ones before it are undone. An old
    /// proxy on this computer that does not run is not remembered, and stays off later.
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
            target: target.clone(),
            changes,
        };
        for change in &guard.changes {
            set(&*guard.settings, change.setting, change.applied.as_ref())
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
                let recovery =
                    undo(settings, &state.changes).map_err(SystemProxyError::Settings)?;
                discard(state_file);
                tracing::info!(?recovery, "restored the system proxy after an unclean exit");
                Ok(recovery)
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

    /// Returns whether the system still sends its traffic to the target.
    ///
    /// The user and other programs can change the settings at any time, and nobody is told. Check
    /// this regularly to explain why nothing arrives. To take over again, restore this guard and
    /// enable a new one.
    pub fn is_active(&self) -> Result<bool, SystemProxyError> {
        use ProxySetting::{AutoConfigUrl, AutoDetect, ProxyEnable, ProxyServer};

        let read = |setting| {
            let value = self.settings.read(setting);
            value.map_err(SystemProxyError::Settings)
        };
        let script = read(AutoConfigUrl)?;
        let leads_here = match &self.target {
            SystemProxyTarget::Pac { url } => script == Some(SettingValue::Text(url.clone())),
            SystemProxyTarget::AllTraffic { proxy } => {
                let proxy = SettingValue::Text(proxy.to_string());
                !is_set(script.as_ref())
                    && is_on(read(ProxyEnable)?.as_ref())
                    && read(ProxyServer)? == Some(proxy)
            }
        };
        Ok(leads_here && !is_on(read(AutoDetect)?.as_ref()))
    }

    /// Restores the old settings now and reports whether it worked.
    ///
    /// Dropping the guard does the same, but only logs errors. After an error the state file
    /// stays, so that [`Self::recover`] can try again.
    pub fn restore(mut self) -> Result<Recovery, SystemProxyError> {
        self.restore_once()
    }

    fn restore_once(&mut self) -> Result<Recovery, SystemProxyError> {
        let changes = std::mem::take(&mut self.changes);
        if changes.is_empty() {
            return Ok(Recovery::NotNeeded);
        }
        let recovery = undo(&*self.settings, &changes).map_err(SystemProxyError::Settings)?;
        discard(&self.state_file);
        tracing::info!(?recovery, "system proxy restored");
        Ok(recovery)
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
        let changed: Vec<_> = self
            .changes
            .iter()
            .filter(|change| change.previous != change.applied)
            .map(|change| change.setting)
            .collect();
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

    let plan = |setting| {
        let previous = settings.read(setting)?;
        let applied = match (setting, target) {
            (AutoConfigUrl, SystemProxyTarget::Pac { url }) => Some(Text(url.clone())),
            // A PAC script would win over the fixed proxy, so it has to go.
            (AutoConfigUrl, SystemProxyTarget::AllTraffic { .. }) => None,
            (ProxyServer, SystemProxyTarget::AllTraffic { proxy }) => Some(Text(proxy.to_string())),
            // Stays, but it is needed later to tell whose proxy was switched off.
            (ProxyServer, SystemProxyTarget::Pac { .. }) => previous.clone(),
            (ProxyEnable, SystemProxyTarget::AllTraffic { .. }) => Some(Number(1)),
            (ProxyEnable, SystemProxyTarget::Pac { .. }) | (AutoDetect, _) => Some(Number(0)),
        };
        Ok::<_, io::Error>(Change {
            setting,
            previous,
            applied,
        })
    };
    let mut script = plan(AutoConfigUrl)?;
    let mut address = plan(ProxyServer)?;
    let mut switch = plan(ProxyEnable)?;
    let detection = plan(AutoDetect)?;

    // Do not come back to a proxy that is dead already. This includes our own one, if an earlier
    // run left it and its state file is gone.
    let is_dead = |change: &Change| {
        local::is_dead(
            settings,
            change.setting,
            change.previous.as_ref(),
            Some(target),
        )
    };
    if is_dead(&script) {
        script.previous = None;
    }
    if is_on(switch.previous.as_ref()) && is_dead(&address) {
        switch.previous = Some(Number(0));
        if matches!(target, SystemProxyTarget::AllTraffic { .. }) {
            address.previous = None;
        }
    }
    // An address goes before the switch that turns it on.
    Ok(vec![address, script, switch, detection])
}

/// Puts the old settings back, unless somebody else changed them in the meantime.
///
/// Tries everything before it returns the first error.
fn undo(settings: &dyn ProxySettings, changes: &[Change]) -> io::Result<Recovery> {
    let undo = Undo { settings, changes };
    // The fixed proxy comes first, because it depends on the script that is there now.
    let results = [undo.fixed_proxy(), undo.script(), undo.detection()];
    settings.announce();
    let mut recovery = Recovery::Restored;
    for result in results {
        if result? == Recovery::LeftOff {
            recovery = Recovery::LeftOff;
        }
    }
    Ok(recovery)
}

struct Undo<'a> {
    settings: &'a dyn ProxySettings,
    changes: &'a [Change],
}

/// A setting before our change, after it, and now.
struct Versions {
    previous: Option<SettingValue>,
    applied: Option<SettingValue>,
    current: Option<SettingValue>,
}

impl Versions {
    fn is_ours(&self) -> bool {
        self.current == self.applied
    }

    fn was_changed(&self) -> bool {
        self.previous != self.applied
    }
}

impl Undo<'_> {
    /// Restores the address of the fixed proxy and its switch. One without the other could turn on
    /// a proxy that nobody asked for, or turn off the one of another program.
    fn fixed_proxy(&self) -> io::Result<Recovery> {
        let address = self.versions(ProxySetting::ProxyServer)?;
        let switch = self.versions(ProxySetting::ProxyEnable)?;
        if !address.is_ours() {
            return Ok(leave_alone(ProxySetting::ProxyServer));
        }
        let is_dead = is_on(switch.previous.as_ref())
            && self.is_dead(ProxySetting::ProxyServer, address.previous.as_ref());
        let old_address = if is_dead && address.was_changed() {
            None
        } else {
            address.previous.as_ref()
        };

        // Somebody switched our proxy off. If there is a new script as well, it was the program
        // behind that script. It cannot bring back the proxy from before, because it only knows
        // ours, so this has to happen here. The script wins as long as it is there. Without one,
        // no proxy is wanted, and only our address has to go.
        let was_for_a_script = address.was_changed() && self.has_other_script()?;
        if !switch.is_ours() && !was_for_a_script {
            self.set(ProxySetting::ProxyServer, old_address)?;
            return Ok(leave_alone(ProxySetting::ProxyEnable));
        }

        // The switch goes first. As long as the address is ours, this can be repeated.
        let off = SettingValue::Number(0);
        let old_switch = if is_dead {
            Some(&off)
        } else {
            switch.previous.as_ref()
        };
        self.set(ProxySetting::ProxyEnable, old_switch)?;
        self.set(ProxySetting::ProxyServer, old_address)?;
        Ok(restored_unless(is_dead))
    }

    fn script(&self) -> io::Result<Recovery> {
        let script = self.versions(ProxySetting::AutoConfigUrl)?;
        if !script.is_ours() {
            return Ok(leave_alone(ProxySetting::AutoConfigUrl));
        }
        let previous = script.previous.as_ref();
        let is_dead = script.was_changed() && self.is_dead(ProxySetting::AutoConfigUrl, previous);
        let old_script = if is_dead { None } else { previous };
        self.set(ProxySetting::AutoConfigUrl, old_script)?;
        Ok(restored_unless(is_dead))
    }

    fn detection(&self) -> io::Result<Recovery> {
        let detection = self.versions(ProxySetting::AutoDetect)?;
        if !detection.is_ours() {
            return Ok(leave_alone(ProxySetting::AutoDetect));
        }
        self.set(ProxySetting::AutoDetect, detection.previous.as_ref())?;
        Ok(Recovery::Restored)
    }

    /// Whether a script is there that we neither set nor removed.
    fn has_other_script(&self) -> io::Result<bool> {
        let script = self.versions(ProxySetting::AutoConfigUrl)?;
        let is_new = !script.is_ours() && script.current != script.previous;
        Ok(is_new && is_set(script.current.as_ref()))
    }

    fn versions(&self, setting: ProxySetting) -> io::Result<Versions> {
        let current = self.settings.read(setting)?;
        let change = self.changes.iter().find(|change| change.setting == setting);
        // Older state files only contain what was changed.
        let (previous, applied) = change.map_or_else(
            || (current.clone(), current.clone()),
            |change| (change.previous.clone(), change.applied.clone()),
        );
        Ok(Versions {
            previous,
            applied,
            current,
        })
    }

    fn is_dead(&self, setting: ProxySetting, value: Option<&SettingValue>) -> bool {
        local::is_dead(self.settings, setting, value, None)
    }

    fn set(&self, setting: ProxySetting, value: Option<&SettingValue>) -> io::Result<()> {
        set(self.settings, setting, value)
    }
}

/// Changes a value, unless it is right already.
fn set(
    settings: &dyn ProxySettings,
    setting: ProxySetting,
    value: Option<&SettingValue>,
) -> io::Result<()> {
    if settings.read(setting)?.as_ref() == value {
        return Ok(());
    }
    settings.write(setting, value)
}

/// Also the normal case after a failed `enable`, for values it did not get to.
fn leave_alone(setting: ProxySetting) -> Recovery {
    tracing::debug!(?setting, "left a proxy setting that is not ours");
    Recovery::Restored
}

const fn restored_unless(is_dead: bool) -> Recovery {
    if is_dead {
        Recovery::LeftOff
    } else {
        Recovery::Restored
    }
}

const fn is_on(switch: Option<&SettingValue>) -> bool {
    matches!(switch, Some(SettingValue::Number(1..)))
}

const fn is_set(address: Option<&SettingValue>) -> bool {
    matches!(address, Some(SettingValue::Text(address)) if !address.is_empty())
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
