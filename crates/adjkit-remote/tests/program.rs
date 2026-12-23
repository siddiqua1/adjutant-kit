//! Runs the program like someone would who sets up a server.

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

use adjkit_release::{PublicKey, SigningKey};
use serde_json::{Value, json};

fn program() -> Command {
    Command::new(env!("CARGO_BIN_EXE_adjkit-remote"))
}

fn run(args: &[&Path]) -> Output {
    program().args(args).output().expect("run")
}

/// Ends the program together with the test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_server_can_be_set_up_from_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = |name: &str| dir.path().join(name);
    let key = path("key");
    let output = run(&["keygen".as_ref(), &key]);
    assert!(output.status.success());
    let secret = fs::read_to_string(&key).expect("read");
    let printed = String::from_utf8(output.stdout).expect("text");
    let public_key = SigningKey::from_base64(&secret).expect("key").public_key();
    assert_eq!(printed.parse::<PublicKey>().expect("key"), public_key);
    let output = run(&["keygen".as_ref(), &key]);
    assert!(!output.status.success(), "a key is never overwritten");
    assert_eq!(fs::read_to_string(&key).expect("read"), secret);

    let folder = path("folder");
    fs::create_dir(&folder).expect("create");
    fs::write(folder.join("data.txt"), "data").expect("write");
    let output = run(&["pack".as_ref(), &folder, &path("data-1.pack")]);
    let artifact: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(artifact["file_name"], "data-1.pack");
    assert_eq!(
        artifact["size_bytes"],
        fs::metadata(path("data-1.pack")).expect("size").len()
    );

    let app = json!({ "signing_key": { "file": key }, "admin_token": { "env": "TEST_TOKEN" } });
    let config = json!({
        "listen": "127.0.0.1:0", "data_dir": path("data"), "apps": { "sample-app": app }
    });
    fs::write(path("config.json"), config.to_string()).expect("write");
    let serve = || {
        let mut command = program();
        command.arg("serve").arg(path("config.json"));
        command.env_remove("RUST_LOG").env_remove("TEST_TOKEN");
        command
    };
    let output = serve().output().expect("run");
    let error = String::from_utf8(output.stderr).expect("text");
    assert!(!output.status.success());
    assert!(error.contains("apps.sample-app.admin_token"), "{error}");

    let token = "a-token-with-at-least-32-characters";
    let mut command = serve();
    command.env("TEST_TOKEN", token).stderr(Stdio::piped());
    let mut running = Running(command.spawn().expect("start"));
    let stderr = running.0.stderr.take().expect("log");
    let mut lines = BufReader::new(stderr)
        .lines()
        .map(|line| line.expect("text"));
    let line = lines.find(|line| line.contains("address=")).expect("ready");
    let (_, address) = line.split_once("address=").expect("address");
    let address = address.split(' ').next().unwrap_or_default();
    let address: SocketAddr = address.parse().expect("address");

    let mut stream = TcpStream::connect(address).expect("connect");
    let request = format!(
        "PUT /v1/apps/sample-app/admin/files/a HTTP/1.1\r\nhost: localhost\r\n\
         authorization: Bearer {token}\r\ncontent-length: 1\r\nconnection: close\r\n\r\na"
    );
    stream.write_all(request.as_bytes()).expect("send");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("read");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

    drop(running);
    let log: Vec<String> = lines.collect();
    assert!(
        log.iter().any(|line| line.contains("received a file")),
        "{log:?}"
    );
    assert!(!log.concat().contains(token), "{log:?}");
}
