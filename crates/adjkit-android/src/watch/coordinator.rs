//! Finds out which devices there are, and gives each of them a task of its own.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use adjkit_core::{Backoff, BackoffPolicy};
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinSet, spawn_blocking};
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;

use super::session::Session;
use super::status::{DeviceState, DeviceStatus, WatchPhase};
use super::{DeviceHost, POLL_INTERVAL, Shared, Target};
use crate::adb::{AdbError, ListedDevice, ListedState};
use crate::device::{
    Answer, Device, Identity, Registry, canonical_address, group_by_device, identify_all,
};
use crate::setup::AttachStep;

/// A device is gone after it was missing from this many lists in a row. A single gap is common
/// and must not interrupt a working connection.
const MISSING_LIMIT: u32 = 3;
/// `adb` is broken after this many failures in a row, if it worked before.
const FAILURE_LIMIT: u32 = 5;
/// A device that hangs is asked less and less often, down to this.
const MAX_SILENT_DELAY: Duration = Duration::from_secs(30);
const CONNECT_INTERVAL: Duration = Duration::from_secs(10);
/// How long to leave an address alone that `adb` could not connect to. Other programs use these
/// ports, too.
const FAILED_PAUSE: Duration = Duration::from_secs(60);

/// Watches the device list and starts one [`Session`] per device.
pub(super) struct Coordinator<H> {
    shared: Arc<Shared<H>>,
    cancel: CancellationToken,
    sessions: JoinSet<()>,
    tracked: BTreeMap<String, Tracked>,
    /// Who is behind a connection. A device that reconnects may have been replaced.
    identities: HashMap<Connection, Identity>,
    unready: BTreeMap<String, Unready>,
    registry: Registry,
    saved_registry: Registry,
    /// An earlier run left devices attached, so all of them have to be looked at.
    has_leftovers: bool,
    failures: u32,
}

/// Serial and transport number; `adb` counts the number up with every new connection.
type Connection = (String, Option<u64>);

struct Tracked {
    identity: Identity,
    serials: Vec<String>,
    /// Lists in a row that did not contain the device.
    missing: u32,
    /// Tells the session where to find the device, or that it is gone.
    presence: watch::Sender<Option<Device>>,
    session: AbortHandle,
}

/// A listed device that has not said who it is yet.
enum Unready {
    Starting,
    Silent { backoff: Backoff, retry_at: Instant },
}

impl<H: DeviceHost> Coordinator<H> {
    pub(super) async fn new(shared: Arc<Shared<H>>, cancel: CancellationToken) -> Self {
        let path = shared.registry_path.clone();
        let registry = spawn_blocking(move || Registry::load(&path)).await;
        let registry = registry.unwrap_or_default();
        Self {
            has_leftovers: !shared.setup.journal.load_all().await.is_empty(),
            shared,
            cancel,
            sessions: JoinSet::new(),
            tracked: BTreeMap::new(),
            identities: HashMap::new(),
            unready: BTreeMap::new(),
            saved_registry: registry.clone(),
            registry,
            failures: 0,
        }
    }

    /// Never returns.
    pub(super) async fn run(&mut self) {
        loop {
            self.poll().await;
            tokio::select! {
                () = sleep(POLL_INTERVAL) => {}
                () = self.shared.list_now.notified() => {}
            }
        }
    }

    /// Waits until every session has detached its device.
    pub(super) async fn finish(mut self) {
        while let Some(result) = self.sessions.join_next().await {
            log_failure(result);
        }
    }

    async fn poll(&mut self) {
        let result = self.shared.setup.adb.devices().await;
        let adb = self.shared.setup.adb.program();
        let adb = adb.map(|adb| adb.without_home(&self.shared.redaction));
        self.shared.board.set_adb(adb);
        match result {
            Ok(listed) => {
                self.failures = 0;
                self.ask(&listed).await;
                self.track(&listed);
                self.publish(&listed);
                let mut serials = self.tracked.values().filter_map(Tracked::serial);
                let is_any_usable = serials.any(|serial| self.shared.target.includes(&serial));
                self.shared.board.set_phase(if is_any_usable {
                    WatchPhase::Watching
                } else {
                    WatchPhase::Searching
                });
                self.save_registry().await;
                self.shared.listed.send_replace(Some(listed));
            }
            Err(error) => self.list_failed(&error),
        }
    }

