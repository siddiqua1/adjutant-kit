//! Simulated devices for tests. No real `adb`, device, or network is involved.
//!
//! [`FakeAdb`] keeps a small model of every device: its settings, forwarded ports, certificate
//! store, root access, and running apps. Code under test sees the same answers as from a real
//! device, and the test checks the state of the device afterwards.
//!
//! Every command takes a moment, as it would with a real device. Use tokio's paused clock, so
//! that tests do not really wait.

mod device;
mod shell;

use std::future::ready;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::sleep;

use device::SimulatedDevice;
#[cfg(test)]
pub(crate) use device::Snapshot;
pub use device::{FakeDevice, FakeRoot};

use crate::adb::{AdbCommand, AdbError, AdbOutput, AdbProgram, AdbRunner, AdbSource, EXIT_MARKER};
use crate::emulator::Emulator;

/// How long every command takes.
const COMMAND_TIME: Duration = Duration::from_millis(20);

/// What to answer instead of asking the simulated device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeReply {
    /// The command or script ends with this exit code after printing this.
    Exit(i32, String),
    /// `adb` itself fails with this message, for example because the connection was lost.
    Fail(String),
    /// The command never finishes and is stopped by its time limit.
    Hang,
}

/// A [`FakeReply`] for all commands that contain a certain text.
#[derive(Debug)]
struct Rule {
    text: String,
    reply: FakeReply,
    is_once: bool,
}

/// A simulated `adb`. Clones share the same devices.
#[derive(Debug, Clone, Default)]
pub struct FakeAdb {
    state: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
    devices: Vec<SimulatedDevice>,
    /// Local ports that are open, but belong to something else.
    strangers: Vec<String>,
    rules: Vec<Rule>,
    commands: Vec<String>,
    is_missing: bool,
    last_transport: u64,
}

impl FakeAdb {
    /// Creates an `adb` without any devices.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a device that is already listed by `adb`.
    pub fn plug_in(&self, device: FakeDevice) {
        let mut state = self.state();
        let mut device = SimulatedDevice::new(device, state.devices.len());
        for serial in device.serials() {
            state.last_transport += 1;
            device.connect(&serial, state.last_transport);
        }
        state.devices.push(device);
    }

    /// Adds a local emulator that `adb` only lists after `adb connect`.
    pub fn start_emulator(&self, device: FakeDevice) {
        let mut state = self.state();
        let device = SimulatedDevice::new(device, state.devices.len());
        state.devices.push(device);
    }

    /// Adds a program that listens on a local port, but does not understand `adb`.
    pub fn add_stranger(&self, address: impl Into<String>) {
        self.state().strangers.push(address.into());
    }

    /// Switches a device off, or unplugs it. [`Self::restart_device`] brings it back.
    pub fn stop_device(&self, serial: &str) {
        self.with(serial, SimulatedDevice::stop);
    }

    /// Gives a device another serial, as emulators do that choose a new port at every start.
    /// Call it while the device is stopped.
    pub fn change_serial(&self, serial: &str, new_serial: &str) {
        self.with(serial, |device| device.change_serial(serial, new_serial));
    }

    /// Changes the name that the emulator shows for a device.
    pub fn rename(&self, serial: &str, name: &str) {
        self.with(serial, |device| device.rename(name));
    }

    /// Changes how `adb` lists a device, for example to `offline` or `unauthorized`.
    pub fn set_state(&self, serial: &str, listed_as: &str) {
        self.with(serial, |device| device.set_state(serial, listed_as));
    }

    /// Starts Android on a device again. Settings stay; forwarded ports and running apps do not.
    ///
    /// The device is listed at once, except for network devices, which need `adb connect`.
    pub fn restart_device(&self, serial: &str) {
        let mut state = self.state();
        state.last_transport += 1;
        let transport = state.last_transport;
        state.device(serial).restart(transport);
    }

