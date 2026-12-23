//! Known emulators: where they listen for `adb` and what their users call them.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// `MuMu` Player 12 gives every instance its own port, this far apart.
const MUMU_FIRST_PORT: u16 = 16384;
const MUMU_PORT_STEP: u16 = 32;
/// Older versions use this port for their first instance, and newer ones often still do.
const MUMU_LEGACY_PORT: u16 = 7555;
/// Instances tried without knowing the install folder; its configuration names the others.
const MUMU_INSTANCES: u32 = 16;

/// Ports that `adb` itself scans when its server starts.
///
/// `LDPlayer` and `BlueStacks` use them too, but do not tell a running server about themselves.
const STANDARD_PORTS: std::ops::RangeInclusive<u16> = 5555..=5585;

/// An emulator on this computer that may be waiting for `adb connect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emulator {
    /// Address for `adb connect`, such as `127.0.0.1:16384`.
    pub address: String,
    /// What the user calls this emulator, if known.
    pub name: Option<String>,
}

/// Lists every address worth trying. `dirs` holds possible install folders.
pub(crate) fn candidates(dirs: &[PathBuf]) -> Vec<Emulator> {
    let mut found: BTreeMap<u16, Option<String>> = STANDARD_PORTS
        .step_by(2)
        .chain([MUMU_LEGACY_PORT])
        .map(|port| (port, None))
        .collect();
    let scanned = (0..MUMU_INSTANCES).map(|index| (index, None));
    let configured = mumu_instances(dirs);
    for (index, name) in scanned.chain(configured) {
        if let Some(port) = mumu_port(index) {
            found.insert(port, name.or_else(|| Some(format!("MuMu {index}"))));
        }
    }
    found
        .into_iter()
        .map(|(port, name)| Emulator {
            address: format!("127.0.0.1:{port}"),
            name,
        })
        .collect()
}

/// Returns true if one of the folders contains configured emulator instances.
pub(crate) fn has_instances(dirs: &[PathBuf]) -> bool {
    !mumu_instances(dirs).is_empty()
}

/// Returns the instance number that belongs to the port of an address, if ports of this emulator
/// are bound to the instance.
pub(crate) fn fixed_instance(address: &str) -> Option<u16> {
    let port: u16 = address.strip_prefix("127.0.0.1:")?.parse().ok()?;
    if port == MUMU_LEGACY_PORT {
        return Some(0);
    }
    let offset = port.checked_sub(MUMU_FIRST_PORT)?;
    let index = offset / MUMU_PORT_STEP;
    (offset % MUMU_PORT_STEP == 0 && u32::from(index) < 256).then_some(index)
}

fn mumu_port(index: u32) -> Option<u16> {
    u16::try_from(index)
        .ok()?
        .checked_mul(MUMU_PORT_STEP)?
        .checked_add(MUMU_FIRST_PORT)
}

/// Reads the instances and their names from `<dir>/vms/MuMuPlayer*-<index>`.
fn mumu_instances(dirs: &[PathBuf]) -> BTreeMap<u32, Option<String>> {
    let mut instances = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir.join("vms")) else {
            continue;
        };
        for entry in entries.flatten() {
            let index = entry.file_name().to_str().and_then(mumu_index);
            if let Some(index) = index.filter(|_| entry.path().is_dir()) {
                let config = entry.path().join("configs").join("extra_config.json");
                instances.entry(index).or_insert_with(|| mumu_name(&config));
            }
        }
    }
    instances
}

fn mumu_index(folder: &str) -> Option<u32> {
    let (_, index) = folder.strip_prefix("MuMuPlayer")?.rsplit_once('-')?;
    index.parse().ok()
}

/// The name is only shown to the user, so a missing or damaged file does no harm.
fn mumu_name(config: &Path) -> Option<String> {
    let config: Value = serde_json::from_slice(&fs::read(config).ok()?).ok()?;
    let name = config.get("playerName")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(root: &Path, folder: &str, config: &str) {
        let configs = root.join("vms").join(folder).join("configs");
        fs::create_dir_all(&configs).expect("create configs");
        fs::write(configs.join("extra_config.json"), config).expect("write config");
    }

    fn name_of<'a>(emulators: &'a [Emulator], address: &str) -> Option<&'a str> {
        emulators
            .iter()
            .find(|emulator| emulator.address == address)
            .unwrap_or_else(|| panic!("{address} is missing"))
            .name
            .as_deref()
    }

    #[test]
    fn configured_names_are_used_and_damaged_configs_are_tolerated() {
        let root = tempfile::tempdir().expect("tempdir");
        instance(
            root.path(),
            "MuMuPlayer-12.0-0",
            r#"{"playerName":" First "}"#,
        );
        instance(root.path(), "MuMuPlayerGlobal-12.0-2", "{not json");
        instance(
            root.path(),
            "MuMuPlayerGlobal-12.0-40",
            r#"{"playerName":"Far"}"#,
        );
        instance(
            root.path(),
            "MuMuPlayerGlobal-12.0-base",
            r#"{"playerName":"Base"}"#,
        );
        instance(root.path(), "other", r#"{"playerName":"Other"}"#);
        fs::write(root.path().join("vms").join("MuMuPlayer-12.0-3"), b"").expect("write file");

        let dirs = [root.path().join("missing"), root.path().to_path_buf()];
        let found = candidates(&dirs);
        assert_eq!(name_of(&found, "127.0.0.1:16384"), Some("First"));
        assert_eq!(name_of(&found, "127.0.0.1:16448"), Some("MuMu 2"));
        // Instances beyond the scanned range are found through their configuration.
        assert_eq!(name_of(&found, "127.0.0.1:17664"), Some("Far"));
        assert_eq!(mumu_instances(&dirs).len(), 3);
    }

    #[test]
    fn common_ports_are_tried_without_an_install_folder() {
        let found = candidates(&[]);
        for address in ["127.0.0.1:5555", "127.0.0.1:5585", "127.0.0.1:7555"] {
            assert_eq!(name_of(&found, address), None);
        }
        assert_eq!(name_of(&found, "127.0.0.1:16384"), Some("MuMu 0"));
        // Even ports of the standard range belong to the emulator console, not to `adb`.
        assert!(
            found
                .iter()
                .all(|emulator| emulator.address != "127.0.0.1:5556")
        );
        assert!(!has_instances(&[]));
    }

    #[test]
    fn port_arithmetic_does_not_overflow() {
        assert_eq!(mumu_port(1), Some(16416));
        assert_eq!(mumu_port(2000), None);
        assert_eq!(mumu_port(u32::MAX), None);
        assert_eq!(mumu_index("MuMuPlayer-12.0-99999999999"), None);
    }

    #[test]
    fn only_ports_bound_to_an_instance_name_one() {
        assert_eq!(fixed_instance("127.0.0.1:16384"), Some(0));
        assert_eq!(fixed_instance("127.0.0.1:7555"), Some(0));
        assert_eq!(fixed_instance("127.0.0.1:16448"), Some(2));
        for other in [
            "127.0.0.1:16385",
            "127.0.0.1:5555",
            "127.0.0.1:62001",
            "emulator-5554",
        ] {
            assert_eq!(fixed_instance(other), None, "{other}");
        }
    }
}