    /// Attached devices are left alone here. Their sessions notice themselves if `adb` is broken
    /// for longer.
    fn list_failed(&mut self, error: &AdbError) {
        self.shared.listed.send_replace(None);
        self.failures += 1;
        let is_in_use = self.tracked.values().any(Tracked::is_present);
        if is_in_use && self.failures < FAILURE_LIMIT {
            tracing::debug!(%error, "the devices could not be listed");
            return;
        }
        self.publish(&[]);
        let reason = self.shared.reason(error);
        self.shared.board.set_phase(match error {
            AdbError::NotFound | AdbError::ConfiguredNotFound(_) => {
                WatchPhase::AdbMissing { reason }
            }
            _ => WatchPhase::AdbFailed { reason },
        });
    }

    /// Asks new devices who they are.
    async fn ask(&mut self, listed: &[ListedDevice]) {
        let ready: Vec<Connection> = listed
            .iter()
            .filter(|device| device.state == ListedState::Ready)
            .map(connection)
            .collect();
        self.identities.retain(|known, _| ready.contains(known));
        self.unready
            .retain(|serial, _| ready.iter().any(|(listed, _)| listed == serial));

        let now = Instant::now();
        let unknown: Vec<Connection> = ready
            .into_iter()
            .filter(|connection| !self.identities.contains_key(connection))
            .filter(|(serial, _)| self.has_leftovers || self.shared.target.includes(serial))
            .filter(|(serial, _)| {
                !matches!(self.unready.get(serial), Some(Unready::Silent { retry_at, .. }) if now < *retry_at)
            })
            .collect();
        let serials = unknown.iter().map(|(serial, _)| serial.clone());
        for (serial, answer) in identify_all(&self.shared.setup.adb, serials).await {
            match answer {
                Ok(Answer::Ready(identity)) => {
                    self.unready.remove(&serial);
                    let connection = unknown.iter().find(|(known, _)| *known == serial);
                    self.identities
                        .extend(connection.map(|known| (known.clone(), identity)));
                }
                Ok(Answer::Starting) => {
                    self.unready.insert(serial, Unready::Starting);
                }
                Err(error) => {
                    let mut backoff = match self.unready.remove(&serial) {
                        Some(Unready::Silent { backoff, .. }) => backoff,
                        _ => BackoffPolicy::doubling(POLL_INTERVAL, MAX_SILENT_DELAY).start(),
                    };
                    let retry_at = Instant::now() + backoff.next_delay();
                    tracing::debug!(serial, %error, "the device does not answer");
                    self.unready
                        .insert(serial, Unready::Silent { backoff, retry_at });
                }
            }
        }
    }

    /// Finds out which connections belong to which device, and tells the sessions.
    fn track(&mut self, listed: &[ListedDevice]) {
        let known = listed.iter().filter_map(|device| {
            let identity = self.identities.get(&connection(device))?;
            Some((device.serial.clone(), identity.clone()))
        });
        let mut present = BTreeSet::new();
        let mut others = Vec::new();
        for (identity, serials) in group_by_device(known) {
            let mut tracked = self.tracked.iter();
            match tracked.find(|(_, tracked)| tracked.identity.is_same_device(&identity)) {
                Some((id, _)) => {
                    let id = id.clone();
                    self.registry.moved(&id, &serials);
                    self.update(&id, identity, serials);
                    present.insert(id);
                }
                None => others.push((identity, serials)),
            }
        }
        for (identity, serials) in others {
            let taken = self.taken_ids(&present, &serials);
            let id = self.registry.id(&identity, &serials, &taken);
            self.update(&id, identity, serials);
            present.insert(id);
        }
        let is_present =
            |(id, tracked): (&String, &Tracked)| present.contains(id).then(|| tracked.addresses());
        let in_use: BTreeSet<String> = self
            .tracked
            .iter()
            .filter_map(is_present)
            .flatten()
            .collect();
        for (id, tracked) in &mut self.tracked {
            if !present.contains(id) {
                tracked.missing += 1;
                // This is no gap if other devices are in its place now.
                let is_replaced = tracked.addresses().is_subset(&in_use);
                if is_replaced || tracked.missing >= MISSING_LIMIT {
                    tracked
                        .presence
                        .send_if_modified(|device| device.take().is_some());
                }
            }
        }
        while let Some(result) = self.sessions.try_join_next() {
            log_failure(result);
        }
        self.tracked
            .retain(|_, tracked| tracked.is_present() || !tracked.session.is_finished());
    }

    /// Returns the ids that a device under these serials cannot have, because another device
    /// uses them.
    fn taken_ids(&self, present: &BTreeSet<String>, serials: &[String]) -> BTreeSet<String> {
        let addresses = canonical_addresses(serials);
        // A device that is missing for a moment keeps its id, unless it was replaced or
        // restarted and is now back in the same place.
        let missing = self.tracked.iter().filter(|(_, tracked)| {
            tracked.is_present() && tracked.addresses().is_disjoint(&addresses)
        });
        let missing = missing.map(|(id, _)| id.clone());
        present.iter().cloned().chain(missing).collect()
    }

