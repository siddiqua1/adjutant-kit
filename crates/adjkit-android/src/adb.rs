//! Running `adb` commands and reading their answers.

mod locate;
mod system;
#[cfg(test)]
mod tests;

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;

pub use locate::{AdbProgram, AdbSearch, AdbSource};
pub use system::SystemAdb;

use crate::emulator::Emulator;

/// A cold `adb` server needs several seconds before it answers the first command.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest command text shown in logs and errors.
const MAX_LABEL_CHARS: usize = 80;
/// Longest part of a failure message that is passed on.
const MAX_MESSAGE_CHARS: usize = 200;

/// Printed after every shell script, followed by the exit code of the script.
pub(crate) const EXIT_MARKER: &str = "adjkit-exit:";

/// Why an `adb` command gave no usable answer.
#[derive(Debug, thiserror::Error)]
pub enum AdbError {
    /// No `adb` program was found on this computer.
    #[error(
        "adb was not found; install the Android platform tools or start an emulator that brings its own copy"
    )]
    NotFound,
    /// The configured `adb` path does not lead to a program.
    #[error("there is no adb program at the configured path `{0}`")]
    ConfiguredNotFound(String),
    /// The `adb` program exists but could not be started.
    #[error("adb could not be started: {0}")]
    Start(#[source] io::Error),
    /// The answer could not be collected.
    #[error("the answer of `adb {command}` could not be read: {source}")]
    Read {
        /// Shortened command line.
        command: String,
        /// The underlying failure.
        source: io::Error,
    },
    /// The command was stopped because it took too long.
    #[error("`adb {command}` did not finish within {} seconds", .limit.as_secs_f32())]
    Timeout {
        /// Shortened command line.
        command: String,
        /// How long the command was allowed to take.
        limit: Duration,
    },
    /// The command was stopped because it printed too much.
    #[error("`adb {command}` printed more than {limit} bytes")]
    TooMuchOutput {
        /// Shortened command line.
        command: String,
        /// Largest accepted output.
        limit: u64,
    },
    /// The command finished and reported a failure.
    #[error("`adb {command}` failed: {message}")]
    Failed {
        /// Shortened command line.
        command: String,
        /// What the command said about the failure.
        message: String,
    },
}

/// One `adb` command line and the time it may take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbCommand {
    args: Vec<String>,
    timeout: Duration,
}

impl AdbCommand {
    /// Creates a command from its arguments, without the program name.
    #[must_use]
    pub fn new<A: Into<String>>(args: impl IntoIterator<Item = A>, timeout: Duration) -> Self {
        Self {
            args: args.into_iter().map(Into::into).collect(),
            timeout,
        }
    }

    /// Creates a command for one device by putting `-s <serial>` in front.
    #[must_use]
    pub fn for_device<A: Into<String>>(
        serial: &str,
        args: impl IntoIterator<Item = A>,
        timeout: Duration,
    ) -> Self {
        let mut command = Self::new(["-s", serial], timeout);
        command.args.extend(args.into_iter().map(Into::into));
        command
    }

    /// Returns the arguments, without the program name.
    #[must_use]
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Returns how long the command may take.
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }
}

impl fmt::Display for AdbCommand {
    /// Shows the start of the command line; shell scripts are too long for a log.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&shorten(&self.args.join(" "), MAX_LABEL_CHARS))
    }
}

/// What a finished `adb` command printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdbOutput {
    /// Exit code, or `None` if the process was killed.
    pub exit_code: Option<i32>,
    /// Text on the standard output.
    pub stdout: String,
    /// Text on the error output.
    pub stderr: String,
}

impl AdbOutput {
    /// Returns true if the exit code is zero.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0)
    }

    /// Returns what was printed on both outputs, in lower case, to look for known messages.
    pub(crate) fn text(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr).to_lowercase()
    }

    /// Returns the output, or an error with the printed message if the exit code is not zero.
    pub(crate) fn checked(self, command: &impl ToString) -> Result<Self, AdbError> {
        if self.succeeded() {
            Ok(self)
        } else {
            Err(self.failure(command))
        }
    }

    pub(crate) fn failure(&self, command: &impl ToString) -> AdbError {
        let said = [&self.stderr, &self.stdout]
            .into_iter()
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            .find(|text| !text.is_empty());
        let message = match (said, self.exit_code) {
            (Some(text), _) => shorten(&text, MAX_MESSAGE_CHARS),
            (None, Some(0)) => "the answer was cut off".to_owned(),
            (None, Some(code)) => format!("exit code {code}"),
            (None, None) => "the process was killed".to_owned(),
        };
        AdbError::Failed {
            command: shorten(&command.to_string(), MAX_LABEL_CHARS),
            message,
        }
    }
}

