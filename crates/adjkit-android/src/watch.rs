//! Keeping devices attached for as long as the application runs.

mod coordinator;
mod session;
mod status;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use adjkit_core::RedactionPolicy;
use tokio::sync::{Notify, watch};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::adb::{Adb, AdbError, ListedDevice, ListedState};
use crate::certificate::CaCertificate;
use crate::device::{Answer, Device, Registry, canonical_address, group_by_device, identify_all};
use crate::journal::Journal;
use crate::setup::{Setup, SetupError, Undone};
use coordinator::{Connector, Coordinator};
use status::Board;
pub use status::{DeviceState, DeviceStatus, WatchPhase, WatchStatus};

/// How often devices are looked at.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const NEW_DEVICE_PAUSE: Duration = Duration::from_secs(1);

/// Opens one proxy listener per device.
///
/// Every device gets a listener of its own, so the listener alone tells which device a request
/// came from. [`Device::source`] gives the matching description.
pub trait DeviceHost: Send + Sync + 'static {
    /// Whatever keeps the listener open.
    type Listener: Send + 'static;

    /// Opens a listener for the device on `127.0.0.1` and returns its port.
    ///
    /// Called before the device is changed. The returned future is dropped if the device
    /// disappears or the watcher stops. After an error it is called again later.
    fn open(
        &self,
        device: &Device,
    ) -> impl Future<Output = Result<(u16, Self::Listener), Box<dyn Error + Send + Sync>>> + Send;

    /// Closes the listener. The default drops it.
    ///
    /// Called for every opened listener, after the device was put back to normal or has
    /// disappeared. Only if [`DeviceWatcher::run`] itself is dropped, so is the listener.
    fn close(&self, device: &Device, listener: Self::Listener) -> impl Future<Output = ()> + Send {
        let _ = device;
        async move { drop(listener) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Automatic,
    Pinned(String),
}

impl Target {
    /// Returns true if the device under this serial may be attached.
    fn includes(&self, serial: &str) -> bool {
        match self {
            Self::Automatic => true,
            Self::Pinned(pinned) => canonical_address(pinned) == canonical_address(serial),
        }
    }
}

/// Which devices to attach, and how.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    target: Target,
    state_dir: PathBuf,
    certificate: Option<CaCertificate>,
    app: Option<String>,
    check_url: Option<String>,
}

impl WatchConfig {
    /// Attaches every usable device.
    ///
    /// Set an app with [`Self::with_app`] to leave devices alone that have nothing to do with
    /// it, such as the user's phone.
    ///
    /// `state_dir` holds the notes that are needed to undo the changes after a crash, so it has
    /// to be the same folder every time. Do not share it between applications.
    #[must_use]
    pub fn automatic(state_dir: impl Into<PathBuf>) -> Self {
        Self::new(Target::Automatic, state_dir.into())
    }

    /// Attaches only the device with this serial, such as `127.0.0.1:16384`.
    ///
    /// Other devices are not touched, except to undo what an earlier run left on them.
    #[must_use]
    pub fn pinned(serial: impl Into<String>, state_dir: impl Into<PathBuf>) -> Self {
        Self::new(Target::Pinned(serial.into()), state_dir.into())
    }

    fn new(target: Target, state_dir: PathBuf) -> Self {
        Self {
            target,
            state_dir,
            certificate: None,
            app: None,
            check_url: None,
        }
    }

    /// Adds this certificate to the system store of each device.
    ///
    /// This needs root access and works up to Android 13. The certificate is removed again at the
    /// end, but `adb` keeps its root access, and the system folder can stay writable, until the
    /// device restarts.
    #[must_use]
    pub fn with_certificate(mut self, certificate: CaCertificate) -> Self {
        self.certificate = Some(certificate);
        self
    }

    /// Attaches a device only while this app runs on it, for example `com.example.app`.
    ///
    /// A device stays attached for a minute after the app was closed, so that restarting the app
    /// does not interrupt anything.
    #[must_use]
    pub fn with_app(mut self, package: impl Into<String>) -> Self {
        self.app = Some(package.into());
        self
    }

    /// Lets each device fetch this URL through the proxy before the proxy is set.
    ///
    /// The proxy has to answer the URL itself with status 200. Devices without `curl` skip this.
    #[must_use]
    pub fn with_check_url(mut self, url: impl Into<String>) -> Self {
        self.check_url = Some(url.into());
        self
    }
}

/// Finds devices, attaches them to the proxy listeners of a [`DeviceHost`], and detaches them.
///
/// Problems do not end the watcher. They are part of the status, and are tried again with
/// growing delays.
pub struct DeviceWatcher<H> {
    shared: Arc<Shared<H>>,
}

impl<H> fmt::Debug for DeviceWatcher<H> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceWatcher")
            .field("target", &self.shared.target)
            .finish_non_exhaustive()
    }
}

impl<H: DeviceHost> DeviceWatcher<H> {
    /// Creates a watcher. Nothing happens until [`Self::run`] is called.
    #[must_use]
    pub fn new(adb: Adb, config: WatchConfig, host: H) -> Self {
        let pinned = match &config.target {
            Target::Automatic => None,
            Target::Pinned(serial) => Some(serial.clone()),
        };
        Self {
            shared: Arc::new(Shared {
                setup: Setup {
                    adb,
                    journal: Journal::new(&config.state_dir),
                    certificate: config.certificate,
                    app: config.app,
                    check_url: config.check_url,
                    pinned,
                },
                host,
                target: config.target,
                registry_path: registry_path(&config.state_dir),
                redaction: RedactionPolicy::for_current_user(),
                board: Board::new(),
                emulators: Mutex::default(),
                listed: watch::Sender::new(None),
                list_now: Notify::new(),
            }),
        }
    }

