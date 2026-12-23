//! What a user interface can show about the watcher and its devices.

use serde::Serialize;
use tokio::sync::watch;

use crate::adb::AdbProgram;
use crate::setup::AttachStep;

/// What the watcher as a whole is doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum WatchPhase {
    /// The first look at the devices is not finished yet.
    Starting,
    /// There is no `adb` program. The watcher keeps looking for one.
    AdbMissing {
        /// What the user can do about it.
        reason: String,
    },
    /// The `adb` program does not work. The watcher keeps trying.
    AdbFailed {
        /// What went wrong, in plain words.
        reason: String,
    },
    /// There is no device that may be attached. With a pinned device, others do not count.
    Searching,
    /// There is at least one device that may be attached; see [`WatchStatus::devices`].
    Watching,
    /// The devices are being put back to normal.
    Stopping,
    /// The watcher is done.
    Stopped,
}

/// What is known about one device, and what the watcher does with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DeviceState {
    /// `adb` could not connect to this address.
    ConnectionFailed {
        /// What `adb` said about it.
        reason: String,
    },
    /// The user has to allow the connection on the screen of the device.
    WaitingForAuthorization,
    /// `adb` is still connecting to the device.
    Connecting,
    /// `adb` knows the device, but has no working connection to it.
    Offline,
    /// The user of this computer is not allowed to use the USB device.
    NoPermission,
    /// The device is in a mode without Android, such as `recovery`.
    WrongMode {
        /// Name of the mode.
        mode: String,
    },
    /// Android is still starting on the device.
    Starting,
    /// The device is connected, but does not answer. It is asked again later.
    NotAnswering,
    /// Another device is pinned, so this one is left alone.
    NotSelected,
    /// The device is ready, but the app is not running on it.
    WaitingForApp,
    /// The device is being set up.
    Attaching {
        /// What is happening right now.
        step: AttachStep,
    },
    /// The device uses the local proxy.
    Attached {
        /// Port of the local proxy for this device.
        port: u16,
        /// The app was already running when the certificate was installed. It has to be
        /// restarted once before it trusts the proxy.
        restart_app: bool,
    },
    /// The device is being put back to normal.
    Detaching,
    /// Setting up the device failed. It is tried again after a while.
    Failed {
        /// What went wrong, in plain words.
        reason: String,
    },
}

/// One device in the status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeviceStatus {
    /// Stable id, once the device has said who it is. See [`Device::id`](crate::Device::id).
    pub id: Option<String>,
    /// What `adb` calls the device at the moment.
    pub serial: String,
    /// Name for the user.
    pub name: String,
    /// What is happening with the device.
    #[serde(flatten)]
    pub state: DeviceState,
}

/// Everything a user interface needs to know. The names and serials of devices are the only
/// private data in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchStatus {
    /// What the watcher as a whole is doing.
    #[serde(flatten)]
    pub phase: WatchPhase,
    /// The `adb` program in use. The home folder of the user is left out of its path.
    pub adb: Option<AdbProgram>,
    /// All devices that `adb` lists or that could be connected.
    pub devices: Vec<DeviceStatus>,
}

impl WatchStatus {
    /// Returns the status of the device with this id.
    #[must_use]
    pub fn device(&self, id: &str) -> Option<&DeviceStatus> {
        self.devices
            .iter()
            .find(|device| device.id.as_deref() == Some(id))
    }
}

/// Publishes the status, and logs every change once.
#[derive(Debug)]
pub(super) struct Board {
    status: watch::Sender<WatchStatus>,
}

impl Board {
    pub(super) fn new() -> Self {
        Self {
            status: watch::Sender::new(WatchStatus {
                phase: WatchPhase::Starting,
                adb: None,
                devices: Vec::new(),
            }),
        }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<WatchStatus> {
        self.status.subscribe()
    }

    pub(super) fn set_phase(&self, phase: WatchPhase) {
        self.status.send_if_modified(|status| {
            let is_new = status.phase != phase;
            if is_new {
                tracing::info!(?phase, "device watcher");
                status.phase = phase;
            }
            is_new
        });
    }

    pub(super) fn set_adb(&self, adb: Option<AdbProgram>) {
        self.status.send_if_modified(|status| {
            let is_new = status.adb != adb;
            status.adb = adb;
            is_new
        });
    }

    /// Adds a device, unless it is there already.
    pub(super) fn add(&self, device: DeviceStatus) {
        self.status.send_if_modified(|status| {
            let is_new = device
                .id
                .as_deref()
                .is_none_or(|id| status.device(id).is_none());
            if is_new {
                log_found(&device);
                status.devices.push(device);
            }
            is_new
        });
    }

    /// Changes the state of a device, unless it has disappeared in the meantime.
    pub(super) fn set_state(&self, id: &str, state: DeviceState) {
        self.status.send_if_modified(|status| {
            let device = status
                .devices
                .iter_mut()
                .find(|device| device.id.as_deref() == Some(id));
            let Some(device) = device.filter(|device| device.state != state) else {
                return false;
            };
            tracing::info!(device = id, ?state, "device state");
            device.state = state;
            true
        });
    }

    /// Replaces the list of devices. Those with an id keep the state they have.
    pub(super) fn set_devices(&self, mut devices: Vec<DeviceStatus>) {
        self.status.send_if_modified(|status| {
            for device in &mut devices {
                let known = device.id.as_deref().and_then(|id| status.device(id));
                if let Some(known) = known {
                    device.state = known.state.clone();
                } else if !status.devices.contains(device) {
                    log_found(device);
                }
            }
            let is_new = status.devices != devices;
            status.devices = devices;
            is_new
        });
    }
}

fn log_found(device: &DeviceStatus) {
    tracing::info!(
        device = device.id,
        serial = device.serial,
        name = device.name,
        state = ?device.state,
        "device found"
    );
}
