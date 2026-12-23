//! Telling devices apart, however `adb` happens to list them.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use adjkit_core::{SourceIdentity, SourceKind, write_private_bytes_atomic};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinSet;

use crate::adb::{Adb, AdbError};
use crate::emulator::fixed_instance;

/// One device that hangs must not hold up the others.
const IDENTIFY_TIMEOUT: Duration = Duration::from_secs(3);

/// Printed between the answers of a script that asks for several values.
const SEPARATOR: &str = "@";

/// Devices that are remembered, and addresses that are remembered for each.
const MAX_DEVICES: usize = 64;
const MAX_ADDRESSES: usize = 8;

/// An Android device or emulator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Device {
    /// Stays the same when the device restarts, changes its port, or is listed under another
    /// serial. Does not reveal anything about the device.
    pub id: String,
    /// What `adb` calls the device at the moment.
    pub serial: String,
    /// Name for the user: that of the emulator, else the model, else the serial.
    pub name: String,
}

impl Device {
    /// Describes a proxy listener that only serves this device.
    #[must_use]
    pub fn source(&self, listener_id: impl Into<String>) -> SourceIdentity {
        SourceIdentity {
            source_kind: SourceKind::AndroidListener,
            listener_id: listener_id.into(),
            plugin_id: None,
            device_id: Some(self.id.clone()),
            account_key: None,
            fencing_generation: None,
            sequence: 0,
        }
    }
}

/// What a device says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    /// Random value that the device chooses at every start; empty if it is not readable.
    pub(crate) boot_id: String,
    /// Number that Android chooses when it is set up. Copies of an emulator share it.
    android_id: String,
    /// Name of a virtual device of the Android SDK, else empty.
    virtual_device: String,
    model: String,
}

/// Result of asking a device who it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    Ready(Identity),
    /// Android is not far enough yet to know its own identity.
    Starting,
}

/// Asks a device who it is, without changing anything on it.
pub(crate) async fn identify(
    adb: &Adb,
    serial: &str,
    timeout: Duration,
) -> Result<Answer, AdbError> {
    let script = joined([
        "cat /proc/sys/kernel/random/boot_id 2>/dev/null || true",
        // Fails while Android is starting.
        "settings get secure android_id 2>/dev/null || true",
        "getprop sys.boot_completed",
        "getprop ro.boot.qemu.avd_name",
        "getprop ro.kernel.qemu.avd_name",
        "getprop ro.product.model",
    ]);
    let output = adb.shell(serial, &script, timeout).await?;
    let mut answers = answers(&output.stdout);
    let mut next = || answers.next().unwrap_or_default();
    let boot_id = next();
    let android_id = next();
    let is_started = next() == "1";
    // Older system images only have the second of these names.
    let virtual_device = [next(), next()].into_iter().find(|name| !name.is_empty());
    let model = next();

    // A missing number is only final once Android is up.
    let has_number = !android_id.is_empty() && android_id.bytes().all(|b| b.is_ascii_hexdigit());
    if !has_number && !is_started {
        return Ok(Answer::Starting);
    }
    Ok(Answer::Ready(Identity {
        boot_id,
        android_id: if has_number {
            android_id
        } else {
            String::new()
        },
        virtual_device: virtual_device.unwrap_or_default(),
        model,
    }))
}

/// Asks several devices at the same time, so that one that hangs does not delay the others.
pub(crate) async fn identify_all(
    adb: &Adb,
    serials: impl IntoIterator<Item = String>,
) -> Vec<(String, Result<Answer, AdbError>)> {
    let ask = |serial: String| {
        let adb = adb.clone();
        async move {
            let answer = identify(&adb, &serial, IDENTIFY_TIMEOUT).await;
            (serial, answer)
        }
    };
    let tasks: JoinSet<_> = serials.into_iter().map(ask).collect();
    tasks.join_all().await
}