/// Runs `adb` commands and knows the emulators of this computer.
///
/// [`SystemAdb`] does it for real, and `testing::FakeAdb` simulates devices for tests. Only
/// [`Self::run`] is required.
pub trait AdbRunner: Send + Sync + 'static {
    /// Runs one command, stopping it when its time is up or when the returned future is dropped.
    ///
    /// A non-zero exit code is not an error here; the caller decides what it means.
    fn run(&self, command: &AdbCommand)
    -> impl Future<Output = Result<AdbOutput, AdbError>> + Send;

    /// Returns the `adb` program in use, if one was found already.
    fn program(&self) -> Option<AdbProgram> {
        None
    }

    /// Lists local addresses where an emulator could be waiting for `adb connect`.
    fn emulators(&self) -> impl Future<Output = Vec<Emulator>> + Send {
        async { Vec::new() }
    }

    /// Returns false if nothing listens on the address, which makes connecting to it pointless.
    fn is_listening(&self, address: &str) -> impl Future<Output = bool> + Send {
        let _ = address;
        async { true }
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// [`AdbRunner`] as a trait object, so that [`Adb`] needs no type parameter.
trait AnyRunner: Send + Sync {
    fn run<'a>(&'a self, command: &'a AdbCommand) -> BoxFuture<'a, Result<AdbOutput, AdbError>>;
    fn program(&self) -> Option<AdbProgram>;
    fn emulators(&self) -> BoxFuture<'_, Vec<Emulator>>;
    fn is_listening<'a>(&'a self, address: &'a str) -> BoxFuture<'a, bool>;
}

impl<R: AdbRunner> AnyRunner for R {
    fn run<'a>(&'a self, command: &'a AdbCommand) -> BoxFuture<'a, Result<AdbOutput, AdbError>> {
        Box::pin(AdbRunner::run(self, command))
    }

    fn program(&self) -> Option<AdbProgram> {
        AdbRunner::program(self)
    }

    fn emulators(&self) -> BoxFuture<'_, Vec<Emulator>> {
        Box::pin(AdbRunner::emulators(self))
    }

    fn is_listening<'a>(&'a self, address: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(AdbRunner::is_listening(self, address))
    }
}

/// Handle for sending commands through an [`AdbRunner`]; clones share the runner.
#[derive(Clone)]
pub struct Adb {
    runner: Arc<dyn AnyRunner>,
}

impl fmt::Debug for Adb {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Adb")
            .field("program", &self.program())
            .finish_non_exhaustive()
    }
}

impl Adb {
    /// Uses the given runner.
    #[must_use]
    pub fn new(runner: impl AdbRunner) -> Self {
        Self {
            runner: Arc::new(runner),
        }
    }

    /// Uses the real `adb` of this computer.
    #[must_use]
    pub fn system(search: AdbSearch) -> Self {
        Self::new(SystemAdb::new(search))
    }

    /// Returns the `adb` program in use, if one was found already.
    #[must_use]
    pub fn program(&self) -> Option<AdbProgram> {
        self.runner.program()
    }

    /// Runs one command. See [`AdbRunner::run`].
    pub async fn run(&self, command: &AdbCommand) -> Result<AdbOutput, AdbError> {
        self.runner.run(command).await
    }

    /// Runs a script in the shell of a device and returns the exit code of the script.
    ///
    /// Older devices do not pass exit codes on, and a lost connection cuts the answer short, so
    /// the script is followed by a command that prints the exit code. Write the script on one
    /// line and without comments.
    pub async fn shell(
        &self,
        serial: &str,
        script: &str,
        timeout: Duration,
    ) -> Result<AdbOutput, AdbError> {
        let wrapped = format!("({script}); echo \"{EXIT_MARKER}$?\"");
        let command = AdbCommand::for_device(serial, ["shell", &wrapped], timeout);
        let output = self.run(&command).await?;
        let answer = output
            .stdout
            .rsplit_once(EXIT_MARKER)
            .and_then(|(stdout, code)| Some((stdout.to_owned(), code.trim().parse().ok()?)));
        match answer {
            Some((stdout, exit_code)) => Ok(AdbOutput {
                exit_code: Some(exit_code),
                stdout,
                stderr: output.stderr,
            }),
            None => Err(output.failure(&command)),
        }
    }

    /// Runs a script like [`Self::shell`], but as root.
    ///
    /// Uses the shell itself if it already runs as root, and `su` otherwise.
    pub async fn root_shell(
        &self,
        serial: &str,
        script: &str,
        timeout: Duration,
    ) -> Result<AdbOutput, AdbError> {
        self.shell(serial, &as_root(script), timeout).await
    }

    pub(crate) async fn emulators(&self) -> Vec<Emulator> {
        self.runner.emulators().await
    }

    /// Lists all devices the `adb` server knows, usable or not.
    pub(crate) async fn devices(&self) -> Result<Vec<ListedDevice>, AdbError> {
        let command = AdbCommand::new(["devices", "-l"], LIST_TIMEOUT);
        let output = self.run(&command).await?.checked(&command)?;
        Ok(parse_devices(&output.stdout))
    }

    /// Registers the device at a network address with the `adb` server.
    ///
    /// Returns `Ok(false)` if nothing listens there.
    pub(crate) async fn connect(&self, address: &str) -> Result<bool, AdbError> {
        if !self.runner.is_listening(address).await {
            return Ok(false);
        }
        let command = AdbCommand::new(["connect", address], CONNECT_TIMEOUT);
        let output = self.run(&command).await?;
        let text = output.text();
        // The exit code is zero even if the connection was refused. A device that wants its user
        // to confirm the connection first is registered all the same.
        if text.contains("connected to") || text.contains("failed to authenticate") {
            Ok(true)
        } else {
            Err(output.failure(&command))
        }
    }

