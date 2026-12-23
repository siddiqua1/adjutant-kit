//! Replaces a running application with a newer version, with real files and processes.
//!
//! The application is this test program. A copy with a version at its end stands for a release.

#![cfg(feature = "updates")]

use std::fs;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use adjkit_core::time::utc_now_rfc3339;
use adjkit_core::{AppIdentity, BuildInfo};
use adjkit_release::{Artifact, Checksum, ReleaseManifest, SigningKey, current_platform};
use adjkit_server::{HostConfig, Site, StopReason, UpdateSource, run};
use axum::body::Bytes;
use axum::routing::get;
use axum::{Json, Router};
use reqwest::Client;
use serde_json::Value;

const PORT: &str = "ADJKIT_TEST_PORT";
const DATA_DIR: &str = "ADJKIT_TEST_DATA_DIR";
const SERVER: &str = "ADJKIT_TEST_SERVER";
const PUBLIC_KEY: &str = "ADJKIT_TEST_PUBLIC_KEY";
/// For every step. Windows checks a new program before it starts, and a busy computer takes half a
/// minute for that.
const PATIENCE: Duration = Duration::from_secs(120);
/// Windows takes two seconds to say that nothing listens on a port.
const CONNECT_TIME: Duration = Duration::from_millis(200);
const VERSION_MARK: &[u8] = b"\nversion of this copy: ";

/// Returns the test program as an application with this version.
fn program(version: &str) -> Vec<u8> {
    let program = std::env::current_exe().expect("test program");
    let mut program = fs::read(program).expect("read");
    program.extend_from_slice(VERSION_MARK);
    program.extend_from_slice(version.as_bytes());
    program
}

/// Reads the version that [`program`] wrote.
fn version(program: &Path) -> Option<String> {
    let program = fs::read(program).ok()?;
    let start = program.len().checked_sub(VERSION_MARK.len() + 5)?;
    let version = program[start..].strip_prefix(VERSION_MARK)?;
    String::from_utf8(version.to_vec()).ok()
}

/// The application. Does nothing unless the other test started this process.
#[test]
fn child() {
    let Some(server) = std::env::var_os(SERVER) else {
        return;
    };
    let text = |name| std::env::var(name).expect("text");
    let program = std::env::current_exe().expect("this program");
    let version = version(&program).expect("a copy with a version");
    let build = BuildInfo::from_parts(&version, "unknown", "unknown", "debug", None);
    let app = AppIdentity::new("sample-app", "Sample App");
    let mut config = HostConfig::new(app, build, text(PORT).parse().expect("a number"));
    config.options.data_dir = Some(text(DATA_DIR).into());
    let key = text(PUBLIC_KEY).parse().expect("a key");
    config.updates = Some(UpdateSource::new(server.to_str().expect("text"), [key]));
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

/// Starts a release server that offers version 2.0.0, and returns its address and public key.
async fn release_server() -> (String, String) {
    let file = Bytes::from(program("2.0.0"));
    let artifact = Artifact::new("sample-app-2.0.0", &Checksum::of_bytes(&file));
    let mut manifest = ReleaseManifest::new("sample-app", "2.0.0", utc_now_rfc3339());
    manifest.downloads.insert(current_platform(), artifact);
    let key = SigningKey::generate().and_then(|key| SigningKey::from_base64(&key));
    let key = key.expect("a key");
    let signed = key.sign(&manifest).expect("a valid manifest");
    let app = Router::new()
        .route("/manifest.json", get(async || Json(signed)))
        .route("/packs/sample-app-2.0.0", get(async || file));
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
    let listener = listener.expect("free port");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async {
        let routes = Router::new().nest("/v1/apps/sample-app", app);
        axum::serve(listener, routes).await
    });
    (format!("http://{address}"), key.public_key().to_string())
}

#[tokio::test]
async fn a_new_version_replaces_the_running_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let installed = dir
        .path()
        .join(format!("sample-app{}", std::env::consts::EXE_SUFFIX));
    fs::copy(std::env::current_exe().expect("test program"), &installed).expect("copy");
    fs::write(&installed, program("1.0.0")).expect("write");
    let backup = dir
        .path()
        .join(format!("sample-app{}.old", std::env::consts::EXE_SUFFIX));
    let (server, public_key) = release_server().await;
    let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|port| port.local_addr());
    let address = free.expect("free port");

    let client = Client::builder().connect_timeout(CONNECT_TIME).build();
    let client = client.expect("client");
    let read = async |path: &str| -> Option<Value> {
        let url = format!("http://{address}/api/system/{path}");
        client.get(url).send().await.ok()?.json().await.ok()
    };
    let post = async |path: &str| {
        let url = format!("http://{address}/api/system/{path}");
        let response = client.post(url).send().await.expect("response");
        assert_eq!(response.status(), 202, "{path}");
    };
    let runs_version = async |version: &str| {
        let is_right = |health: &Value| health["build"]["version"] == version;
        read("health").await.filter(is_right).map(drop)
    };

    let mut first = Command::new(&installed)
        .args(["--exact", "child", "--nocapture"])
        .env(PORT, address.port().to_string())
        .env(DATA_DIR, dir.path().join("data"))
        .env(SERVER, server)
        .env(PUBLIC_KEY, public_key)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("started");
    wait_for(async || runs_version("1.0.0").await).await;

    post("tasks/update-check/run").await;
    let is_offered = |status: &Value| status["release"]["update_available"] == true;
    let status = wait_for(async || read("update").await.filter(is_offered)).await;
    assert_eq!(status["core_version"], "1.0.0");
    assert_eq!(status["release"]["core_version"], "2.0.0");

    post("update/install").await;
    wait_for(async || runs_version("2.0.0").await).await;
    assert_eq!(version(&installed).as_deref(), Some("2.0.0"));

    // The first check of the new version removes the old one, which is not running any more.
    if cfg!(windows) {
        // Elsewhere the new version continues in the same process.
        assert!(first.wait().expect("ended").success());
    }
    post("tasks/update-check/run").await;
    wait_for(async || (!backup.exists()).then_some(())).await;
    let is_current = |status: &Value| status["release"]["update_available"] == false;
    wait_for(async || read("update").await.filter(is_current)).await;

    post("exit").await;
    let is_listening = || TcpStream::connect_timeout(&address, CONNECT_TIME).is_ok();
    wait_for(async || (!is_listening()).then_some(())).await;
    assert!(first.wait().expect("ended").success());
    // Windows only deletes a program that has ended. Otherwise, it would stay in the temporary
    // folder forever.
    wait_for(async || fs::remove_file(&installed).ok()).await;
}
