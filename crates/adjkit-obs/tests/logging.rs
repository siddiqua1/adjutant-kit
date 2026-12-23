//! Sets up logging for real, which works once per process. So the test starts itself again.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use adjkit_obs::logging::{LogConfig, init_logging, log_dir};
use serde_json::Value;

const DATA_DIR: &str = "ADJKIT_TEST_DATA_DIR";
const THREADS: usize = 8;
const LINES: usize = 500;

/// Does nothing unless the other test started this process.
#[test]
fn child() {
    let Some(data_dir) = std::env::var_os(DATA_DIR).map(PathBuf::from) else {
        return;
    };
    let config = LogConfig::new("sample-app", "off,logging=info,panic=info");
    let guard = init_logging(&data_dir, &config);
    // Everything is already set up, so this changes nothing.
    drop(init_logging(&data_dir, &config));

    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            scope.spawn(move || {
                for line in 0..LINES {
                    tracing::info!(thread, line, token = "hunter2", "saved");
                }
            });
        }
    });
    let crash = std::thread::Builder::new()
        .name("worker-7".to_owned())
        .spawn(|| panic!("cannot open C:\\Users\\acct-alpha\\x with token=hunter2"));
    crash.expect("spawn").join().expect_err("the thread panics");
    guard.filter().set("off").expect("valid filter");
    tracing::info!("not logged");
}

fn read_logs(data_dir: &Path) -> String {
    let mut text = String::new();
    for entry in fs::read_dir(log_dir(data_dir)).expect("log folder") {
        text += &fs::read_to_string(entry.expect("entry").path()).expect("read");
    }
    text
}

#[test]
fn many_threads_and_a_panic_leave_clean_logs() {
    let data_dir = tempfile::tempdir().expect("tempdir");
    let output = Command::new(std::env::current_exe().expect("path of this test"))
        .args(["child", "--exact", "--nocapture"])
        .env(DATA_DIR, data_dir.path())
        .env_remove("RUST_LOG")
        .output()
        .expect("run this test again");
    let stderr = String::from_utf8(output.stderr).expect("text");
    let file = read_logs(data_dir.path());
    assert!(output.status.success(), "{stderr}");
    for text in [&stderr, &file] {
        assert!(!text.contains("hunter2") && !text.contains("acct-alpha"));
        assert_eq!(text.lines().count(), THREADS * LINES + 1);
    }

    let events: Vec<Value> = file
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect();
    let panic = events.last().expect("events");
    assert_eq!(panic["level"], "ERROR");
    assert_eq!(panic["target"], "panic");
    assert_eq!(panic["fields"]["thread"], "worker-7");
    let location = panic["fields"]["location"].as_str().expect("location");
    assert!(location.contains("logging.rs"), "{location}");
    let message = panic["fields"]["message"].as_str().expect("message");
    assert!(message.starts_with("cannot open <HOME>"), "{message}");
}