    /// Passes on where a device can be reached now, starting a session for a new device.
    fn update(&mut self, id: &str, identity: Identity, serials: Vec<String>) {
        let current = self.tracked.get(id).and_then(Tracked::serial);
        let device = Device {
            id: id.to_owned(),
            serial: self.preferred(&serials, current.as_deref()).to_owned(),
            name: self.name(&serials, identity.model()),
        };
        // The session changes the state of the device, so the device has to be there first.
        self.shared.board.add(DeviceStatus {
            id: Some(device.id.clone()),
            serial: device.serial.clone(),
            name: device.name.clone(),
            state: DeviceState::Attaching {
                step: AttachStep::CleaningUp,
            },
        });
        let tracked = self.tracked.entry(id.to_owned()).or_insert_with(|| {
            let (presence, receiver) = watch::channel(None);
            let shared = Arc::clone(&self.shared);
            let session = Session::new(shared, id.to_owned(), receiver, self.cancel.clone());
            Tracked {
                identity: identity.clone(),
                serials: Vec::new(),
                missing: 0,
                presence,
                session: self.sessions.spawn(session.run()),
            }
        });
        tracked.identity = identity;
        tracked.serials = serials;
        tracked.missing = 0;
        tracked.presence.send_if_modified(|known| {
            let is_new = known.as_ref() != Some(&device);
            *known = Some(device);
            is_new
        });
        if tracked.session.is_finished() {
            let reason =
                "an internal error ended the work on this device; reconnect it to try again";
            self.shared.board.set_state(
                id,
                DeviceState::Failed {
                    reason: reason.to_owned(),
                },
            );
        }
    }

    /// Chooses the connection to use. Changing it later is possible, but interrupts the device.
    fn preferred<'a>(&self, serials: &'a [String], current: Option<&str>) -> &'a str {
        let names = &self.shared.emulators().names;
        let is_pinned = |serial: &&String| match self.shared.target {
            Target::Automatic => false,
            Target::Pinned(_) => self.shared.target.includes(serial),
        };
        let is_current = |serial: &&String| current == Some(serial.as_str());
        let is_named = |serial: &&String| names.contains_key(&canonical_address(serial));
        serials
            .iter()
            .find(is_pinned)
            .or_else(|| serials.iter().find(is_current))
            .or_else(|| serials.iter().find(is_named))
            .unwrap_or(&serials[0])
    }

    fn name(&self, serials: &[String], model: Option<&str>) -> String {
        let names = &self.shared.emulators().names;
        serials
            .iter()
            .find_map(|serial| names.get(&canonical_address(serial)).map(String::as_str))
            .or(model)
            .unwrap_or(&serials[0])
            .to_owned()
    }

    fn publish(&self, listed: &[ListedDevice]) {
        let mut shown = BTreeSet::new();
        let mut devices = Vec::new();
        for tracked in self.tracked.values() {
            let Some(device) = tracked.presence.borrow().clone() else {
                continue;
            };
            shown.extend(tracked.addresses());
            devices.push(DeviceStatus {
                id: Some(device.id),
                serial: device.serial,
                name: device.name,
                state: DeviceState::NotSelected,
            });
        }
        for device in listed {
            // The same device may be listed twice, for example once offline and once ready.
            if !shown.insert(canonical_address(&device.serial)) {
                continue;
            }
            devices.push(DeviceStatus {
                id: None,
                serial: device.serial.clone(),
                name: self.name(
                    std::slice::from_ref(&device.serial),
                    device.model.as_deref(),
                ),
                state: self.unusable_state(device),
            });
        }
        let failed = self.shared.emulators().failed.clone();
        for (address, reason) in failed {
            if shown.insert(address.clone()) {
                devices.push(DeviceStatus {
                    id: None,
                    name: self.name(std::slice::from_ref(&address), None),
                    serial: address,
                    state: DeviceState::ConnectionFailed { reason },
                });
            }
        }
        self.shared.board.set_devices(devices);
    }

    fn unusable_state(&self, device: &ListedDevice) -> DeviceState {
        match &device.state {
            ListedState::Ready => match self.unready.get(&device.serial) {
                Some(Unready::Starting) => DeviceState::Starting,
                Some(Unready::Silent { .. }) => DeviceState::NotAnswering,
                None => DeviceState::NotSelected,
            },
            ListedState::Offline => DeviceState::Offline,
            ListedState::Unauthorized => DeviceState::WaitingForAuthorization,
            ListedState::Connecting => DeviceState::Connecting,
            ListedState::NoPermission => DeviceState::NoPermission,
            ListedState::Other(mode) => DeviceState::WrongMode { mode: mode.clone() },
        }
    }

    async fn save_registry(&mut self) {
        if self.registry == self.saved_registry {
            return;
        }
        self.saved_registry = self.registry.clone();
        let registry = self.registry.clone();
        let path = self.shared.registry_path.clone();
        let saved = spawn_blocking(move || registry.save(&path)).await;
        if let Err(error) = saved.map_err(std::io::Error::other).flatten() {
            tracing::warn!(%error, "the known devices could not be saved; ids may change");
        }
    }
}

