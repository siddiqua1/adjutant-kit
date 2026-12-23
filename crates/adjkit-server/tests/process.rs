//! Runs an application in processes of its own, from the first start to the end.

use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use adjkit_core::{AppIdentity, BuildInfo};
use adjkit_obs::logging::log_dir;
use adjkit_server::{HostConfig, Site, StopReason, run};
use reqwest::Client;
use serde_json::Value;

const PORT: &str = "ADJKIT_TEST_PORT";
const DATA_DIR: &str = "ADJKIT_TEST_DATA_DIR";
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
    config.options.data_dir = Some(dir.into());
    let code = run(config, async |host| {
        // If the other test fails, nobody else ends this process.
        let (stop, stopping) = (host.clone(), host.tasks.token());
        host.tasks.spawn("end", async move {
            let end = tokio::time::sleep(PATIENCE * 5);
            if stopping.run_until_cancelled(end).await.is_some() {
                stop.request_stop(StopReason::Exit);
            }
        });
        Ok(Site::new())
    });
    let success = ExitCode::SUCCESS;
    assert_eq!(format!("{code:?}"), format!("{success:?}"));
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

#[tokio::test]
async fn an_application_starts_once_restarts_and_ends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|port| port.local_addr());
    let address = free.expect("free port");
    let start = || {
        let mut command = Command::new(std::env::current_exe().expect("test program"));
        command
            .args(["--exact", "child", "--nocapture"])
            .env(PORT, address.port().to_string())
            .env(DATA_DIR, dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    };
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
