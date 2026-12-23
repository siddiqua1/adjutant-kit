//! The state of one simulated device.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

use tokio::time::Instant;

use super::shell::{self, Step};
use super::{failed, printed};
use crate::adb::{AS_ROOT_ELSE, AS_ROOT_END, AS_ROOT_IF, AdbOutput, EXIT_MARKER, quote};
use crate::emulator::Emulator;

const STORE: &str = "/system/etc/security/cacerts/";
/// How long Android takes to notice a new `http_proxy`.
const REACTION_TIME: Duration = Duration::from_millis(50);

/// How a simulated device gives root access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeRoot {
    /// Not at all, like a normal phone.
    None,
    /// Through the `su` program.
    Su,
    /// Through `adb root`, which restarts the connection.
    AdbRoot,
}

/// Describes a device for [`FakeAdb`](super::FakeAdb).
#[derive(Debug, Clone)]
pub struct FakeDevice {
    serials: Vec<String>,
    name: Option<String>,
    android_id: String,
    model: String,
    sdk: u32,
    root: FakeRoot,
    is_store_read_only: bool,
    certificates: BTreeMap<String, String>,
    has_curl: bool,
    settings: BTreeMap<String, String>,
    apps: Vec<String>,
}

impl FakeDevice {
    /// Creates a device with Android 12 and `adb root`, listed under the given serial.
    #[must_use]
    pub fn new(serial: impl Into<String>) -> Self {
        let serial = serial.into();
        Self {
            // Any value will do, as long as it differs between devices.
            android_id: serial
                .bytes()
                .fold(1_u64, |id, byte| {
                    id.wrapping_mul(31).wrapping_add(byte.into())
                })
                .to_string(),
            serials: vec![serial],
            name: None,
            model: "Sample Phone".to_owned(),
            sdk: 32,
            root: FakeRoot::AdbRoot,
            is_store_read_only: false,
            certificates: BTreeMap::from([("00000000.0".to_owned(), "built in".to_owned())]),
            has_curl: true,
            settings: BTreeMap::new(),
            apps: Vec::new(),
        }
    }

    /// Lists the same device under one more serial.
    #[must_use]
    pub fn with_alias(mut self, serial: impl Into<String>) -> Self {
        self.serials.push(serial.into());
        self
    }

    /// Sets the name that the emulator shows for this device.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the number that Android gave the device. Copies of an emulator share it.
    #[must_use]
    pub fn with_android_id(mut self, android_id: impl Into<String>) -> Self {
        self.android_id = android_id.into();
        self
    }

    /// Sets the Android version as its API level.
    #[must_use]
    pub fn with_sdk(mut self, sdk: u32) -> Self {
        self.sdk = sdk;
        self
    }

    /// Sets how the device gives root access.
    #[must_use]
    pub fn with_root(mut self, root: FakeRoot) -> Self {
        self.root = root;
        self
    }

    /// Makes the certificate store read-only even for root.
    #[must_use]
    pub fn with_read_only_store(mut self) -> Self {
        self.is_store_read_only = true;
        self
    }

    /// Adds a file to the certificate store.
    #[must_use]
    pub fn with_certificate(mut self, file: impl Into<String>, pem: impl Into<String>) -> Self {
        self.certificates.insert(file.into(), pem.into());
        self
    }

    /// Removes the `curl` program from the device.
    #[must_use]
    pub fn without_curl(mut self) -> Self {
        self.has_curl = false;
        self
    }

    /// Sets a global setting before the device is seen for the first time.
    #[must_use]
    pub fn with_setting(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.settings.insert(key.into(), value.into());
        self
    }

    /// Lets an app run from the beginning.
    #[must_use]
    pub fn with_app(mut self, package: impl Into<String>) -> Self {
        self.apps.push(package.into());
        self
    }
}

/// One entry in the device list. Forwarded ports belong to it and disappear with it.
#[derive(Debug)]
struct Connection {
    serial: String,
    state: String,
    transport: u64,
    forwarded: BTreeSet<u16>,
}

#[derive(Debug)]
pub(super) struct SimulatedDevice {
    spec: FakeDevice,
    /// Differs between all devices, also between copies.
    boot_id: String,
    connections: Vec<Connection>,
    is_running: bool,
    starts: u64,
    settings: BTreeMap<String, String>,
    /// What Android really uses.
    proxy: Option<String>,
    /// When `http_proxy` got a new value, until Android has noticed it.
    proxy_changed: Option<Instant>,
    files: BTreeMap<String, String>,
    /// Files below a mounted copy of the certificate store.
    covered: Option<BTreeMap<String, String>>,
    is_store_writable: bool,
    is_adbd_root: bool,
    apps: BTreeMap<String, u32>,
    last_pid: u32,
}