    /// Returns the status, which changes while the watcher runs.
    #[must_use]
    pub fn status(&self) -> watch::Receiver<WatchStatus> {
        self.shared.board.subscribe()
    }

    /// Watches until `cancel` is triggered, then detaches all devices and returns.
    ///
    /// Detaching normally takes about a second and is given up after half a minute. Whatever
    /// could not be undone is tried again in the next run. The same happens if the future is
    /// dropped, so trigger `cancel` and wait instead.
    pub async fn run(self, cancel: CancellationToken) {
        let shared = &self.shared;
        let mut coordinator = Coordinator::new(Arc::clone(shared), cancel.clone()).await;
        let mut connector = Connector::new(shared);
        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            () = coordinator.run() => {}
            () = connector.run() => {}
        }
        shared.board.set_phase(WatchPhase::Stopping);
        coordinator.finish().await;
        shared.board.set_devices(Vec::new());
        shared.board.set_phase(WatchPhase::Stopped);
    }
}

/// What the tasks of one watcher have in common.
struct Shared<H> {
    setup: Setup,
    host: H,
    target: Target,
    registry_path: PathBuf,
    /// Applied to everything in the status that does not come from this crate.
    redaction: RedactionPolicy,
    board: Board,
    emulators: Mutex<Emulators>,
    /// The latest device list, or `None` while there is no working `adb`.
    listed: watch::Sender<Option<Vec<ListedDevice>>>,
    /// Asks for a new device list without waiting for the next regular one.
    list_now: Notify,
}

/// What is known about local emulators, by address.
#[derive(Debug, Default)]
struct Emulators {
    names: BTreeMap<String, String>,
    /// Addresses that `adb` could not connect to, and what it said.
    failed: BTreeMap<String, String>,
}

impl<H> Shared<H> {
    fn emulators(&self) -> MutexGuard<'_, Emulators> {
        self.emulators
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Turns an error into a reason for the status.
    fn reason(&self, error: &dyn fmt::Display) -> String {
        self.redaction.redact_text(&error.to_string())
    }
}

fn registry_path(state_dir: &Path) -> PathBuf {
    state_dir.join("devices.json")
}

/// A device that an earlier run could not put back to normal.
#[derive(Debug)]
pub struct Leftover {
    /// Same as [`Device::id`].
    pub device_id: String,
    /// Name for the user.
    pub name: String,
    /// Whether the device is back to normal now.
    pub result: Result<(), SetupError>,
}

/// Puts devices back to normal that an earlier run left attached, for example because it crashed.
///
/// A [`DeviceWatcher`] does this on its own, so this function is for a separate repair command.
/// Do not call it while a watcher runs, or its devices lose their proxy. `state_dir` is the
/// folder given to [`WatchConfig`].
///
/// Returns one entry for every device that needed it, also for those that are not connected.
/// Fails only if `adb` does not work at all.
pub async fn restore_leftovers(
    adb: &Adb,
    state_dir: impl Into<PathBuf>,
) -> Result<Vec<Leftover>, AdbError> {
    let state_dir = state_dir.into();
    let journal = Journal::new(&state_dir);
    let records = journal.load_all().await;
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let connected = connected_devices(adb, &registry_path(&state_dir)).await?;
    let setup = Setup {
        adb: adb.clone(),
        journal,
        certificate: None,
        app: None,
        check_url: None,
        pinned: None,
    };
    let mut leftovers = Vec::new();
    for record in records {
        let result = match connected.get(&record.device_id) {
            None => Err(SetupError::NotConnected),
            Some(serial) => match setup.undo(&record.device_id, serial).await {
                Ok(Undone::Completely) => Ok(()),
                Ok(Undone::ExceptCertificate(error)) | Err(error) => Err(error),
            },
        };
        leftovers.push(Leftover {
            device_id: record.device_id,
            name: record.name,
            result,
        });
    }
    Ok(leftovers)
}

/// Returns a serial of every device that answers, by device id.
async fn connected_devices(
    adb: &Adb,
    registry_path: &Path,
) -> Result<BTreeMap<String, String>, AdbError> {
    let listed = adb.devices().await?;
    let is_listed = |address: &String| {
        listed
            .iter()
            .any(|device| canonical_address(&device.serial) == *address)
    };
    let emulators = adb.emulators().await.into_iter();
    let addresses = emulators
        .map(|emulator| emulator.address)
        .filter(|address| !is_listed(address));
    let connected = adb.connect_all(addresses).await;
    if connected
        .iter()
        .any(|(_, result)| matches!(result, Ok(true)))
    {
        // `adb` lists a new device as offline for a moment.
        sleep(NEW_DEVICE_PAUSE).await;
    }

    let listed = adb.devices().await?.into_iter();
    let ready = listed.filter(|device| device.state == ListedState::Ready);
    let answers = identify_all(adb, ready.map(|device| device.serial)).await;
    let known = answers
        .into_iter()
        .filter_map(|(serial, answer)| match answer {
            Ok(Answer::Ready(identity)) => Some((serial, identity)),
            _ => None,
        });
    let mut registry = Registry::load(registry_path);
    let mut serials = BTreeMap::new();
    for (identity, group) in group_by_device(known) {
        let taken: BTreeSet<String> = serials.keys().cloned().collect();
        let id = registry.id(&identity, &group, &taken);
        serials.insert(id, group[0].clone());
    }
    Ok(serials)
}