/// Puts serials together that lead to the same device. The result does not depend on the order.
pub(crate) fn group_by_device(
    devices: impl IntoIterator<Item = (String, Identity)>,
) -> Vec<(Identity, Vec<String>)> {
    let mut devices: Vec<(String, Identity)> = devices.into_iter().collect();
    devices.sort_by_cached_key(|(serial, _)| (canonical_address(serial), serial.clone()));
    let mut groups: Vec<(Identity, Vec<String>)> = Vec::new();
    for (serial, identity) in devices {
        let address = canonical_address(&serial);
        let group = groups.iter_mut().find(|(known, serials)| {
            known.is_same_device(&identity)
                || serials
                    .iter()
                    .any(|serial| canonical_address(serial) == address)
        });
        match group {
            Some((_, serials)) => serials.push(serial),
            None => groups.push((identity, vec![serial])),
        }
    }
    groups
}

/// Joins commands so that [`answers`] can tell their outputs apart. The first one that fails ends
/// the script, so that a failure is not mistaken for an empty answer.
pub(crate) fn joined<'a>(commands: impl IntoIterator<Item = &'a str>) -> String {
    commands
        .into_iter()
        .map(|command| format!("{command} && echo {SEPARATOR}"))
        .collect::<Vec<_>>()
        .join(" && ")
}

/// Returns the last line that each command printed.
///
/// Some devices print linker warnings before the value.
pub(crate) fn answers(stdout: &str) -> impl Iterator<Item = String> {
    let mut lines = stdout.lines().map(str::trim);
    std::iter::from_fn(move || {
        let mut last = "";
        for line in lines.by_ref() {
            if line == SEPARATOR {
                return Some(last.to_owned());
            }
            if !line.is_empty() {
                last = line;
            }
        }
        None
    })
}

impl Identity {
    /// Returns true if both answers came from the same running device.
    pub(crate) fn is_same_device(&self, other: &Self) -> bool {
        // Containers share the boot value of their host, and copies share the other values.
        !self.boot_id.is_empty()
            && self.boot_id == other.boot_id
            && self.android_id == other.android_id
            && self.virtual_device == other.virtual_device
    }

    pub(crate) fn model(&self) -> Option<&str> {
        Some(self.model.as_str()).filter(|model| !model.is_empty())
    }

    /// Returns the part of the identity that survives a restart, without revealing it, or `None`
    /// if the device does not know who it is. Copies of an emulator give the same value.
    pub(crate) fn fingerprint(&self) -> Option<String> {
        let parts = [self.android_id.as_str(), self.virtual_device.as_str()];
        parts
            .iter()
            .any(|part| !part.is_empty())
            .then(|| hash(parts))
    }
}

/// `adb` lists an emulator that it found on its own as `emulator-<console port>`, and the same
/// emulator as `127.0.0.1:<console port + 1>` if someone connected it.
pub(crate) fn canonical_address(serial: &str) -> String {
    if let Some(port) = serial.strip_prefix("emulator-")
        && let Some(port) = port
            .parse::<u16>()
            .ok()
            .and_then(|port| port.checked_add(1))
    {
        return format!("127.0.0.1:{port}");
    }
    match serial.strip_prefix("localhost:") {
        Some(port) => format!("127.0.0.1:{port}"),
        None => serial.to_owned(),
    }
}

/// Gives every device an id and remembers it.
///
/// The values a device knows about itself are not enough: copies of an emulator share them, and
/// ports may change at every start. So the registry also remembers where a device was seen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Registry {
    /// Most recently seen first.
    #[serde(default)]
    devices: Vec<KnownDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct KnownDevice {
    id: String,
    key: String,
    /// Most recent first.
    addresses: Vec<String>,
}

