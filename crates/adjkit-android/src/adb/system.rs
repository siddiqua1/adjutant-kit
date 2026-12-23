//! The real `adb` program of this computer.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex as StdMutex, PoisonError};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::{Instant, interval, sleep, timeout};

use super::locate::possible_emulator_dirs;
use super::{AdbCommand, AdbError, AdbOutput, AdbProgram, AdbRunner, AdbSearch, AdbSource};
use crate::emulator::{self, Emulator};

const START_SERVER_TIMEOUT: Duration = Duration::from_secs(10);
const PROCESS_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Emulators may be started later, so the search for running ones is repeated.
const PROCESS_QUERY_INTERVAL: Duration = Duration::from_secs(60);
/// Windows takes seconds to report a closed local port; an open one answers at once.
const PORT_CHECK_TIMEOUT: Duration = Duration::from_millis(300);
/// No answer needed here is even close to this size.
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
const OUTPUT_CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// A killed process is normally gone at once; do not wait longer for one that is stuck.
const KILL_TIMEOUT: Duration = Duration::from_secs(1);

/// Runs the `adb` program of this computer.
///
/// The program is looked up when it is first needed and again whenever it is missing, so `adb`
/// can be installed later. Processes run without a console window, and none outlives its time
/// limit except the `adb` server, which is shared by all programs of the user.
#[derive(Debug)]
pub struct SystemAdb {
    search: AdbSearch,
    /// How long the start of the server may take.
    start_limit: Duration,
    /// Held while the program is looked up and its server is started, so that this happens once.
    startup: Mutex<()>,
    program: StdMutex<Option<AdbProgram>>,
    running: Mutex<RunningEmulators>,
}

#[derive(Debug, Default)]
struct RunningEmulators {
    dirs: Vec<PathBuf>,
    checked: Option<Instant>,
}

impl SystemAdb {
    /// Creates a runner that looks for `adb` in the given places.
    #[must_use]
    pub fn new(search: AdbSearch) -> Self {
        Self {
            search,
            start_limit: START_SERVER_TIMEOUT,
            startup: Mutex::default(),
            program: StdMutex::default(),
            running: Mutex::default(),
        }
    }

    fn known_program(&self) -> Option<AdbProgram> {
        self.program
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_program(&self, program: Option<AdbProgram>) {
        *self.program.lock().unwrap_or_else(PoisonError::into_inner) = program;
    }

    /// Returns the program to run, after making sure that its server is running.
    async fn ready_program(&self) -> Result<PathBuf, AdbError> {
        let _startup = self.startup.lock().await;
        if let Some(known) = self.known_program() {
            if known.path.is_file() {
                return Ok(known.path);
            }
            self.set_program(None);
        }
        let found = match self.locate(Vec::new()).await {
            Err(AdbError::NotFound) => {
                let emulators = emulator::candidates(&[]);
                self.locate(self.running_emulator_dirs(&emulators).await)
                    .await?
            }
            found => found?,
        };
        tracing::info!(path = %found.path.display(), source = ?found.source, "found adb");
        start_server(&found.path, self.start_limit).await;
        self.set_program(Some(found.clone()));
        Ok(found.path)
    }

    async fn locate(&self, running: Vec<PathBuf>) -> Result<AdbProgram, AdbError> {
        let search = self.search.clone();
        spawn_blocking(move || search.locate(&running))
            .await
            .unwrap_or(Err(AdbError::NotFound))
    }

    /// Finds emulators outside the usual folders through their running programs.
    ///
    /// Listing programs is slow, so this only happens while one of `emulators` is running.
    async fn running_emulator_dirs(&self, emulators: &[Emulator]) -> Vec<PathBuf> {
        let Some(powershell) = self.search.powershell() else {
            return Vec::new();
        };
        let mut running = self.running.lock().await;
        let is_due = running
            .checked
            .is_none_or(|checked| checked.elapsed() >= PROCESS_QUERY_INTERVAL);
        if is_due {
            running.checked = Some(Instant::now());
            if is_any_running(emulators).await {
                running.dirs = running_programs(powershell)
                    .await
                    .iter()
                    .flat_map(|program| possible_emulator_dirs(program))
                    .collect();
            }
        }
        running.dirs.clone()
    }
}

impl AdbRunner for SystemAdb {
    async fn run(&self, command: &AdbCommand) -> Result<AdbOutput, AdbError> {
        let program = self.ready_program().await?;
        let result = capture(&program, command.args(), command.timeout(), MAX_OUTPUT).await;
        result.map_err(|error| match error {
            CaptureError::Start(source) => {
                // The program may have been moved or replaced, so look for it again.
                self.set_program(None);
                AdbError::Start(source)
            }
            CaptureError::Read(source) => AdbError::Read {
                command: command.to_string(),
                source,
            },
            CaptureError::Timeout => AdbError::Timeout {
                command: command.to_string(),
                limit: command.timeout(),
            },
            CaptureError::TooMuchOutput => AdbError::TooMuchOutput {
                command: command.to_string(),
                limit: MAX_OUTPUT,
            },
        })
    }

