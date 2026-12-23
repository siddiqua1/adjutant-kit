//! Publishes releases on a real server and installs them with the real clients.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use adjkit_core::random_id;
use adjkit_core::time::utc_today;
use adjkit_obs::TelemetryEvent;
use adjkit_obs::telemetry::{TelemetryUploader, UploadOutcome};
use adjkit_release::client::{EnabledPlugin, UpdateError, Updater, UpdaterConfig};
use adjkit_release::{
    PackStore, Program, PublicKey, ReleaseError, SigningKey, current_platform, pack_folder,
};
use adjkit_remote::{RemoteConfig, router, serve};
use axum::Router;
use axum::routing::get;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "a-token-with-at-least-32-characters";

/// Runs routes on a free port.
struct Server {
    url: String,
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl Server {
    async fn start(router: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let stop = CancellationToken::new();
        let task = tokio::spawn(serve(listener, router, stop.clone()));
        Self { url, stop, task }
    }

    async fn end(self) {
        self.stop.cancel();
        self.task.await.expect("no panic").expect("no error");
    }
}

/// Publishes releases of `sample-app`, like a script would.
struct Publisher {
    client: reqwest::Client,
    admin_url: String,
}

impl Publisher {
    fn new(server: &Server) -> Self {
        let client = reqwest::Client::builder().no_proxy().build();
        Self {
            client: client.expect("client"),
            admin_url: format!("{}/v1/apps/sample-app/admin", server.url),
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Value {
        let response = request.bearer_auth(TOKEN).send().await.expect("send");
        let status = response.status();
        let answer = response.json().await.expect("JSON");
        assert!(status.is_success(), "{status}: {answer}");
        answer
    }

    async fn upload(&self, name: &str, content: Vec<u8>) -> Value {
        let url = format!("{}/files/{name}", self.admin_url);
        self.send(self.client.put(url).body(content)).await
    }

    /// Publishes an application and its data, both with the given content.
    async fn publish(&self, version: &str, content: &str) {
        let app = self.upload(&format!("app-{version}"), content.into()).await;
        let mut pack = self.upload(&format!("data-{version}"), pack(content)).await;
        pack["version"] = json!(version);
        let change = json!({
            "core_version": version,
            "downloads": { current_platform(): app },
            "plugins": {
                "example-plugin": { "version": version, "data_packs": { "default": pack } }
            }
        });
        let url = format!("{}/publish", self.admin_url);
        self.send(self.client.post(url).json(&change)).await;
    }
}

/// Packs a folder with one file.
fn pack(content: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().expect("tempdir");
    let folder = dir.path().join("data");
    fs::create_dir(&folder).expect("create");
    fs::write(folder.join("data.txt"), content).expect("write");
    let archive = dir.path().join("data.pack");
    pack_folder(&folder, &archive).expect("pack");
    fs::read(archive).expect("read")
}

/// A file that takes the place of the executable. Nothing is ever started.
#[derive(Debug)]
struct FakeProgram(PathBuf);

impl Program for FakeProgram {
    fn path(&self) -> io::Result<PathBuf> {
        Ok(self.0.clone())
    }

    fn start(&self, _: &Path, _: &[OsString]) -> io::Result<()> {
        Err(io::Error::other("not in a test"))
    }
}

/// An application on somebody's computer.
struct Installation {
    dir: TempDir,
    packs: PackStore,
    updater: Updater,
}

impl Installation {
    fn new(app_id: &str, server: &Server, key: PublicKey) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let executable = dir.path().join("app");
        fs::write(&executable, "first").expect("write");
        let packs = PackStore::open(dir.path().join("packs"));
        let config = UpdaterConfig {
            program: Arc::new(FakeProgram(executable)),
            ..UpdaterConfig::new(app_id, "1.0.0", dir.path()).with_server(&server.url, [key])
        };
        let updater = Updater::new(config, packs.clone()).expect("valid");
        let plugin = "example-plugin".parse().expect("valid id");
        updater.set_plugins([EnabledPlugin::new(plugin, "1.0.0").with_region("default")]);
        Self {
            dir,
            packs,
            updater,
        }
    }

    async fn check(&self) -> Result<(), UpdateError> {
        self.updater.check(&CancellationToken::new()).await
    }

    async fn install(&self) -> Result<String, UpdateError> {
        let stop = CancellationToken::new();
        self.updater.install_update(&stop, |_| {}).await
    }

    /// Returns the content of the executable and of the data.
    fn content(&self) -> (String, Option<String>) {
        let executable = fs::read_to_string(self.dir.path().join("app")).expect("read");
        let plugin = "example-plugin".parse().expect("valid id");
        let pack = self.packs.current(&plugin, "default");
        let data = pack.map(|pack| fs::read_to_string(pack.dir.join("data.txt")).expect("read"));
        (executable, data)
    }
}

#[tokio::test]
async fn a_release_gets_from_the_server_to_the_application() {
    let dir = tempfile::tempdir().expect("tempdir");
    let secret = SigningKey::generate().expect("generate");
    let key = SigningKey::from_base64(&secret).expect("read").public_key();
    let (key_path, token_path) = (dir.path().join("key"), dir.path().join("token"));
    fs::write(&key_path, secret).expect("write");
    fs::write(&token_path, TOKEN).expect("write");
    let app = json!({
        "signing_key": { "file": key_path },
        "admin_token": { "file": token_path },
        "telemetry": { "events": { "started": { "count": "integer" } } }
    });
    let config = json!({
        "data_dir": dir.path().join("data"), "apps": { "sample-app": app }
    });
    let config: RemoteConfig = serde_json::from_value(config).expect("valid");
    let server = Server::start(router(&config).expect("router")).await;
    let publisher = Publisher::new(&server);
    let installation = Installation::new("sample-app", &server, key);

    // Data arrives with the check, the application only when someone wants it.
    publisher.publish("1.1.0", "second").await;
    installation.check().await.expect("check");
    let status = installation.updater.status();
    assert!(status.release.expect("known").update_available);
    let data = Some("second".to_owned());
    assert_eq!(installation.content(), ("first".to_owned(), data.clone()));
    assert_eq!(installation.install().await.expect("install"), "1.1.0");
    assert_eq!(installation.content(), ("second".to_owned(), data));

    // Someone gets into the server and changes the files, but does not have the key.
    let other = Installation::new("sample-app", &server, key);
    publisher.publish("1.2.0", "third").await;
    let files = config.data_dir.join("sample-app").join("files");
    fs::write(files.join("app-1.2.0"), "THIRD").expect("write");
    fs::write(files.join("data-1.2.0"), pack("THIRD")).expect("write");
    let refused = |error: UpdateError| {
        let expected = matches!(
            error,
            UpdateError::Release(ReleaseError::WrongChecksum | ReleaseError::WrongSize { .. })
        );
        assert!(expected, "{error}");
    };
    refused(other.check().await.unwrap_err());
    refused(other.install().await.unwrap_err());
    assert_eq!(other.content(), ("first".to_owned(), None));

    // Someone answers another application with this release, which has a valid signature.
    let manifest = format!("{}/v1/apps/sample-app/manifest.json", server.url);
    let signed = publisher.client.get(manifest).send().await.expect("send");
    let signed = signed.text().await.expect("text");
    let route = "/v1/apps/other-app/manifest.json";
    let imposter = Server::start(Router::new().route(route, get(async || signed))).await;
    let other_app = Installation::new("other-app", &imposter, key);
    for error in [
        other_app.check().await.unwrap_err(),
        other_app.install().await.unwrap_err(),
    ] {
        assert!(
            matches!(&error, UpdateError::Release(ReleaseError::WrongApp(app)) if app == "sample-app"),
            "{error}"
        );
    }
    assert_eq!(other_app.content(), ("first".to_owned(), None));
    imposter.end().await;
    server.end().await;
}

#[tokio::test]
async fn events_get_from_the_application_to_the_server() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = json!({
        "data_dir": dir.path(),
        "apps": {
            "sample-app": { "telemetry": { "events": { "started": { "count": "integer" } } } }
        }
    });
    let config: RemoteConfig = serde_json::from_value(config).expect("valid");
    let server = Server::start(router(&config).expect("router")).await;
    let event = |count: Value| TelemetryEvent {
        schema_version: 1,
        event_id: random_id(),
        run_id: random_id(),
        observed_day: utc_today(),
        app_id: "sample-app".to_owned(),
        app_version: "1.0.0".to_owned(),
        plugin_id: None,
        event_kind: "started".to_owned(),
        payload: [("count".to_owned(), count)].into_iter().collect(),
    };
    let uploader = TelemetryUploader::new(&server.url, "sample-app", "1.0.0").expect("uploader");
    let mixed = [event(json!(1)), event(json!("one")), event(json!(2))];
    let outcome = uploader.send(&mixed).await.expect("send");
    assert_eq!(outcome, UploadOutcome::Accepted);
    let outcome = uploader.send(&mixed[1..2]).await.expect("send");
    assert!(matches!(outcome, UploadOutcome::Refused(_)), "{outcome:?}");

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");
    let stats = client.get(format!("{}/v1/apps/sample-app/stats", server.url));
    let stats = stats
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .expect("send");
    let stats: Value = stats.json().await.expect("JSON");
    assert_eq!(stats["events"], 2);
    server.end().await;
}

/// The other tests send requests without a connection, so they do not notice if the server loses
/// the address of the sender.
#[cfg(not(target_os = "macos"))] // It has only one local address.
#[tokio::test]
async fn senders_without_a_proxy_are_told_apart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let telemetry = json!({ "events": { "started": {} }, "requests_per_minute": 1 });
    let config = json!({
        "data_dir": dir.path(),
        "apps": { "sample-app": { "telemetry": telemetry } }
    });
    let config: RemoteConfig = serde_json::from_value(config).expect("valid");
    let server = Server::start(router(&config).expect("router")).await;
    let send = async |address: &str| {
        let client = reqwest::Client::builder()
            .no_proxy()
            .local_address(address.parse().ok());
        let request = client.build().expect("client");
        let request = request.post(format!("{}/v1/apps/sample-app/events", server.url));
        // A header that anyone can write changes nothing.
        let request = request.header("x-forwarded-for", random_id()).body("[]");
        request.send().await.expect("send").status().as_u16()
    };
    let is_limited = async |address| send(address).await == 429;
    assert!(!is_limited("127.0.0.1").await);
    assert!(is_limited("127.0.0.1").await);
    assert!(!is_limited("127.0.0.2").await);
    server.end().await;
}