impl Registry {
    /// Reads the registry; a missing or damaged file gives an empty one.
    pub(crate) fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, path: &Path) -> io::Result<()> {
        write_private_bytes_atomic(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Returns the id of a device that is listed under `serials`.
    ///
    /// `taken` holds the ids of other devices that are running at the same time.
    pub(crate) fn id(
        &mut self,
        identity: &Identity,
        serials: &[String],
        taken: &BTreeSet<String>,
    ) -> String {
        let addresses: Vec<String> = serials
            .iter()
            .map(|serial| canonical_address(serial))
            .collect();
        let address = addresses.first().map_or("", String::as_str);
        let key = identity.fingerprint().unwrap_or_else(|| hash([address]));
        let device = match self.find(&key, &addresses, taken) {
            Some(position) => self.devices.remove(position),
            None => KnownDevice {
                id: self.new_id(&key, &addresses),
                key,
                addresses: Vec::new(),
            },
        };
        let id = device.id.clone();
        self.remember(device, addresses);
        id
    }

    /// Notes that a device with a known id is now listed under `serials`.
    pub(crate) fn moved(&mut self, id: &str, serials: &[String]) {
        if let Some(position) = self.devices.iter().position(|device| device.id == id) {
            let device = self.devices.remove(position);
            let addresses = serials
                .iter()
                .map(|serial| canonical_address(serial))
                .collect();
            self.remember(device, addresses);
        }
    }

    fn remember(&mut self, mut device: KnownDevice, addresses: Vec<String>) {
        for other in self
            .devices
            .iter_mut()
            .filter(|other| other.key == device.key)
        {
            other.addresses.retain(|known| !addresses.contains(known));
        }
        device.addresses.retain(|known| !addresses.contains(known));
        device.addresses.splice(0..0, addresses);
        device.addresses.truncate(MAX_ADDRESSES);
        self.devices.insert(0, device);
        self.devices.truncate(MAX_DEVICES);
    }

    fn find(&self, key: &str, addresses: &[String], taken: &BTreeSet<String>) -> Option<usize> {
        let free: Vec<(usize, &KnownDevice)> = self
            .devices
            .iter()
            .enumerate()
            .filter(|(_, device)| device.key == key && !taken.contains(&device.id))
            .collect();
        let instance = instance(addresses);
        let was_here = |device: &KnownDevice| {
            let mut known = device.addresses.iter();
            known.any(|known| addresses.contains(known))
        };
        let is_same_instance = |device: &KnownDevice| {
            instance.is_some() && self::instance(&device.addresses) == instance
        };
        let known = free
            .iter()
            .find(|(_, device)| was_here(device))
            .or_else(|| free.iter().find(|(_, device)| is_same_instance(device)));
        if let Some((position, _)) = known {
            return Some(*position);
        }
        // The device may have moved to another port, unless both ports are bound to an instance.
        // With several candidates it is not clear which one moved, and a wrong id is worse than
        // a new one.
        let mut movable = free.iter().filter(|(_, device)| {
            instance.is_none() || self::instance(&device.addresses).is_none()
        });
        match (movable.next(), movable.next()) {
            (Some((position, _)), None) => Some(*position),
            _ => None,
        }
    }

    fn new_id(&self, key: &str, addresses: &[String]) -> String {
        let is_free = |id: &String| self.devices.iter().all(|device| device.id != *id);
        let first = format!("android-{}", &key[..12]);
        if is_free(&first) {
            return first;
        }
        let address = addresses.first().map_or("", String::as_str);
        (0..=self.devices.len())
            .map(|attempt| {
                let hash = hash([key, address, attempt.to_string().as_str()]);
                format!("android-{}", &hash[..12])
            })
            .find(is_free)
            .unwrap_or(first)
    }
}

/// Returns the emulator instance that one of the addresses is bound to.
fn instance(addresses: &[String]) -> Option<u16> {
    addresses.iter().find_map(|address| fixed_instance(address))
}

fn hash<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(boot_id: &str, android_id: &str) -> Identity {
        Identity {
            boot_id: boot_id.to_owned(),
            android_id: android_id.to_owned(),
            virtual_device: String::new(),
            model: String::new(),
        }
    }

    fn list(serials: &[&str]) -> Vec<String> {
        serials.iter().map(|serial| (*serial).to_owned()).collect()
    }

    fn id_at(registry: &mut Registry, serials: &[&str], taken: &[&String]) -> String {
        let taken = taken.iter().map(|id| (*id).clone()).collect();
        registry.id(
            &identity("boot", "0123456789abcdef"),
            &list(serials),
            &taken,
        )
    }

    #[test]
    fn id_survives_a_new_port_and_does_not_reveal_the_device_number() {
        let mut registry = Registry::default();
        let first = id_at(&mut registry, &["127.0.0.1:5555"], &[]);
        assert_eq!(id_at(&mut registry, &["127.0.0.1:5565"], &[]), first);
        assert_eq!(id_at(&mut registry, &["emulator-5564"], &[]), first);
        assert!(first.starts_with("android-"));
        assert!(!first.contains("0123456789ab"));
    }

    #[test]
    fn copies_get_their_own_ids_and_keep_them() {
        let mut registry = Registry::default();
        let original = id_at(&mut registry, &["127.0.0.1:5555"], &[]);
        let copy = id_at(&mut registry, &["127.0.0.1:5557"], &[&original]);
        assert_ne!(original, copy);

        // The next day only the copy runs, and then the original joins it.
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("devices.json");
        registry.save(&path).expect("save");
        let mut registry = Registry::load(&path);
        assert_eq!(id_at(&mut registry, &["127.0.0.1:5557"], &[]), copy);
        assert_eq!(
            id_at(&mut registry, &["127.0.0.1:5555"], &[&copy]),
            original
        );
    }

    #[test]
    fn unclear_moves_give_a_new_id_instead_of_a_wrong_one() {
        let mut registry = Registry::default();
        let first = id_at(&mut registry, &["127.0.0.1:5555"], &[]);
        let second = id_at(&mut registry, &["127.0.0.1:5557"], &[&first]);

        let unknown = id_at(&mut registry, &["127.0.0.1:5600"], &[]);
        assert!(unknown != first && unknown != second);
        // With the second one running, only the first can have moved.
        let mut registry = Registry::default();
        let first = id_at(&mut registry, &["127.0.0.1:5555"], &[]);
        let second = id_at(&mut registry, &["127.0.0.1:5557"], &[&first]);
        assert_eq!(id_at(&mut registry, &["127.0.0.1:5600"], &[&second]), first);
    }

    #[test]
    fn instance_ports_never_move() {
        let mut registry = Registry::default();
        let first = id_at(&mut registry, &["127.0.0.1:16384"], &[]);
        let second = id_at(&mut registry, &["127.0.0.1:16416"], &[]);
        assert_ne!(first, second);
        // Both serials of the first instance lead to the same id.
        assert_eq!(id_at(&mut registry, &["127.0.0.1:7555"], &[]), first);
    }

    #[test]
    fn devices_without_a_number_are_told_apart_by_their_address() {
        let mut registry = Registry::default();
        let none = BTreeSet::new();
        let first = registry.id(&identity("a", ""), &list(&["usb-1"]), &none);
        let second = registry.id(&identity("b", ""), &list(&["usb-2"]), &none);
        assert_ne!(first, second);
        assert_eq!(
            registry.id(&identity("c", ""), &list(&["usb-1"]), &none),
            first
        );
    }

    #[test]
    fn registry_does_not_grow_without_limit() {
        let mut registry = Registry::default();
        for number in 0..MAX_DEVICES + 10 {
            let device = identity("boot", &format!("{number:x}"));
            registry.id(&device, &list(&["usb-1"]), &BTreeSet::new());
        }
        assert_eq!(registry.devices.len(), MAX_DEVICES);
        for port in 0..20 {
            id_at(&mut registry, &[&format!("127.0.0.1:{}", 6000 + port)], &[]);
        }
        assert!(
            registry
                .devices
                .iter()
                .all(|device| device.addresses.len() <= MAX_ADDRESSES)
        );
    }

    #[test]
    fn damaged_registry_starts_empty() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("devices.json");
        fs::write(&path, b"{not json").expect("write");
        assert_eq!(Registry::load(&path), Registry::default());
    }

    #[test]
    fn same_device_needs_the_same_start_and_the_same_number() {
        let device = identity("boot-1", "0a");
        assert!(device.is_same_device(&identity("boot-1", "0a")));
        assert!(!device.is_same_device(&identity("boot-2", "0a")));
        assert!(!device.is_same_device(&identity("boot-1", "0b")));
        assert!(!identity("", "0a").is_same_device(&identity("", "0a")));
    }

    #[test]
    fn both_names_of_a_local_emulator_have_one_address() {
        assert_eq!(canonical_address("emulator-5554"), "127.0.0.1:5555");
        assert_eq!(canonical_address("localhost:5555"), "127.0.0.1:5555");
        for other in [
            "127.0.0.1:5555",
            "emulator-65535",
            "emulator-x",
            "0123456789",
        ] {
            assert_eq!(canonical_address(other), other);
        }
    }

    #[test]
    fn answers_skip_noise_before_the_value() {
        let stdout = "WARNING: linker\r\nabc\r\n@\r\n@\r\nmodel x\r\n@\r\nrest";
        assert_eq!(answers(stdout).collect::<Vec<_>>(), ["abc", "", "model x"]);
    }
}