    fn program(&self) -> Option<AdbProgram> {
        self.known_program()
    }

    async fn emulators(&self) -> Vec<Emulator> {
        let mut dirs = self.search.emulator_dirs().to_vec();
        if let Some(program) = self.known_program()
            && program.source != AdbSource::Sdk
        {
            dirs.extend(possible_emulator_dirs(&program.path));
        }
        dirs.extend(self.running.lock().await.dirs.iter().cloned());
        let search = |dirs: Vec<PathBuf>| {
            spawn_blocking(move || (emulator::has_instances(&dirs), emulator::candidates(&dirs)))
        };
        let (has_instances, emulators) = search(dirs.clone()).await.unwrap_or_default();
        if has_instances {
            return emulators;
        }
        // Their configuration names the emulators and lists those with unusual ports. Only some
        // emulators have one, and these are the ones that already got a name.
        let configurable: Vec<Emulator> = emulators
            .iter()
            .filter(|emulator| emulator.name.is_some())
            .cloned()
            .collect();
        let running = self.running_emulator_dirs(&configurable).await;
        if running.is_empty() {
            return emulators;
        }
        dirs.extend(running);
        search(dirs).await.unwrap_or_default().1
    }

    async fn is_listening(&self, address: &str) -> bool {
        // Remote devices may answer slowly, so only `adb` itself can tell for them.
        !address.starts_with("127.0.0.1:") || is_open(address).await
    }
}

async fn is_open(address: &str) -> bool {
    let connection = timeout(PORT_CHECK_TIMEOUT, TcpStream::connect(address)).await;
    matches!(connection, Ok(Ok(_)))
}

async fn is_any_running(emulators: &[Emulator]) -> bool {
    let addresses = emulators.iter().map(|emulator| emulator.address.clone());
    let checks: JoinSet<bool> = addresses
        .map(|address| async move { is_open(&address).await })
        .collect();
    checks.join_all().await.contains(&true)
}

/// Starts the server on its own first.
///
/// Otherwise the first real command starts it, and pays for the slow start with its own time
/// limit.
async fn start_server(program: &Path, limit: Duration) {
    let args = ["start-server".to_owned()];
    let failure = match capture(program, &args, limit, MAX_OUTPUT).await {
        Ok(output) if output.succeeded() => return,
        Ok(output) => output.failure(&"start-server").to_string(),
        Err(error) => error.to_string(),
    };
    tracing::warn!(%failure, "the adb server could not be started");
}

/// Lists the programs of known emulators that are running right now.
async fn running_programs(powershell: &Path) -> Vec<PathBuf> {
    const QUERY: &str = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
        Get-Process | Where-Object { $_.Path -match 'MuMu|LDPlayer|BlueStacks' } \
        | Select-Object -ExpandProperty Path -Unique";
    let args = ["-NoProfile", "-NonInteractive", "-Command", QUERY].map(str::to_owned);
    match capture(powershell, &args, PROCESS_QUERY_TIMEOUT, MAX_OUTPUT).await {
        Ok(output) => output
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .collect(),
        Err(error) => {
            tracing::debug!(%error, "running emulators could not be listed");
            Vec::new()
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum CaptureError {
    #[error("the program could not be started: {0}")]
    Start(#[source] io::Error),
    #[error("the output could not be read: {0}")]
    Read(#[source] io::Error),
    #[error("the program did not finish in time")]
    Timeout,
    #[error("the program printed too much")]
    TooMuchOutput,
}

/// Runs a program without a window and returns what it printed.
///
/// The output goes to temporary files instead of pipes. The `adb` server inherits the handles of
/// the command that starts it, so a pipe would stay open after that command is done, and reading
/// it to its end would never finish.
async fn capture(
    program: &Path,
    args: &[String],
    limit: Duration,
    max_output: u64,
) -> Result<AdbOutput, CaptureError> {
    let time_is_up = sleep(limit);
    tokio::pin!(time_is_up);
    let mut stdout = tempfile::tempfile().map_err(CaptureError::Read)?;
    let mut stderr = tempfile::tempfile().map_err(CaptureError::Read)?;
    let mut child = {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(stdout.try_clone().map_err(CaptureError::Read)?)
            .stderr(stderr.try_clone().map_err(CaptureError::Read)?)
            .kill_on_drop(true);
        // The server keeps the folder it was started in busy. That must not be the folder of the
        // application, or its next update fails.
        if let Some(folder) = program.parent().filter(|folder| folder.is_dir()) {
            command.current_dir(folder);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        spawn(&mut command).await.map_err(CaptureError::Start)?
    };

    let mut check = interval(OUTPUT_CHECK_INTERVAL);
    let result = loop {
        let status = tokio::select! {
            status = child.wait() => Some(status),
            () = &mut time_is_up => break Err(CaptureError::Timeout),
            _ = check.tick() => None,
        };
        match printed(&stdout, &stderr) {
            Ok(size) if size > max_output => break Err(CaptureError::TooMuchOutput),
            Ok(_) => {}
            Err(error) => break Err(CaptureError::Read(error)),
        }
        if let Some(status) = status {
            break status.map_err(CaptureError::Read);
        }
    };
    match result {
        Ok(status) => Ok(AdbOutput {
            exit_code: status.code(),
            stdout: read_all(&mut stdout).map_err(CaptureError::Read)?,
            stderr: read_all(&mut stderr).map_err(CaptureError::Read)?,
        }),
        Err(error) => {
            // Reap the process, so that nothing is left behind.
            let _ = timeout(KILL_TIMEOUT, child.kill()).await;
            Err(error)
        }
    }
}

fn printed(stdout: &File, stderr: &File) -> io::Result<u64> {
    Ok(stdout.metadata()?.len() + stderr.metadata()?.len())
}

fn read_all(file: &mut File) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Starts the process, waiting a moment if the program file is still being written.
async fn spawn(command: &mut Command) -> io::Result<Child> {
    const ATTEMPTS: u32 = 5;
    const PAUSE: Duration = Duration::from_millis(20);
    for _ in 1..ATTEMPTS {
        match command.spawn() {
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => sleep(PAUSE).await,
            result => return result,
        }
    }
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::net::TcpListener;

    /// Enough for a busy computer; no test waits for it unless something is wrong.
    const PLENTY: Duration = Duration::from_secs(60);

    /// Writes a small program that stands in for `adb`.
    fn program(folder: &Path, windows: &str, unix: &str) -> PathBuf {
        if cfg!(windows) {
            let path = folder.join("adb.cmd");
            let script = format!("@echo off\n{windows}\n").replace('\n', "\r\n");
            fs::write(&path, script).expect("write script");
            path
        } else {
            let path = folder.join("adb.sh");
            fs::write(&path, format!("#!/bin/sh\n{unix}\n")).expect("write script");
            make_executable(&path);
            path
        }
    }

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        let permissions = fs::Permissions::from_mode(0o755);
        fs::set_permissions(path, permissions).expect("make executable");
    }

    #[cfg(not(unix))]
    fn make_executable(_: &Path) {}

    async fn run(
        program: &Path,
        args: &[&str],
        limit: Duration,
    ) -> Result<AdbOutput, CaptureError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        capture(program, &args, limit, MAX_OUTPUT).await
    }

    /// Checks that no program uses the folder any more. Windows does not remove it before that.
    async fn assert_unused(folder: &Path) {
        let started = Instant::now();
        while let Err(error) = fs::remove_dir_all(folder) {
            assert!(started.elapsed() < PLENTY, "still in use: {error}");
            sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn exit_code_and_both_outputs_are_returned() {
        let root = tempfile::tempdir().expect("tempdir");
        let program = program(
            root.path(),
            "echo out %~1\necho err 1>&2\nexit /b 3",
            "echo \"out $1\"; echo err >&2; exit 3",
        );
        let output = run(&program, &["a b"], PLENTY).await.expect("output");
        assert_eq!(output.exit_code, Some(3));
        assert_eq!(output.stdout.trim(), "out a b");
        assert_eq!(output.stderr.trim(), "err");
    }

    #[tokio::test]
    async fn long_output_is_complete() {
        let root = tempfile::tempdir().expect("tempdir");
        // More than fits into a pipe that nobody reads.
        let text = "x".repeat(2000);
        let program = program(
            root.path(),
            &format!("for /l %%i in (1,1,50) do echo {text} %%i"),
            &format!("i=0; while [ $i -lt 50 ]; do i=$((i+1)); echo \"{text} $i\"; done"),
        );
        let output = run(&program, &[], PLENTY).await.expect("output");
        assert_eq!(output.stdout.lines().count(), 50);
        let last = output.stdout.lines().last();
        assert_eq!(last, Some(format!("{text} 50").as_str()));
    }

    #[tokio::test]
    async fn hanging_program_is_stopped() {
        let root = tempfile::tempdir().expect("tempdir");
        let program = program(root.path(), ":again\ngoto again", "while :; do :; done");
        let result = run(&program, &[], Duration::from_millis(300)).await;
        assert!(matches!(result, Err(CaptureError::Timeout)), "{result:?}");
        assert_unused(root.path()).await;
    }

    #[tokio::test]
    async fn endless_output_is_stopped() {
        let root = tempfile::tempdir().expect("tempdir");
        let program = program(
            root.path(),
            "for /l %%i in (1,0,2) do echo 0123456789",
            "while :; do echo 0123456789; done",
        );
        let result = capture(&program, &[], PLENTY, 1000).await;
        assert!(
            matches!(result, Err(CaptureError::TooMuchOutput)),
            "{result:?}"
        );
        assert_unused(root.path()).await;
    }

    #[tokio::test]
    async fn server_that_keeps_the_output_open_does_not_delay_the_answer() {
        let root = tempfile::tempdir().expect("tempdir");
        // The server does not use the folder, and runs until the test has removed it, but in no
        // case forever.
        let program = program(
            root.path(),
            "if \"%~1\"==\"server\" goto server\n\
             cd /d %SystemRoot%\n\
             start /b \"\" cmd /c \"%~f0\" server\n\
             echo started\n\
             exit /b\n\
             :server\n\
             for /l %%i in (1,1,90) do if exist \"%~f0\" ping -n 2 127.0.0.1 >nul",
            "cd /\n\
             for i in $(seq 90); do [ -e \"$0\" ] && sleep 1; done &\n\
             echo started",
        );
        let output = run(&program, &[], PLENTY).await.expect("output");
        assert_eq!(output.stdout.trim(), "started");
        assert_eq!(output.exit_code, Some(0));
        assert_unused(root.path()).await;
    }

    /// Writes a program that answers with one line for each start of the server so far.
    fn counting_program(folder: &Path) -> PathBuf {
        program(
            folder,
            "if \"%~1\"==\"start-server\" echo started>>\"%~dp0starts.txt\"\n\
             type \"%~dp0starts.txt\"",
            "file=\"$(dirname \"$0\")/starts.txt\"\n\
             if [ \"$1\" = start-server ]; then echo started >> \"$file\"; fi\n\
             cat \"$file\"",
        )
    }

    async fn count_starts(adb: &SystemAdb) -> Result<usize, AdbError> {
        let output = adb.run(&AdbCommand::new(["devices"], PLENTY)).await?;
        assert!(output.succeeded(), "{output:?}");
        Ok(output.stdout.lines().count())
    }

    fn system_adb(program: &Path) -> SystemAdb {
        let search = AdbSearch::from_vars(|_| None).with_program(program);
        SystemAdb {
            start_limit: PLENTY,
            ..SystemAdb::new(search)
        }
    }

    #[tokio::test]
    async fn server_is_started_once_before_the_first_command() {
        let root = tempfile::tempdir().expect("tempdir");
        let program = counting_program(root.path());
        let adb = system_adb(&program);
        assert_eq!(adb.program(), None);
        let (first, second) = tokio::join!(count_starts(&adb), count_starts(&adb));
        assert_eq!((first.expect("first"), second.expect("second")), (1, 1));
        assert_eq!(count_starts(&adb).await.expect("third"), 1);
        assert_eq!(adb.program().expect("program").path, program);
    }

    #[tokio::test]
    async fn missing_program_is_found_once_it_is_installed() {
        let root = tempfile::tempdir().expect("tempdir");
        let program = counting_program(root.path());
        let adb = system_adb(&program);
        assert_eq!(count_starts(&adb).await.expect("installed"), 1);

        fs::remove_file(&program).expect("remove program");
        let missing = count_starts(&adb).await;
        assert!(matches!(missing, Err(AdbError::ConfiguredNotFound(_))));
        assert_eq!(adb.program(), None);

        // The new version may need another server.
        counting_program(root.path());
        assert_eq!(count_starts(&adb).await.expect("installed again"), 2);
    }

    #[tokio::test]
    async fn file_that_is_not_a_program_is_reported() {
        let root = tempfile::tempdir().expect("tempdir");
        let file = root.path().join("notes.txt");
        fs::write(&file, b"not a program").expect("write file");
        let adb = system_adb(&file);
        let result = adb.run(&AdbCommand::new(["devices"], PLENTY)).await;
        assert!(matches!(result, Err(AdbError::Start(_))), "{result:?}");
    }

    #[tokio::test]
    async fn only_local_ports_are_checked_before_connecting() {
        let adb = system_adb(Path::new("adb"));
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address").to_string();
        assert!(adb.is_listening(&address).await);
        drop(listener);
        assert!(!adb.is_listening(&address).await);
        assert!(adb.is_listening("device.test:5555").await);
    }
}
