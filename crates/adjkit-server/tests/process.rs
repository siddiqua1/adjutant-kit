//! Runs an application in processes of its own, from the first start to the end.

use std::fs::{self, File};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use adjkit_core::{AppIdentity, BuildInfo};
use adjkit_obs::logging::log_dir;
use adjkit_server::{Host, HostConfig, Site, StopReason, run};
use reqwest::Client;
use serde_json::Value;
use tempfile::TempDir;

const PORT: &str = "ADJKIT_TEST_PORT";
const DATA_DIR: &str = "ADJKIT_TEST_DATA_DIR";
/// What the application does, apart from answering requests. See [`act`].
const ACT: &str = "ADJKIT_TEST_ACT";
/// For every step, and enough for a busy computer.
const PATIENCE: Duration = Duration::from_secs(120);

/// The application. Does nothing unless the other test started this process.
#[test]
fn child() {
    let (Some(port), Some(dir)) = (std::env::var_os(PORT), std::env::var_os(DATA_DIR)) else {
        return;
    };
    let port = port.to_str().expect("text").parse().expect("a number");
    let build = BuildInfo::from_parts("1.2.3", "unknown", "unknown", "debug", None);
    let app = AppIdentity::new("sample-app", "Sample App");
    let mut config = HostConfig::new(app, build, port);
    config.options.data_dir = Some(dir.clone().into());
    let what = std::env::var(ACT).unwrap_or_default();
    config.shutdown_time = match &*what {
        "never clean up" | "block the start" => Duration::from_millis(100),
        _ => PATIENCE * 5,
    };
    let code = run(config, async |host| {
        // If the other test fails, nobody else ends this process.
        let (stop, stopping) = (host.clone(), host.tasks.token());
        host.tasks.spawn("end", async move {
            let end = tokio::time::sleep(PATIENCE * 5);
            if stopping.run_until_cancelled(end).await.is_some() {
                stop.request_stop(StopReason::Exit);
            }
        });
        act(&what, &host, dir.as_ref()).await;
        Ok(Site::new())
    });
    let success = ExitCode::SUCCESS;
    assert_eq!(format!("{code:?}"), format!("{success:?}"));
}

/// Both sides talk through empty files in the data folder.
fn say(dir: &Path, word: &str) {
    File::create(dir.join(word)).expect("file");
}