/// Everything on a device that attaching may change.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    proxy: Option<String>,
    settings: BTreeMap<String, String>,
    forwarded_ports: Vec<u16>,
    files: BTreeMap<String, String>,
    covered: Option<BTreeMap<String, String>>,
}

impl SimulatedDevice {
    pub(super) fn new(spec: FakeDevice, number: usize) -> Self {
        let mut device = Self {
            boot_id: format!("boot-{number}"),
            connections: Vec::new(),
            is_running: true,
            starts: 1,
            settings: spec.settings.clone(),
            proxy: None,
            proxy_changed: None,
            files: spec
                .certificates
                .iter()
                .map(|(file, pem)| (format!("{STORE}{file}"), pem.clone()))
                .collect(),
            covered: None,
            is_store_writable: false,
            is_adbd_root: false,
            apps: BTreeMap::new(),
            last_pid: 1000,
            spec,
        };
        device.load_proxy();
        // Someone may have written these after Android noticed the proxy.
        device.settings.extend(device.spec.settings.clone());
        for app in device.spec.apps.clone() {
            device.start_app(&app);
        }
        device
    }

    pub(super) fn serials(&self) -> Vec<String> {
        self.spec.serials.clone()
    }

    pub(super) fn has_serial(&self, serial: &str) -> bool {
        self.spec.serials.iter().any(|known| known == serial)
    }

    pub(super) fn is_listed(&self, serial: &str) -> bool {
        self.connections.iter().any(|known| known.serial == serial)
    }

    pub(super) fn connect(&mut self, serial: &str, transport: u64) {
        self.connections.push(Connection {
            serial: serial.to_owned(),
            state: "device".to_owned(),
            transport,
            forwarded: BTreeSet::new(),
        });
    }

    pub(super) fn disconnect(&mut self, serial: &str) {
        self.connections.retain(|known| known.serial != serial);
    }

    /// Drops all connections. Those that need no `adb connect` come back at once.
    pub(super) fn reconnect(&mut self, transport: u64) {
        self.connections.retain(|known| !known.serial.contains(':'));
        for connection in &mut self.connections {
            connection.transport = transport;
            connection.forwarded.clear();
        }
    }

    pub(super) fn is_running(&self) -> bool {
        self.is_running
    }

    pub(super) fn stop(&mut self) {
        self.is_running = false;
        self.connections.clear();
    }

    pub(super) fn change_serial(&mut self, serial: &str, new_serial: &str) {
        for known in &mut self.spec.serials {
            if known == serial {
                new_serial.clone_into(known);
            }
        }
    }

    pub(super) fn rename(&mut self, name: &str) {
        self.spec.name = Some(name.to_owned());
    }

    pub(super) fn restart(&mut self, transport: u64) {
        self.stop();
        self.is_running = true;
        self.starts += 1;
        for serial in self.serials() {
            if !serial.contains(':') {
                self.connect(&serial, transport);
            }
        }
        if let Some(covered) = self.covered.take() {
            self.uncover(covered);
        }
        self.is_store_writable = false;
        self.is_adbd_root = false;
        self.apps.clear();
        self.proxy = None;
        self.load_proxy();
    }

    pub(super) fn set_state(&mut self, serial: &str, state: &str) {
        for connection in &mut self.connections {
            if connection.serial == serial {
                state.clone_into(&mut connection.state);
            }
        }
    }

    pub(super) fn listing(&self) -> String {
        let line = |known: &Connection| {
            format!(
                "{:<22} {} product:sample model:{} device:sample transport_id:{}\n",
                known.serial,
                known.state,
                self.spec.model.replace(' ', "_"),
                known.transport
            )
        };
        self.connections.iter().map(line).collect()
    }

    pub(super) fn emulators(&self) -> Vec<Emulator> {
        let is_network = |serial: &&String| serial.contains(':');
        let emulator = |serial: &String| Emulator {
            address: serial.clone(),
            name: self.spec.name.clone(),
        };
        self.spec
            .serials
            .iter()
            .filter(is_network)
            .map(emulator)
            .collect()
    }

    pub(super) fn start_app(&mut self, package: &str) {
        self.last_pid += 1;
        self.apps.insert(package.to_owned(), self.last_pid);
    }