    /// Restarts the `adb` server, which drops all forwarded ports.
    pub fn restart_server(&self) {
        let mut state = self.state();
        let mut transport = state.last_transport;
        for device in &mut state.devices {
            transport += 1;
            device.reconnect(transport);
        }
        state.last_transport = transport;
    }

    /// Hides the `adb` program, or lets it be found again.
    pub fn set_missing(&self, is_missing: bool) {
        self.state().is_missing = is_missing;
    }

    /// Starts an app, or restarts it if it is running.
    pub fn start_app(&self, serial: &str, package: &str) {
        self.with(serial, |device| device.start_app(package));
    }

    /// Stops an app.
    pub fn stop_app(&self, serial: &str, package: &str) {
        self.with(serial, |device| device.stop_app(package));
    }

    /// Answers every command that contains `text` with `reply` from now on. The device does not
    /// see these commands.
    pub fn reply(&self, text: impl Into<String>, reply: FakeReply) {
        self.state().rules.push(Rule {
            text: text.into(),
            reply,
            is_once: false,
        });
    }

    /// Like [`Self::reply`], but only for the next command that contains `text`.
    pub fn reply_once(&self, text: impl Into<String>, reply: FakeReply) {
        self.state().rules.push(Rule {
            text: text.into(),
            reply,
            is_once: true,
        });
    }

    /// Lets the devices answer all commands again.
    pub fn clear_replies(&self) {
        self.state().rules.clear();
    }