async fn hear(dir: &Path, word: &str) {
    let start = Instant::now();
    while !dir.join(word).exists() {
        assert!(start.elapsed() < PATIENCE, "nobody said `{word}`");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn act(what: &str, host: &Host, dir: &Path) {
    let (stop, dir) = (host.tasks.token(), dir.to_owned());
    match what {
        "clean up" | "clean up during the start" => {
            let folder = dir.clone();
            host.tasks.spawn("clean-up", async move {
                stop.cancelled().await;
                say(&folder, "cleaning-up");
                hear(&folder, "go-on").await;
                say(&folder, "clean");
            });
            if what == "clean up during the start" {
                say(&dir, "starting");
                hear(&dir, "end-of-start").await;
            }
        }
        "never clean up" => host.tasks.spawn("stubborn", std::future::pending()),
        "block the start" => {
            say(&dir, "starting");
            std::thread::sleep(PATIENCE * 5);
        }
        _ => {}
    }
}

/// Waits until `check` returns something.
async fn wait_for<T>(check: impl AsyncFn() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(start.elapsed() < PATIENCE, "nothing happened");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An application in a process and a console window of its own.
struct App {
    process: Child,
    address: SocketAddr,
    dir: TempDir,
}

impl App {
    fn start(what: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|port| port.local_addr());
        let address = free.expect("free port");
        let output = File::create(dir.path().join("output")).expect("file");
        let process = command(address, &dir)
            .env(ACT, what)
            .stderr(output.try_clone().expect("file"))
            .stdout(output)
            .spawn()
            .expect("started");
        Self {
            process,
            address,
            dir,
        }
    }

    async fn run_id(&self) -> Option<String> {
        let url = format!("http://{}/api/system/health", self.address);
        let health: Value = reqwest::get(url).await.ok()?.json().await.ok()?;
        Some(health["run_id"].as_str()?.to_owned())
    }

    async fn hear(&self, word: &str) {
        hear(self.dir.path(), word).await;
    }

    fn say(&self, word: &str) {
        say(self.dir.path(), word);
    }

    fn did_say(&self, word: &str) -> bool {
        self.dir.path().join(word).exists()
    }

    /// Returns what a person sees in the window.
    fn output(&self) -> String {
        fs::read_to_string(self.dir.path().join("output")).expect("output")
    }

    /// Waits until one line in the window contains all of this.
    async fn sees(&self, words: &[&str]) {
        let start = Instant::now();
        while !has_line(&self.output(), words) {
            assert!(start.elapsed() < PATIENCE, "nobody saw {words:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn log(&self) -> String {
        let files = fs::read_dir(log_dir(self.dir.path())).expect("log folder");
        let paths = files.map(|file| file.expect("file").path());
        paths
            .map(|path| fs::read_to_string(path).expect("log"))
            .collect()
    }

    async fn end(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.process.try_wait().expect("status") {
                return status;
            }
            assert!(start.elapsed() < PATIENCE, "still running");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Does what the keys do. Only the person at the keyboard can press Ctrl+C in another window,
    /// but Windows treats Ctrl+Break the same way. The function for that needs unsafe code in Rust.
    #[cfg(windows)]
    fn press_ctrl_c(&self, times: u32) {
        const SCRIPT: &str = r#"
            $console = Add-Type -PassThru -Namespace Test -Name Console -MemberDefinition '
                [DllImport("kernel32.dll")] public static extern bool FreeConsole();
                [DllImport("kernel32.dll")] public static extern bool AttachConsole(uint process);
                [DllImport("kernel32.dll")]
                public static extern bool GenerateConsoleCtrlEvent(uint type, uint group);'
            [void] $console::FreeConsole()
            if (-not $console::AttachConsole($env:TEST_PROCESS)) { exit 2 }
            foreach ($time in 1..$env:TEST_TIMES) {
                if (-not $console::GenerateConsoleCtrlEvent(1, $env:TEST_PROCESS)) { exit 3 }
                Start-Sleep -Milliseconds 50
            }"#;
        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("TEST_PROCESS", self.process.id().to_string())
            .env("TEST_TIMES", times.to_string())
            .status()
            .expect("PowerShell");
        assert!(status.success(), "the application is gone: {status}");
    }

    #[cfg(unix)]
    fn press_ctrl_c(&self, times: u32) {
        for _ in 0..times {
            let status = Command::new("sh")
                .args(["-c", "kill -INT $0", &self.process.id().to_string()])
                .status()
                .expect("shell");
            assert!(status.success(), "the application is gone: {status}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Has ended already, unless the test failed.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn has_line(text: &str, words: &[&str]) -> bool {
    text.lines()
        .any(|line| words.iter().all(|word| line.contains(word)))
}

fn command(address: SocketAddr, dir: &TempDir) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test program"));
    command
        .args(["--exact", "child", "--nocapture"])
        .env(PORT, address.port().to_string())
        .env(DATA_DIR, dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    command
}

#[tokio::test]
async fn an_application_starts_once_restarts_and_ends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|port| port.local_addr());
    let address = free.expect("free port");
    let start = || command(address, &dir);
    let client = Client::new();
    let run_id = async || -> Option<String> {
        let url = format!("http://{address}/api/system/health");
        let health: Value = client.get(url).send().await.ok()?.json().await.ok()?;
        Some(health["run_id"].as_str()?.to_owned())
    };
    let post = async |action: &str| {
        let url = format!("http://{address}/api/system/{action}");
        let response = client.post(url).send().await.expect("response");
        assert_eq!(response.status(), 202);
    };

    let mut first = start().spawn().expect("started");
    let first_run = wait_for(&run_id).await;

    let second = start().stdout(Stdio::piped()).output().expect("started");
    let output = String::from_utf8_lossy(&second.stdout);
    let hint = format!("Sample App is already running at http://{address}");
    assert!(
        second.status.success() && output.contains(&hint),
        "{output}"
    );
    assert_eq!(run_id().await.as_ref(), Some(&first_run));

    post("restart").await;
    let second_run = wait_for(async || run_id().await.filter(|run| *run != first_run)).await;
    assert_eq!(run_id().await, Some(second_run));

    post("exit").await;
    wait_for(async || TcpStream::connect(address).is_err().then_some(())).await;
    assert!(first.wait().expect("ended").success());

    let mut log = String::new();
    for entry in std::fs::read_dir(log_dir(dir.path())).expect("log folder") {
        log += &std::fs::read_to_string(entry.expect("entry").path()).expect("log");
    }
    for reason in ["Restart", "Exit"] {
        let line = format!("\"reason\":\"{reason}\"");
        assert_eq!(log.matches(&line).count(), 1, "{log}");
    }
}

#[tokio::test]
async fn pressing_ctrl_c_again_does_not_cut_off_the_clean_up() {
    let mut app = App::start("clean up");
    wait_for(async || app.run_id().await).await;
    app.press_ctrl_c(1);
    app.hear("cleaning-up").await;

    app.press_ctrl_c(10);
    app.sees(&["Sample App is ending, please wait", "clean-up"])
        .await;
    app.say("go-on");
    let status = app.end().await;
    assert!(status.success(), "{status}");
    assert!(app.did_say("clean"));
}

#[tokio::test]
async fn ctrl_c_during_the_start_cleans_up_what_was_started() {
    let mut app = App::start("clean up during the start");
    app.hear("starting").await;
    app.press_ctrl_c(2);
    // The rest of the start does not hold this up.
    app.hear("cleaning-up").await;
    app.say("go-on");
    app.hear("clean").await;
    app.say("end-of-start");
    let status = app.end().await;
    assert!(status.success(), "{status}");
    let output = app.output();
    assert!(!output.contains("is running at"), "{output}");
}

#[tokio::test]
async fn after_ctrl_c_during_a_restart_nothing_starts_again() {
    let mut app = App::start("clean up");
    wait_for(async || app.run_id().await).await;
    let restart = format!("http://{}/api/system/restart", app.address);
    let response = Client::new().post(restart).send().await.expect("response");
    assert_eq!(response.status(), 202);
    app.hear("cleaning-up").await;
    app.press_ctrl_c(1);
    app.sees(&["Sample App is ending, please wait"]).await;
    app.say("go-on");
    let status = app.end().await;
    assert!(status.success(), "{status}");
    let log = app.log();
    let reason = "somebody wants the application to end";
    assert_eq!(log.matches(reason).count(), 1, "{log}");

    // A new process would answer soon.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(app.run_id().await, None);
}

#[tokio::test]
async fn a_task_that_does_not_clean_up_in_time_is_named() {
    let mut app = App::start("never clean up");
    wait_for(async || app.run_id().await).await;
    app.press_ctrl_c(1);
    let status = app.end().await;
    assert!(!status.success(), "{status}");
    let log = app.log();
    assert!(
        has_line(&log, &["did not stop in time", "stubborn"]),
        "{log}"
    );
}

#[tokio::test]
async fn ctrl_c_also_ends_an_application_that_hangs() {
    let mut app = App::start("block the start");
    app.hear("starting").await;
    app.press_ctrl_c(1);
    let status = app.end().await;
    assert_eq!(status.code(), Some(1));
    // This does not wait for the log file, only for the window.
    let output = app.output();
    assert!(output.contains("blocks its end"), "{output}");
}
