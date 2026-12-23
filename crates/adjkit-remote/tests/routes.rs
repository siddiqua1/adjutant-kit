//! Tests the routes without a network.

use std::collections::BTreeMap;
use std::path::Path as FilePath;
use std::{fs, io};

use adjkit_core::random_id;
use adjkit_core::time::utc_today;
use adjkit_obs::TelemetrySchema;
use adjkit_release::{Checksum, ReleaseManifest, SignedManifest, SigningKey};
use adjkit_remote::{AppConfig, IngestConfig, RemoteConfig, RemoteError, SecretSource, sign_again};
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Path;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::get;
use futures_util::stream;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt as _;

const APP: &str = "/v1/apps/sample-app";
const MANIFEST: &str = "/v1/apps/sample-app/manifest.json";
const PUBLISH: &str = "/v1/apps/sample-app/admin/publish";
const ADVISORIES: &str = "/v1/apps/sample-app/admin/advisories";

/// A server with the applications `sample-app` and `other-app`, which have everything, and
/// `quiet-app`, which has nothing.
struct Server {
    dir: TempDir,
    config: RemoteConfig,
    router: Router,
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("JSON")
    }

    fn header(&self, name: header::HeaderName) -> &str {
        self.headers[name].to_str().expect("text")
    }
}

impl Server {
    fn new() -> Self {
        Self::with(|_| {})
    }

    fn with(change: impl FnOnce(&mut RemoteConfig)) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let telemetry = IngestConfig {
            events: TelemetrySchema::new().event("started", BTreeMap::<String, _>::new()),
            ..IngestConfig::default()
        };
        let complete = |app_id: &str| AppConfig {
            signing_key: Some(secret(dir.path(), app_id, &SigningKey::generate().unwrap())),
            admin_token: Some(secret(
                dir.path(),
                &format!("{app_id}-token"),
                &token(app_id),
            )),
            telemetry: Some(telemetry.clone()),
        };
        let mut config = RemoteConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            data_dir: dir.path().join("data"),
            trusted_proxies: 0,
            apps: BTreeMap::from([
                ("sample-app".to_owned(), complete("sample-app")),
                ("other-app".to_owned(), complete("other-app")),
                ("quiet-app".to_owned(), AppConfig::default()),
            ]),
        };
        change(&mut config);
        let router = adjkit_remote::router(&config).expect("valid configuration");
        Self {
            dir,
            config,
            router,
        }
    }

    fn restart(&mut self) {
        self.router = adjkit_remote::router(&self.config).expect("still valid");
    }

    fn app(&mut self) -> &mut AppConfig {
        self.config.apps.get_mut("sample-app").expect("configured")
    }

    fn key(&self) -> SigningKey {
        let Some(SecretSource::File(path)) = &self.config.apps["sample-app"].signing_key else {
            panic!("the key is in a file");
        };
        SigningKey::from_base64(&fs::read_to_string(path).unwrap()).unwrap()
    }

    async fn send(&self, request: Request<Body>) -> Reply {
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("infallible");
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: to_bytes(body, usize::MAX).await.expect("body"),
        }
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(Request::get(path).body(Body::empty()).unwrap())
            .await
    }

    /// Sends a request with the token of `sample-app`.
    async fn admin(&self, method: Method, path: &str, body: impl Into<Body>) -> Reply {
        let token = format!("Bearer {}", token("sample-app"));
        let request = Request::builder().method(method).uri(path);
        let request = request.header(header::AUTHORIZATION, token);
        self.send(request.body(body.into()).unwrap()).await
    }

    /// Uploads a file and returns its description.
    async fn upload(&self, name: &str, content: &'static str) -> Value {
        let path = format!("{APP}/admin/files/{name}");
        let reply = self.admin(Method::PUT, &path, content).await;
        assert_eq!(reply.status, StatusCode::OK);
        reply.json()
    }

    async fn publish(&self, change: Value) -> Reply {
        self.admin(Method::POST, PUBLISH, change.to_string()).await
    }

    /// Publishes version 1.0.0 with one file.
    async fn publish_first(&self) {
        let file = self.upload("app-1.exe", "version 1").await;
        let change = json!({ "core_version": "1.0.0", "downloads": { "windows-x86_64": file } });
        assert_eq!(self.publish(change).await.status, StatusCode::OK);
    }

    /// Returns the release that applications see.
    async fn release(&self) -> ReleaseManifest {
        let signed: SignedManifest =
            serde_json::from_value(self.get(MANIFEST).await.json()).unwrap();
        let release = signed.verify("sample-app", &[self.key().public_key()]);
        release.expect("signed")
    }
}