    /// Returns all commands so far, with their arguments joined by spaces.
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        self.state().commands.clone()
    }

    /// Returns the proxy that apps on the device use, as `host:port`.
    ///
    /// This is not the same as the setting `http_proxy`. Android only follows new values of that
    /// setting, and it does so a moment later. This call lets that moment pass.
    #[must_use]
    pub fn proxy(&self, serial: &str) -> Option<String> {
        self.with(serial, |device| {
            device.settle();
            device.proxy().map(str::to_owned)
        })
    }

    /// Writes a global setting, as another program would do.
    pub fn set_setting(&self, serial: &str, key: &str, value: &str) {
        self.with(serial, |device| device.put_setting(key, value));
    }

    /// Returns the ports that the device forwards to this computer.
    #[must_use]
    pub fn forwarded_ports(&self, serial: &str) -> Vec<u16> {
        self.with(serial, |device| device.forwarded_ports())
    }

    /// Returns the names of the certificate files in the system store that apps can see.
    #[must_use]
    pub fn certificates(&self, serial: &str) -> Vec<String> {
        self.with(serial, |device| device.certificates())
    }

    /// Returns everything that attaching may change, to compare it later.
    #[cfg(test)]
    pub(crate) fn snapshot(&self, serial: &str) -> Snapshot {
        self.with(serial, |device| {
            device.settle();
            device.snapshot()
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with<T>(&self, serial: &str, act: impl FnOnce(&mut SimulatedDevice) -> T) -> T {
        act(self.state().device(serial))
    }
}

impl State {
    /// Panics if there is no such device, because then the test itself is wrong.
    fn device(&mut self, serial: &str) -> &mut SimulatedDevice {
        self.devices
            .iter_mut()
            .find(|device| device.has_serial(serial))
            .unwrap_or_else(|| panic!("the test has no device `{serial}`"))
    }

    fn run(&mut self, args: &[&str]) -> AdbOutput {
        match args {
            ["devices", "-l"] => self.list(),
            ["connect", address] => self.connect(address),
            ["disconnect", address] => self.disconnect(address),
            ["-s", serial, rest @ ..] => {
                let transport = self.last_transport + 1;
                match self
                    .devices
                    .iter_mut()
                    .find(|device| device.is_listed(serial))
                {
                    Some(device) => {
                        self.last_transport = transport;
                        device.run(serial, rest, transport)
                    }
                    None => failed(&format!("error: device '{serial}' not found")),
                }
            }
            _ => failed(&format!("adb: unknown command {}", args.join(" "))),
        }
    }

    fn list(&self) -> AdbOutput {
        let lines: String = self.devices.iter().map(SimulatedDevice::listing).collect();
        printed(&format!(
            "* daemon started successfully *\nList of devices attached\n{lines}\n"
        ))
    }

    fn connect(&mut self, address: &str) -> AdbOutput {
        self.last_transport += 1;
        let transport = self.last_transport;
        let device = self
            .devices
            .iter_mut()
            .find(|device| device.has_serial(address));
        // Like the real program, this reports failures with exit code zero.
        printed(&match device {
            Some(device) if device.is_listed(address) => {
                format!("already connected to {address}")
            }
            Some(device) if device.is_running() => {
                device.connect(address, transport);
                format!("connected to {address}")
            }
            _ => format!("failed to connect to '{address}': Connection refused"),
        })
    }

    fn disconnect(&mut self, address: &str) -> AdbOutput {
        match self
            .devices
            .iter_mut()
            .find(|device| device.is_listed(address))
        {
            Some(device) => {
                device.disconnect(address);
                printed(&format!("disconnected {address}"))
            }
            None => failed(&format!("error: no such device '{address}'")),
        }
    }
}

fn printed(text: &str) -> AdbOutput {
    AdbOutput {
        exit_code: Some(0),
        stdout: format!("{text}\n"),
        stderr: String::new(),
    }
}

fn failed(message: &str) -> AdbOutput {
    AdbOutput {
        exit_code: Some(1),
        stdout: String::new(),
        stderr: format!("{message}\n"),
    }
}

impl AdbRunner for FakeAdb {
    async fn run(&self, command: &AdbCommand) -> Result<AdbOutput, AdbError> {
        sleep(COMMAND_TIME.min(command.timeout())).await;
        let text = command.args().join(" ");
        let reply = {
            let mut state = self.state();
            if state.is_missing {
                return Err(AdbError::NotFound);
            }
            state.commands.push(text.clone());
            let mut rules = state.rules.iter();
            let Some(position) = rules.rposition(|rule| text.contains(&rule.text)) else {
                let args: Vec<&str> = command.args().iter().map(String::as_str).collect();
                return Ok(state.run(&args));
            };
            if state.rules[position].is_once {
                state.rules.remove(position).reply
            } else {
                state.rules[position].reply.clone()
            }
        };
        match reply {
            FakeReply::Exit(code, answer) if text.contains(EXIT_MARKER) => {
                Ok(printed(&format!("{answer}\n{EXIT_MARKER}{code}")))
            }
            FakeReply::Exit(code, answer) => Ok(AdbOutput {
                exit_code: Some(code),
                ..printed(&answer)
            }),
            FakeReply::Fail(message) => Ok(failed(&message)),
            FakeReply::Hang => {
                sleep(command.timeout()).await;
                Err(AdbError::Timeout {
                    command: command.to_string(),
                    limit: command.timeout(),
                })
            }
        }
    }

    fn program(&self) -> Option<AdbProgram> {
        (!self.state().is_missing).then(|| AdbProgram {
            path: PathBuf::from("simulated-adb"),
            source: AdbSource::Configured,
        })
    }

    fn emulators(&self) -> impl Future<Output = Vec<Emulator>> + Send {
        let state = self.state();
        let strangers = state.strangers.iter().map(|address| Emulator {
            address: address.clone(),
            name: None,
        });
        let devices = state.devices.iter().flat_map(SimulatedDevice::emulators);
        ready(devices.chain(strangers).collect())
    }

    fn is_listening(&self, address: &str) -> impl Future<Output = bool> + Send {
        let state = self.state();
        let mut devices = state.devices.iter();
        let is_device = devices.any(|known| known.has_serial(address) && known.is_running());
        ready(is_device || state.strangers.iter().any(|known| known == address))
    }
}