impl Tracked {
    fn serial(&self) -> Option<String> {
        self.presence
            .borrow()
            .as_ref()
            .map(|device| device.serial.clone())
    }

    fn is_present(&self) -> bool {
        self.presence.borrow().is_some()
    }

    fn addresses(&self) -> BTreeSet<String> {
        canonical_addresses(&self.serials)
    }
}

fn canonical_addresses(serials: &[String]) -> BTreeSet<String> {
    serials
        .iter()
        .map(|serial| canonical_address(serial))
        .collect()
}

fn connection(device: &ListedDevice) -> Connection {
    (device.serial.clone(), device.transport_id)
}

fn log_failure(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        tracing::error!(%error, "the work on a device ended unexpectedly");
    }
}

/// Connects local emulators that `adb` does not find on its own.
pub(super) struct Connector<'a, H> {
    shared: &'a Shared<H>,
    paused: BTreeMap<String, Instant>,
    /// Network devices that were offline in the last round.
    offline: BTreeSet<String>,
}

impl<'a, H> Connector<'a, H> {
    pub(super) fn new(shared: &'a Shared<H>) -> Self {
        Self {
            shared,
            paused: BTreeMap::new(),
            offline: BTreeSet::new(),
        }
    }

    /// Never returns.
    pub(super) async fn run(&mut self) {
        let mut listed = self.shared.listed.subscribe();
        loop {
            // Without a working `adb` there is nothing to connect.
            let devices = listed.wait_for(Option::is_some).await;
            let devices = devices.ok().and_then(|devices| devices.clone());
            self.connect(&devices.unwrap_or_default()).await;
            sleep(CONNECT_INTERVAL).await;
        }
    }

    async fn connect(&mut self, listed: &[ListedDevice]) {
        let adb = &self.shared.setup.adb;
        let emulators = adb.emulators().await;
        self.shared.emulators().names = emulators
            .iter()
            .filter_map(|emulator| Some((emulator.address.clone(), emulator.name.clone()?)))
            .collect();
        let mut addresses: BTreeSet<String> = match &self.shared.target {
            Target::Automatic => emulators
                .into_iter()
                .map(|emulator| emulator.address)
                .collect(),
            Target::Pinned(serial) => Some(canonical_address(serial))
                .filter(|address| address.contains(':'))
                .into_iter()
                .collect(),
        };

        let now = Instant::now();
        self.paused.retain(|_, until| now < *until);
        addresses.retain(|address| {
            let mut same = listed
                .iter()
                .filter(|device| canonical_address(&device.serial) == *address);
            !self.paused.contains_key(address)
                && same.all(|device| device.state == ListedState::Offline)
        });
        let is_listed = |address: &String| listed.iter().any(|device| device.serial == *address);
        self.shared
            .emulators()
            .failed
            .retain(|address, _| !is_listed(address));

        // `adb` does not connect an address again that it still lists. Drop the old entry, but
        // only if it did not recover on its own since the last round.
        let offline: BTreeSet<String> = addresses
            .iter()
            .filter(|address| is_listed(address))
            .cloned()
            .collect();
        for address in offline.intersection(&self.offline) {
            if let Err(error) = adb.disconnect(address).await {
                tracing::debug!(address, %error, "an offline device could not be removed");
            }
        }
        addresses.retain(|address| !offline.contains(address) || self.offline.contains(address));
        self.offline = offline;

        let mut is_any_new = false;
        for (address, result) in adb.connect_all(addresses).await {
            let failed = &mut self.shared.emulators().failed;
            match result {
                Ok(is_new) => {
                    is_any_new |= is_new;
                    failed.remove(&address);
                }
                Err(error @ (AdbError::Failed { .. } | AdbError::Timeout { .. })) => {
                    failed.insert(address.clone(), self.shared.reason(&error));
                    // The user waits for the pinned device, so keep trying that one.
                    if self.shared.target == Target::Automatic {
                        self.paused.insert(address, now + FAILED_PAUSE);
                    }
                }
                // Says something about `adb`, not about the address.
                Err(error) => tracing::debug!(address, %error, "could not connect"),
            }
        }
        if is_any_new {
            self.shared.list_now.notify_one();
        }
    }
}