fn token(app_id: &str) -> String {
    format!("token-of-{app_id}-with-enough-characters")
}

/// Puts a secret into a file.
fn secret(dir: &FilePath, name: &str, content: &str) -> SecretSource {
    let path = dir.join(name);
    fs::write(&path, content).expect("write");
    SecretSource::File(path)
}

fn event() -> Value {
    json!({
        "schema_version": 1,
        "event_id": random_id(),
        "run_id": random_id(),
        "observed_day": utc_today(),
        "app_id": "sample-app",
        "app_version": "1.0.0",
        "event_kind": "started"
    })
}

/// A request with events that came through a proxy.
fn upload_events(events: &[Value], sender: &str) -> Request<Body> {
    let body = json!({ "events": events }).to_string();
    let request = Request::post(format!("{APP}/events"));
    // The first address is what the sender claims to be.
    let request = request.header("x-forwarded-for", format!("192.0.2.9, {sender}"));
    request.body(body.into()).unwrap()
}

#[tokio::test]
async fn applications_only_have_what_is_configured() {
    let server = Server::new();
    let health = server.get("/health").await;
    assert_eq!(
        (health.status, health.json()),
        (StatusCode::OK, json!({ "status": "ok" }))
    );
    let missing = [
        "/v1/apps/unknown-app/status",
        "/v1/apps/quiet-app/stats",
        "/v1/apps/quiet-app/manifest.json",
        "/v1/apps/quiet-app/download/latest",
        "/",
    ];
    for path in missing {
        assert_eq!(
            server.get(path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    let status = server.get("/v1/apps/quiet-app/status").await.json();
    let empty = json!({ "app_id": "quiet-app", "public_key": null, "release": null });
    assert_eq!(status, empty);
    for path in ["events", "admin/publish"] {
        let path = format!("/v1/apps/quiet-app/{path}");
        let request = Request::post(&path).header(header::AUTHORIZATION, "Bearer ");
        let reply = server.send(request.body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn other_routes_can_be_added() {
    let mut server = Server::new();
    let greet = async |Path(app_id): Path<String>| format!("hello {app_id}");
    let more = Router::new().route("/v1/apps/{app_id}/hello", get(greet));
    server.router = server.router.merge(more);
    for app_id in ["sample-app", "unknown-app"] {
        let reply = server.get(&format!("/v1/apps/{app_id}/hello")).await;
        assert_eq!(reply.body, format!("hello {app_id}"));
    }
    let status = server.get(&format!("{APP}/status")).await;
    assert_eq!(status.status, StatusCode::OK);
}

#[tokio::test]
async fn a_published_release_survives_a_restart() {
    let mut server = Server::new();
    let app = server.upload("app-1.exe", "version 1").await;
    let expected = Checksum::of_bytes(b"version 1");
    assert_eq!(
        app,
        json!({ "file_name": "app-1.exe", "sha256": expected.sha256, "size_bytes": 9 })
    );
    let mut pack = server.upload("data-1.pack", "data 1").await;
    pack["version"] = json!("1");
    let plugin = json!({ "version": "0.1.0", "data_packs": { "default": pack } });
    let change = json!({
        "core_version": "1.0.0",
        "downloads": { "windows-x86_64": app },
        "plugins": { "example-plugin": plugin }
    });
    let reply = server.publish(change).await;
    assert_eq!(reply.status, StatusCode::OK);

    let release = server.release().await;
    assert_eq!(reply.json(), serde_json::to_value(&release).unwrap());
    let status = server.get(&format!("{APP}/status")).await.json();
    assert_eq!(status["release"], reply.json());
    assert_eq!(status["public_key"], server.key().public_key().to_string());

    let before = server.get(MANIFEST).await;
    assert_eq!(before.header(header::CACHE_CONTROL), "public, max-age=60");
    server.restart();
    assert_eq!(server.get(MANIFEST).await.body, before.body);

    let file = server.get(&format!("{APP}/packs/data-1.pack")).await;
    assert_eq!(file.body, "data 1");
    assert_eq!(file.header(header::CONTENT_LENGTH), "6");
    assert!(file.header(header::CACHE_CONTROL).contains("immutable"));
    for path in ["download/windows-x86_64", "download/latest"] {
        let file = server.get(&format!("{APP}/{path}")).await;
        assert_eq!(file.body, "version 1", "{path}");
        let name = file.header(header::CONTENT_DISPOSITION);
        assert_eq!(name, "attachment; filename=\"app-1.exe\"");
        assert_eq!(file.header(header::CACHE_CONTROL), "public, max-age=300");
        let varies = file.headers.contains_key(header::VARY);
        assert_eq!(varies, path.ends_with("latest"));
    }
    for path in [
        "packs/other",
        "packs/..%2Frelease.json",
        "packs/.upload-1",
        "download/other",
    ] {
        let reply = server.get(&format!("{APP}/{path}")).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }

    // Applications refuse releases that are not newer, so two in one second must differ.
    assert_eq!(server.publish(json!({})).await.status, StatusCode::OK);
    let next = server.release().await;
    assert!(next.generated_epoch_secs() > release.generated_epoch_secs());
    assert_eq!(next.downloads, release.downloads);
}

#[tokio::test]
async fn admin_routes_need_the_token_of_the_application() {
    let server = Server::new();
    server.publish_first().await;
    let before = server.get(MANIFEST).await.body;
    let wrong = [
        None,
        Some("Bearer ".to_owned()),
        Some(token("sample-app")),
        Some(format!("Basic {}", token("sample-app"))),
        Some(format!("Bearer {}x", token("sample-app"))),
        Some(format!("Bearer {}", token("other-app"))),
    ];
    let routes = [
        (Method::POST, PUBLISH),
        (Method::PUT, ADVISORIES),
        (Method::PUT, "/v1/apps/sample-app/admin/files/new"),
    ];
    for authorization in &wrong {
        for (method, path) in &routes {
            let mut request = Request::builder().method(method).uri(*path);
            if let Some(authorization) = authorization {
                request = request.header(header::AUTHORIZATION, authorization);
            }
            let reply = server.send(request.body("[]".into()).unwrap()).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{authorization:?}");
            assert_eq!(reply.header(header::WWW_AUTHENTICATE), "Bearer");
        }
    }
    assert_eq!(server.get(MANIFEST).await.body, before);
    let new = server.get(&format!("{APP}/packs/new")).await;
    assert_eq!(new.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn only_files_that_match_are_published() {
    let server = Server::new();
    server.publish_first().await;
    let before = server.get(MANIFEST).await.body;
    let file = server.upload("app-2.exe", "version 2").await;
    let with = |field: &str, value: Value| {
        let mut file = file.clone();
        file[field] = value;
        json!({ "core_version": "2.0.0", "downloads": { "windows-x86_64": file } })
    };
    let mistakes = [
        (with("file_name", json!("app-3.exe")), "not uploaded"),
        (
            with("file_name", json!("../release.json")),
            "not a file name",
        ),
        (with("size_bytes", json!(8)), "9 bytes instead of 8"),
        (with("sha256", json!("0".repeat(64))), "checksum"),
        (with("url", json!("ftp://example.com/app-2.exe")), "url"),
        (json!({ "core_version": "" }), "core_version"),
        (json!({ "plugins": { "other-plugin": {} } }), "other-plugin"),
    ];
    for (change, expected) in mistakes {
        let reply = server.publish(change).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{expected}");
        let error = reply.json()["error"].to_string();
        assert!(error.contains(expected), "{error}");
    }
    let malformed = server.admin(Method::POST, PUBLISH, "{").await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
    assert_eq!(server.get(MANIFEST).await.body, before);

    // The server cannot check files that are somewhere else.
    let url = "https://downloads.example.com/app-3.exe";
    let mut elsewhere = with("file_name", json!("app-3.exe"));
    elsewhere["downloads"]["windows-x86_64"]["url"] = json!(url);
    assert_eq!(server.publish(elsewhere).await.status, StatusCode::OK);
    let reply = server.get(&format!("{APP}/download/latest")).await;
    assert_eq!(reply.status, StatusCode::FOUND);
    assert_eq!(reply.header(header::LOCATION), url);
}

#[tokio::test]
async fn files_do_not_change() {
    let server = Server::new();
    server.publish_first().await;
    let path = format!("{APP}/admin/files/app-1.exe");
    let reply = server.admin(Method::PUT, &path, "another version 1").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    server.upload("app-1.exe", "version 1").await;
    let file = server.get(&format!("{APP}/packs/app-1.exe")).await;
    assert_eq!(file.body, "version 1");
    // Files that are not part of the current release may be in a cache as well.
    server.upload("app-2.exe", "version 2").await;
    let mut taken = vec!["app-2.exe"];
    // Windows does not tell these names apart.
    taken.extend(cfg!(windows).then_some("APP-1.exe"));
    for name in taken {
        let path = format!("{APP}/admin/files/{name}");
        let reply = server.admin(Method::PUT, &path, "a mistake").await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{name}");
    }
    let file = server.get(&format!("{APP}/packs/app-2.exe")).await;
    assert_eq!(file.body, "version 2");

    let names = ["..%2Fapp", ".upload-1", "a%20b", "con"];
    for name in names {
        let path = format!("{APP}/admin/files/{name}");
        let reply = server.admin(Method::PUT, &path, "x").await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
    }
    let files = server.config.data_dir.join("sample-app").join("files");
    assert_eq!(fs::read_dir(files).unwrap().count(), 2);
}

#[tokio::test]
async fn files_can_be_larger_than_other_requests() {
    let server = Server::new();
    // Other requests end at 2 MiB, unless somebody changes the limit.
    let content = vec![7; 3 * 1024 * 1024];
    let path = format!("{APP}/admin/files/large.pack");
    let reply = server.admin(Method::PUT, &path, content.clone()).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["size_bytes"], content.len());
    let reply = server.admin(Method::POST, PUBLISH, content).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn a_failure_keeps_the_previous_release() {
    let mut server = Server::new();
    server.publish_first().await;
    let before = server.get(MANIFEST).await.body;
    let dir = server.config.data_dir.join("sample-app");
    let stored = dir.join("release.json");
    // A folder is in the way, so the new release cannot be written.
    fs::remove_file(&stored).expect("remove");
    fs::create_dir_all(stored.join("full")).expect("block");
    let reply = server.publish(json!({ "core_version": "2.0.0" })).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let error = String::from_utf8_lossy(&reply.body).into_owned();
    assert!(
        !error.contains("release.json"),
        "paths are private: {error}"
    );
    assert_eq!(server.get(MANIFEST).await.body, before);

    // What a crash leaves behind does not matter either.
    fs::remove_dir_all(&stored).expect("unblock");
    fs::write(&stored, &before).expect("restore");
    fs::write(dir.join("release.json.1.1.tmp"), "{").expect("write");
    fs::write(dir.join("release.json.old"), "someone's backup").expect("write");
    fs::write(dir.join("files").join(".upload-1"), "part").expect("write");
    server.restart();
    assert_eq!(server.get(MANIFEST).await.body, before);
    let mut left: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    let expected = ["files", "release.json", "release.json.old", "telemetry"];
    assert_eq!(left, expected);
    assert_eq!(fs::read_dir(dir.join("files")).unwrap().count(), 1);
}

#[tokio::test]
async fn a_new_key_needs_a_new_signature() {
    let mut server = Server::new();
    server.publish_first().await;
    let release = server.release().await;
    let old_key = server.key().public_key();
    let new_key = secret(
        server.dir.path(),
        "new-key",
        &SigningKey::generate().unwrap(),
    );
    server.app().signing_key = Some(new_key);

    // Someone may have replaced the release, so the server does not just sign it.
    let error = adjkit_remote::router(&server.config).unwrap_err();
    assert!(
        matches!(&error, RemoteError::OtherKey(app) if app == "sample-app"),
        "{error}"
    );
    let wrong_key = SigningKey::from_base64(&SigningKey::generate().unwrap()).unwrap();
    sign_again(&server.config, "sample-app", &wrong_key.public_key()).unwrap_err();
    sign_again(&server.config, "sample-app", &server.key().public_key()).unwrap_err();
    let error = sign_again(&server.config, "other-app", &old_key).unwrap_err();
    assert!(matches!(error, RemoteError::NoRelease(_)), "{error}");
    sign_again(&server.config, "quiet-app", &old_key).unwrap_err();

    for _ in 0..2 {
        let signed = sign_again(&server.config, "sample-app", &old_key).expect("the right key");
        assert_eq!(signed, release);
    }
    server.restart();
    assert_eq!(server.release().await, release);

    // Without a key, the server passes on what it has.
    let signed = server.get(MANIFEST).await.body;
    *server.app() = AppConfig::default();
    server.restart();
    assert_eq!(server.get(MANIFEST).await.body, signed);
}

#[tokio::test]
async fn known_problems_can_be_announced_at_any_time() {
    let server = Server::new();
    let advisories = json!([{
        "id": "slow-search", "severity": "degraded", "summary": "Searching is slow.",
        "affects": [{ "core_below": "1.1.0" }]
    }]);
    let set = async |advisories: &Value| {
        server
            .admin(Method::PUT, ADVISORIES, advisories.to_string())
            .await
    };
    assert_eq!(
        set(&advisories).await.status,
        StatusCode::CONFLICT,
        "no release yet"
    );
    server.publish_first().await;
    assert_eq!(set(&advisories).await.status, StatusCode::OK);
    let release = server.release().await;
    assert_eq!(
        serde_json::to_value(&release.advisories).unwrap(),
        advisories
    );
    assert_eq!(release.downloads.len(), 1);

    let everyone = json!([{ "id": "x", "severity": "info", "summary": "", "affects": [] }]);
    assert_eq!(
        set(&everyone).await.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "no text"
    );
    // They stay when something else is published.
    server.publish(json!({ "release_notes": "Faster" })).await;
    assert_eq!(server.release().await.advisories.len(), 1);
    assert_eq!(set(&json!([])).await.status, StatusCode::OK);
    assert_eq!(server.release().await.advisories.len(), 0);
}

#[tokio::test]
async fn telemetry_is_counted_but_not_the_sender() {
    let mut server = Server::with(|config| config.trusted_proxies = 1);
    let good = event();
    let mut bad = event();
    bad["app_id"] = json!("other-app");
    let batch = [good.clone(), bad.clone(), good];
    let reply = server.send(upload_events(&batch, "192.0.2.77")).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    let report = reply.json();
    let error = report["error"].as_str().expect("reason").to_owned();
    assert_eq!(
        report,
        json!({ "accepted": 1, "duplicates": 1, "refused": 1, "error": error })
    );

    let reply = server.send(upload_events(&[bad], "192.0.2.77")).await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "do not send this again"
    );

    server.restart();
    let stats = server.get(&format!("{APP}/stats")).await.json();
    assert_eq!(stats["events"], 1);
    let day = &stats["days"]
        .as_object()
        .expect("days")
        .values()
        .next()
        .expect("today");
    assert_eq!(
        (&day["runs"], &day["by_kind"]["started"]),
        (&json!(1), &json!(1))
    );
    let stats = server.get("/v1/apps/other-app/stats").await.json();
    assert_eq!(stats["events"], 0);

    let folder = server.config.data_dir.join("sample-app").join("telemetry");
    for file in fs::read_dir(folder).expect("read") {
        let content = fs::read_to_string(file.unwrap().path()).expect("read");
        assert!(
            content.contains("started") && !content.contains("192.0.2"),
            "{content}"
        );
    }
}

#[tokio::test]
async fn one_sender_cannot_use_up_the_server() {
    let server = Server::with(|config| {
        config.trusted_proxies = 1;
        let telemetry = config
            .apps
            .get_mut("sample-app")
            .unwrap()
            .telemetry
            .as_mut()
            .unwrap();
        telemetry.requests_per_minute = 2;
        telemetry.max_body_bytes = 1_000;
        telemetry.max_total_bytes = 400;
    });
    let send = async |count: usize, sender: &str| {
        let events: Vec<Value> = (0..count).map(|_| event()).collect();
        let reply = server.send(upload_events(&events, sender)).await;
        let says_when = reply.headers.contains_key(header::RETRY_AFTER);
        assert_eq!(says_when, reply.status == StatusCode::TOO_MANY_REQUESTS);
        reply.status
    };
    assert_eq!(send(5, "192.0.2.1").await, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(send(1, "192.0.2.1").await, StatusCode::ACCEPTED);
    assert_eq!(send(1, "192.0.2.1").await, StatusCode::TOO_MANY_REQUESTS);
    // The next one has not used up its requests, but there is no space left.
    assert_eq!(send(1, "192.0.2.2").await, StatusCode::INSUFFICIENT_STORAGE);

    // Releases have nothing to do with this.
    server.publish_first().await;
    for _ in 0..5 {
        assert_eq!(server.get(MANIFEST).await.status, StatusCode::OK);
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_that_never_ends_is_given_up() {
    let server = Server::new();
    let body = Body::from_stream(stream::pending::<io::Result<Bytes>>());
    let request = Request::post(format!("{APP}/events")).body(body);
    let reply = server.send(request.unwrap()).await;
    assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
}

#[tokio::test]
async fn a_server_without_its_secrets_does_not_start() {
    let mut server = Server::new();
    let dir = server.dir.path().to_path_buf();
    let mut error = |change: &dyn Fn(&mut AppConfig)| {
        let before = server.config.clone();
        change(server.app());
        let error = adjkit_remote::router(&server.config)
            .unwrap_err()
            .to_string();
        server.config = before;
        error
    };
    let short = secret(&dir, "short", "hunter2");
    let message = error(&|app| app.admin_token = Some(short.clone()));
    assert!(message.contains("apps.sample-app.admin_token"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
    let missing = SecretSource::File(dir.join("missing"));
    let message = error(&|app| app.signing_key = Some(missing.clone()));
    assert!(message.contains("apps.sample-app.signing_key"), "{message}");
    let message = error(&|app| app.signing_key = Some(short.clone()));
    assert!(message.contains("apps.sample-app.signing_key"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
    let message = error(&|app| app.signing_key = None);
    assert!(message.contains("apps.sample-app.signing_key"), "{message}");
}