    pub(super) fn stop_app(&mut self, package: &str) {
        self.apps.remove(package);
    }

    pub(super) fn proxy(&self) -> Option<&str> {
        self.proxy.as_deref()
    }

    pub(super) fn setting(&self, key: &str) -> Option<&str> {
        self.settings.get(key).map(String::as_str)
    }

    pub(super) fn put_setting(&mut self, key: &str, value: &str) {
        let old = self.settings.insert(key.to_owned(), value.to_owned());
        // Nobody is told about a value that is written again.
        if key == "http_proxy" && old.as_deref() != Some(value) {
            self.proxy_changed = Some(Instant::now());
        }
    }

    /// Lets Android notice a new `http_proxy`, as if some time had passed.
    pub(super) fn settle(&mut self) {
        if self.proxy_changed.take().is_some() {
            self.notice_proxy();
        }
    }

    /// Takes `http_proxy` apart and overwrites all related settings, unless it is gone by now.
    fn notice_proxy(&mut self) -> bool {
        let value = self.settings.get("http_proxy").cloned();
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            return false;
        };
        let (host, port) = value.split_once(':').unwrap_or((&value, "8080"));
        self.proxy = (!host.is_empty()).then(|| format!("{host}:{port}"));
        let port = if host.is_empty() { "0" } else { port };
        for (key, value) in [
            ("global_http_proxy_host", host),
            ("global_http_proxy_port", port),
            ("global_http_proxy_exclusion_list", ""),
            ("global_proxy_pac_url", ""),
        ] {
            self.settings.insert(key.to_owned(), value.to_owned());
        }
        true
    }

    /// Reads the proxy like Android does when it starts.
    fn load_proxy(&mut self) {
        self.proxy_changed = None;
        if !self.notice_proxy() {
            let setting = |key| self.setting(key).filter(|value| !value.is_empty());
            let host = setting("global_http_proxy_host");
            let port = setting("global_http_proxy_port");
            self.proxy = host.zip(port).map(|(host, port)| format!("{host}:{port}"));
        }
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> Snapshot {
        let mut settings = self.settings.clone();
        // Android treats empty settings like missing ones.
        settings.retain(|_, value| !value.is_empty());
        Snapshot {
            proxy: self.proxy.clone(),
            settings,
            forwarded_ports: self.forwarded_ports(),
            files: self.files.clone(),
            covered: self.covered.clone(),
        }
    }

    pub(super) fn forwarded_ports(&self) -> Vec<u16> {
        let ports: BTreeSet<u16> = self
            .connections
            .iter()
            .flat_map(|known| known.forwarded.iter().copied())
            .collect();
        ports.into_iter().collect()
    }

    pub(super) fn certificates(&self) -> Vec<String> {
        self.files
            .keys()
            .filter_map(|path| path.strip_prefix(STORE).map(str::to_owned))
            .collect()
    }

    pub(super) fn run(&mut self, serial: &str, args: &[&str], transport: u64) -> AdbOutput {
        let changed = self.proxy_changed;
        if changed.is_some_and(|changed| changed.elapsed() >= REACTION_TIME) {
            self.settle();
        }
        let Some(position) = self
            .connections
            .iter()
            .position(|known| known.serial == serial)
        else {
            return failed(&format!("error: device '{serial}' not found"));
        };
        match self.connections[position].state.as_str() {
            "device" => {}
            state => return failed(&format!("error: device {state}")),
        }
        let port = |end: &str| {
            end.strip_prefix("tcp:")
                .and_then(|port| port.parse::<u16>().ok())
        };
        match args {
            ["shell", script] => self.shell(script),
            ["root"] => self.adb_root(transport),
            ["push", from, to] => match std::fs::read_to_string(from) {
                Ok(content) => {
                    self.files.insert((*to).to_owned(), content);
                    printed("1 file pushed")
                }
                Err(error) => failed(&format!("adb: error: cannot stat '{from}': {error}")),
            },
            ["reverse", "--list"] => {
                let ports = self.connections[position].forwarded.iter();
                printed(&ports.fold(String::new(), |text, port| {
                    text + &format!("host-1 tcp:{port} tcp:{port}\n")
                }))
            }
            ["reverse", "--remove", end] => {
                let forwarded = &mut self.connections[position].forwarded;
                match port(end).filter(|port| forwarded.remove(port)) {
                    Some(_) => printed(""),
                    None => failed(&format!("adb: error: listener '{end}' not found")),
                }
            }
            ["reverse", from, to] if from == to => match port(from) {
                Some(port) => {
                    self.connections[position].forwarded.insert(port);
                    printed(&port.to_string())
                }
                None => failed("adb: error: bad port"),
            },
            _ => failed(&format!("adb: unknown command {}", args.join(" "))),
        }
    }

    fn adb_root(&mut self, transport: u64) -> AdbOutput {
        if self.is_adbd_root {
            return printed("adbd is already running as root");
        }
        if self.spec.root != FakeRoot::AdbRoot {
            return printed("adbd cannot run as root in production builds");
        }
        self.is_adbd_root = true;
        self.reconnect(transport);
        printed("restarting adbd as root")
    }

    /// Runs what [`Adb::shell`](crate::Adb::shell) sends; other scripts run as they are.
    fn shell(&mut self, text: &str) -> AdbOutput {
        let end = format!("); echo \"{EXIT_MARKER}$?\"");
        let script = text
            .strip_prefix('(')
            .and_then(|rest| rest.strip_suffix(&end));
        let mut output = AdbOutput::default();
        let as_root = script.unwrap_or(text).strip_prefix(AS_ROOT_IF);
        let code = match as_root.and_then(root_script) {
            Some(_) if !self.is_adbd_root && self.spec.root != FakeRoot::Su => {
                output
                    .stderr
                    .push_str("sh: su: inaccessible or not found\n");
                127
            }
            Some(script) => self.script(&script, true, &mut output),
            None => self.script(script.unwrap_or(text), self.is_adbd_root, &mut output),
        };
        if script.is_some() {
            let _ = writeln!(output.stdout, "{EXIT_MARKER}{code}");
            output.exit_code = Some(0);
        } else {
            output.exit_code = Some(code);
        }
        output
    }

    fn script(&mut self, script: &str, is_root: bool, output: &mut AdbOutput) -> i32 {
        let mut code = 0;
        for Step {
            runs_after,
            words,
            is_quiet,
        } in shell::parse(script)
        {
            if !runs_after(code) {
                continue;
            }
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let result = self.command(&words, is_root);
            code = match result {
                Ok(text) => {
                    output.stdout.push_str(&text);
                    0
                }
                Err((code, message)) => {
                    if !is_quiet && !message.is_empty() {
                        output.stderr.push_str(&message);
                        output.stderr.push('\n');
                    }
                    code
                }
            };
        }
        code
    }

    /// Returns what the command prints, or its exit code and error message.
    fn command(&mut self, words: &[&str], is_root: bool) -> Result<String, (i32, String)> {
        let done = Ok(String::new());
        let error = |message: &str| Err((1, format!("{}: {message}", words[0])));
        match words {
            ["true"] | ["chmod" | "chcon" | "mkdir" | "umask", ..] => done,
            ["echo", rest @ ..] => Ok(rest.join(" ") + "\n"),
            ["id"] if is_root => Ok("uid=0(root) gid=0(root)\n".to_owned()),
            ["id"] => Ok("uid=2000(shell) gid=2000(shell)\n".to_owned()),
            ["getprop", name] => Ok(self.property(name) + "\n"),
            ["pidof", app] => match self.apps.get(*app) {
                Some(pid) => Ok(format!("{pid}\n")),
                None => Err((1, String::new())),
            },
            ["settings", "get", "secure", "android_id"] => Ok(self.spec.android_id.clone() + "\n"),
            ["settings", "get", "global", key] => {
                Ok(self.setting(key).unwrap_or("null").to_owned() + "\n")
            }
            ["settings", "put", "global", key, value] => {
                self.put_setting(key, value);
                done
            }
            ["settings", "delete", "global", key] => {
                let count = u8::from(self.settings.remove(*key).is_some());
                Ok(format!("Deleted {count} rows\n"))
            }
            ["cat", paths @ ..] => {
                let texts: Option<String> = paths.iter().map(|path| self.read(path)).collect();
                texts.ok_or_else(|| (1, "cat: No such file or directory".to_owned()))
            }
            ["test", "-d", "/apex/com.android.conscrypt/cacerts"] if self.spec.sdk >= 34 => done,
            ["test", "-d" | "-e", path] => match self.read(path) {
                Some(_) => done,
                None => Err((1, String::new())),
            },
            ["mount", "-o", "remount,rw", "/system"]
                if is_root && !self.spec.is_store_read_only =>
            {
                self.is_store_writable = true;
                done
            }
            ["mount", "-t", "tmpfs", "-o", "mode=755", "tmpfs", _] if is_root => {
                self.cover();
                done
            }
            ["umount", _] if is_root => match self.covered.take() {
                Some(covered) => {
                    self.uncover(covered);
                    done
                }
                None => error("Invalid argument"),
            },
            ["touch", path] if self.may_write(path, is_root) => {
                self.files.insert((*path).to_owned(), String::new());
                done
            }
            ["cp", "-a", from, to] => {
                self.copy_folder(from.trim_end_matches('.'), to);
                done
            }
            ["cp", from, to] if self.may_write(to, is_root) => match self.read(from) {
                Some(content) => {
                    self.files.insert((*to).to_owned(), content);
                    done
                }
                None => error("No such file or directory"),
            },
            ["rm", "-rf", folder] => {
                self.files.retain(|path, _| !path.starts_with(folder));
                done
            }
            ["rm", "-f", paths @ ..] => {
                let protected = paths
                    .iter()
                    .any(|path| self.files.contains_key(*path) && !self.may_write(path, is_root));
                self.files.retain(|path, _| {
                    let is_store = path.starts_with(STORE);
                    !paths.contains(&path.as_str()) || (is_store && protected)
                });
                if protected {
                    error("Read-only file system")
                } else {
                    done
                }
            }
            ["curl", rest @ ..] if self.spec.has_curl => self.curl(rest),
            ["mount" | "umount" | "touch" | "cp", ..] => error("Read-only file system"),
            _ => Err((127, format!("sh: {}: inaccessible or not found", words[0]))),
        }
    }

    fn property(&self, name: &str) -> String {
        match name {
            "sys.boot_completed" => "1".to_owned(),
            "ro.product.model" => self.spec.model.clone(),
            "ro.build.version.sdk" => self.spec.sdk.to_string(),
            _ => String::new(),
        }
    }

    fn read(&self, path: &str) -> Option<String> {
        match path {
            "/proc/sys/kernel/random/boot_id" => {
                Some(format!("{}-{}\n", self.boot_id, self.starts))
            }
            "/proc/net/tcp" => Some(self.forwarded_ports().iter().fold(
                "  sl  local_address rem_address   st tx_queue rx_queue\n".to_owned(),
                |table, port| table + &format!("   0: 0100007F:{port:04X} 00000000:0000 0A\n"),
            )),
            "/proc/net/tcp6" => Some(String::new()),
            _ => self.files.get(path).cloned(),
        }
    }

    fn may_write(&self, path: &str, is_root: bool) -> bool {
        !path.starts_with(STORE) || (is_root && (self.is_store_writable || self.covered.is_some()))
    }

    fn cover(&mut self) {
        let is_covered = |path: &String| path.starts_with(STORE);
        let (covered, rest) = std::mem::take(&mut self.files)
            .into_iter()
            .partition(|(path, _)| is_covered(path));
        self.files = rest;
        self.covered = Some(covered);
    }

    fn uncover(&mut self, covered: BTreeMap<String, String>) {
        self.files.retain(|path, _| !path.starts_with(STORE));
        self.files.extend(covered);
    }

    fn copy_folder(&mut self, from: &str, to: &str) {
        let copies: Vec<(String, String)> = self
            .files
            .iter()
            .filter_map(|(path, content)| {
                let name = path.strip_prefix(from)?;
                Some((format!("{to}{name}"), content.clone()))
            })
            .collect();
        self.files.extend(copies);
    }

    /// Answers like the proxy itself if the port is forwarded to this computer.
    fn curl(&self, words: &[&str]) -> Result<String, (i32, String)> {
        let proxy = words.iter().skip_while(|word| **word != "-x").nth(1);
        let port = proxy
            .and_then(|proxy| proxy.strip_prefix("http://127.0.0.1:"))
            .and_then(|port| port.parse().ok());
        match port {
            Some(port) if self.forwarded_ports().contains(&port) => Ok("200".to_owned()),
            _ => Err((7, "curl: (7) Failed to connect".to_owned())),
        }
    }
}

/// Takes the script out of the text after [`AS_ROOT_IF`], where it is contained twice.
fn root_script(rest: &str) -> Option<String> {
    let rest = rest.strip_suffix(AS_ROOT_END)?;
    let half = rest.len().checked_sub(AS_ROOT_ELSE.len())? / 2;
    let script = rest.get(1..half.checked_sub(1)?)?.replace(r"'\''", "'");
    let quoted = quote(&script);
    (rest == format!("{quoted}{AS_ROOT_ELSE}{quoted}")).then_some(script)
}