    /// Connects several addresses at the same time, because each one may take a while.
    pub(crate) async fn connect_all(
        &self,
        addresses: impl IntoIterator<Item = String>,
    ) -> Vec<(String, Result<bool, AdbError>)> {
        let connect = |address: String| {
            let adb = self.clone();
            async move {
                let result = adb.connect(&address).await;
                (address, result)
            }
        };
        let tasks: JoinSet<_> = addresses.into_iter().map(connect).collect();
        tasks.join_all().await
    }

    /// Removes a network device from the `adb` server.
    pub(crate) async fn disconnect(&self, address: &str) -> Result<(), AdbError> {
        let command = AdbCommand::new(["disconnect", address], CONNECT_TIMEOUT);
        self.run(&command).await?.checked(&command).map(drop)
    }

    /// Returns true if the device forwards its `port` to the same port of this computer.
    pub(crate) async fn is_reversed(
        &self,
        serial: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<bool, AdbError> {
        let command = AdbCommand::for_device(serial, ["reverse", "--list"], timeout);
        let output = self.run(&command).await?.checked(&command)?;
        let end = format!("tcp:{port}");
        Ok(output.stdout.lines().any(|line| {
            let mut words = line.split_whitespace().rev();
            words.next() == Some(&end) && words.next() == Some(&end)
        }))
    }

    /// Makes the device forward its `port` to the same port of this computer.
    pub(crate) async fn reverse(
        &self,
        serial: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<(), AdbError> {
        let end = format!("tcp:{port}");
        // An existing entry may lead somewhere else, or it may no longer work.
        let stale = AdbCommand::for_device(serial, ["reverse", "--remove", &end], timeout);
        self.run(&stale).await?;
        let command = AdbCommand::for_device(serial, ["reverse", &end, &end], timeout);
        self.run(&command).await?.checked(&command).map(drop)
    }

    /// Stops forwarding `port`; it is fine if the device does not forward it.
    pub(crate) async fn unreverse(
        &self,
        serial: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<(), AdbError> {
        let end = format!("tcp:{port}");
        let command = AdbCommand::for_device(serial, ["reverse", "--remove", &end], timeout);
        let output = self.run(&command).await?;
        if output.succeeded() || !self.is_reversed(serial, port, timeout).await? {
            Ok(())
        } else {
            Err(output.failure(&command))
        }
    }
}

/// Quotes a value so that a shell takes it as one word and changes nothing in it.
pub(crate) fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

pub(crate) const AS_ROOT_IF: &str = r#"if [ "$(id -u)" = "0" ]; then sh -c "#;
pub(crate) const AS_ROOT_ELSE: &str = "; else su -c ";
pub(crate) const AS_ROOT_END: &str = "; fi";

fn as_root(script: &str) -> String {
    let script = quote(script);
    format!("{AS_ROOT_IF}{script}{AS_ROOT_ELSE}{script}{AS_ROOT_END}")
}

fn shorten(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

/// How usable `adb` considers a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListedState {
    Ready,
    Offline,
    Unauthorized,
    Connecting,
    NoPermission,
    /// A mode without Android running, such as `recovery`.
    Other(String),
}

/// One line of `adb devices -l`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedDevice {
    pub(crate) serial: String,
    pub(crate) state: ListedState,
    pub(crate) model: Option<String>,
    /// Changes whenever the device reconnects; missing with old versions of `adb`.
    pub(crate) transport_id: Option<u64>,
}

fn parse_devices(text: &str) -> Vec<ListedDevice> {
    text.lines().filter_map(parse_device).collect()
}

/// Returns `None` for headings, server messages, and devices without a usable serial.
fn parse_device(line: &str) -> Option<ListedDevice> {
    let mut words = line.split_whitespace();
    let serial = words.next().filter(|serial| *serial != "*")?;
    let state = match words.next()? {
        "device" => ListedState::Ready,
        "offline" | "detached" => ListedState::Offline,
        "unauthorized" => ListedState::Unauthorized,
        "authorizing" | "connecting" => ListedState::Connecting,
        "no" if words
            .next()
            .is_some_and(|word| word.starts_with("permissions")) =>
        {
            ListedState::NoPermission
        }
        state @ ("bootloader" | "host" | "recovery" | "rescue" | "sideload" | "unknown") => {
            ListedState::Other(state.to_owned())
        }
        _ => return None,
    };
    let mut listed = ListedDevice {
        serial: serial.to_owned(),
        state,
        model: None,
        transport_id: None,
    };
    for word in words {
        if let Some(model) = word.strip_prefix("model:") {
            listed.model = Some(model.replace('_', " "));
        } else if let Some(id) = word.strip_prefix("transport_id:") {
            listed.transport_id = id.parse().ok();
        }
    }
    Some(listed)
}
