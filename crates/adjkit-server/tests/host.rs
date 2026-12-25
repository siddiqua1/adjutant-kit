//! Starts real servers and uses them like a browser.

use std::io::Cursor;
use std::time::{Duration, Instant};

use adjkit_core::{
    AppIdentity, BuildInfo, PluginId, SettingDescriptor, SettingKind, SettingScope, SettingTier,
    SettingValue,
};
use adjkit_obs::Activity;
use adjkit_sched::{Job, JobContext, LaneConfig, Schedule, WhenBusy};
use adjkit_server::{
    ApiError, Asset, Assets, CLIENT_JS, Host, HostConfig, HostError, HostOptions, RunningHost,
    SetupError, Site, StopReason, is_already_running,
};
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::timeout;

/// Only a test that hangs gets this far, even on a busy computer.
const PATIENCE: Duration = Duration::from_secs(60);
const NOT_FOUND: &str = r#"{"error":"this address does not exist"}"#;

fn config(dir: &TempDir) -> HostConfig {
    let build = BuildInfo::from_parts("1.2.3", "unknown", "unknown", "debug", None);
    let mut config = HostConfig::new(AppIdentity::new("sample-app", "Sample App"), build, 0);
    config.options = HostOptions {
        data_dir: Some(dir.path().join("data")),
        ..HostOptions::default()
    };
    config
}

fn plugin() -> PluginId {
    PluginId::new("example-plugin").expect("valid id")
}

/// A running application together with a browser.
struct App {
    running: RunningHost,
    client: Client,
    dir: TempDir,
}

impl App {
    async fn start(setup: impl AsyncFnOnce(Host) -> Result<Site, SetupError>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config(&dir);
        Self::start_with(dir, config, setup).await
    }

    async fn start_with(
        dir: TempDir,
        config: HostConfig,
        setup: impl AsyncFnOnce(Host) -> Result<Site, SetupError>,
    ) -> Self {
        let running = RunningHost::start(config, setup).await.expect("started");
        Self {
            running,
            client: Client::new(),
            dir,
        }
    }

    fn host(&self) -> &Host {
        self.running.host()
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Response {
        let request = self
            .client
            .request(method, format!("{}{path}", self.host().url()))
            .timeout(PATIENCE);
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        request.send().await.expect("response")
    }

    async fn get(&self, path: &str) -> (u16, String) {
        let response = self.send(Method::GET, path, None).await;
        let status = response.status().as_u16();
        (status, response.text().await.expect("text"))
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self.send(Method::POST, path, Some(body)).await;
        let status = response.status().as_u16();
        let text = response.text().await.expect("text");
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn page(&self, query: &str) -> Page {
        let url = format!("{}/api/system/events{query}", self.host().url());
        let response = self.client.get(url).send().await.expect("response");
        assert_eq!(response.status(), 200);
        Page {
            response,
            text: String::new(),
        }
    }
}

/// A page that listens to changes.
struct Page {
    response: Response,
    text: String,
}

impl Page {
    /// Returns the next topic with its value, or `None` after the end.
    async fn next(&mut self) -> Option<(String, Value)> {
        loop {
            while let Some((event, rest)) = self.text.split_once("\n\n") {
                let update = event.strip_prefix("event: ").map(|event| {
                    let (topic, json) = event.split_once("\ndata: ").expect("data");
                    let value = serde_json::from_str(json).expect("JSON");
                    (topic.to_owned(), value)
                });
                self.text = rest.into();
                if update.is_some() {
                    return update;
                }
            }
            let chunk = timeout(PATIENCE, self.response.chunk()).await;
            let chunk = chunk.expect("news in time").expect("proper end")?;
            self.text += std::str::from_utf8(&chunk).expect("text");
        }
    }

    /// Waits until a topic has the right value.
    async fn wait_for(&mut self, topic: &str, is_right: impl Fn(&Value) -> bool) -> Value {
        loop {
            let (name, value) = self.next().await.expect("more events");
            if name == topic && is_right(&value) {
                return value;
            }
        }
    }
}

#[tokio::test]
async fn everything_has_its_address() {
    const FILES: &[Asset] = &[("/index.html", "text/html", b"page")];
    let app = App::start(async |_| {
        let api = |number: u8| Router::new().route("/number", get(async move || Json(number)));
        Ok(Site::new()
            .main_plugin(plugin(), api(1))
            .plugin(PluginId::new("second-plugin")?, api(2))
            .public(Router::new().route("/proxy.pac", get(async || "script")))
            .assets(Assets::new(FILES)))
    })
    .await;
    for (path, status, body) in [
        ("/api/number", 200, "1"),
        ("/api/plugins/example-plugin/number", 200, "1"),
        ("/api/plugins/second-plugin/number", 200, "2"),
        ("/api", 404, NOT_FOUND),
        ("/api/", 404, NOT_FOUND),
        ("/api/nope", 404, NOT_FOUND),
        ("/api/system/nope", 404, NOT_FOUND),
        ("/api/plugins/second-plugin/nope", 404, NOT_FOUND),
        ("/proxy.pac", 200, "script"),
        ("/", 200, "page"),
        ("/any/page", 200, "page"),
    ] {
        assert_eq!(app.get(path).await, (status, body.to_owned()), "{path}");
    }
    let (status, health) = app.get("/api/system/health").await;
    assert_eq!(status, 200);
    let health: Value = serde_json::from_str(&health).expect("JSON");
    assert_eq!(health["app_id"], "sample-app");
    assert_eq!(health["build"]["version"], "1.2.3");

    let client = app.send(Method::GET, "/api/system/client.js", None).await;
    assert_eq!(client.status(), 200);
    // Browsers refuse modules that are not declared as a script.
    let content_type = &client.headers()["content-type"];
    assert_eq!(content_type, "text/javascript; charset=utf-8");
    assert_eq!(client.text().await.expect("text"), CLIENT_JS);

    let addr = app.host().address;
    let same_app = tokio::task::spawn_blocking(move || is_already_running(addr, "sample-app"))
        .await
        .expect("join");
    assert!(same_app);
    let other_app = tokio::task::spawn_blocking(move || is_already_running(addr, "other-app"))
        .await
        .expect("join");
    assert!(!other_app);
}

#[tokio::test]
async fn other_websites_only_reach_what_is_public() {
    let app = App::start(async |_| {
        let api = Router::new().route("/number", get(async || "1"));
        Ok(Site::new()
            .main_plugin(plugin(), api)
            .public(Router::new().route("/proxy.pac", get(async || "script"))))
    })
    .await;
    for (path, expected) in [
        ("/api/number", 403),
        ("/api/plugins/example-plugin/number", 403),
        ("/api/system/health", 403),
        ("/api/system/diagnostics", 403),
        ("/api/nope", 403),
        ("/api", 403),
        ("/api/", 403),
        ("/proxy.pac", 200),
    ] {
        let request = app.client.get(format!("{}{path}", app.host().url()));
        let request = request.header("sec-fetch-site", "cross-site");
        let status = request.send().await.expect("response").status();
        assert_eq!(status, expected, "{path}");
    }
}

#[tokio::test]
async fn an_open_page_hears_about_changes_and_does_not_hold_up_the_end() {
    let app = App::start(async |_| Ok(Site::new())).await;
    let mut page = app.page("").await;
    let mut other_page = app.page("?topics=host,activity").await;
    let about = page.wait_for("host", |_| true).await;
    assert_eq!(about["run_id"], app.host().info.run_id);

    let host = app.host();
    host.activity
        .record(Activity::info("test", "somebody", "did something"));
    page.wait_for("activity", |entries| {
        entries[0]["detail"] == "did something"
    })
    .await;
    let lane = host
        .jobs
        .lane("numbers", LaneConfig::single(WhenBusy::Reject));
    let job = Job::new("Add up numbers").for_plugin(plugin());
    lane.submit(job, async |_| Ok(42)).expect("accepted");
    let jobs = page
        .wait_for("jobs", |jobs| jobs[0]["state"] == "finished")
        .await;
    assert_eq!(jobs[0]["plugin_id"], "example-plugin");
    let id = jobs[0]["id"].as_str().expect("id");
    let result = app.get(&format!("/api/system/jobs/{id}/result")).await;
    assert_eq!(result, (200, "42".to_owned()));
    host.scheduler
        .add("check", Schedule::every(PATIENCE * 100), async |_| {
            Err("the network is down")
        })
        .expect("a new name");
    page.wait_for("tasks", |tasks| {
        tasks[0]["last_error"] == "the network is down"
    })
    .await;

    let (status, _) = app.post("/api/system/exit", json!(null)).await;
    assert_eq!(status, 202);
    assert_eq!(app.running.stop_requested().await, StopReason::Exit);
    let start = Instant::now();
    let stuck = app.running.shutdown(PATIENCE).await;
    assert_eq!(stuck, [""; 0]);
    assert!(start.elapsed() < PATIENCE / 4, "{start:?}");
    while page.next().await.is_some() {}
    let mut topics = Vec::new();
    while let Some((topic, _)) = other_page.next().await {
        topics.push(topic);
    }
    assert_eq!(topics, ["host", "activity", "activity"]);
}

#[tokio::test]
async fn people_can_end_calculations_early() {
    fn count(context: &JobContext) -> u32 {
        while !context.should_stop() {
            std::thread::sleep(Duration::from_millis(1));
        }
        7
    }

    let app = App::start(async |host| {
        let lane = host
            .jobs
            .lane("numbers", LaneConfig::single(WhenBusy::Reject));
        let run = async move || {
            lane.submit_blocking(Job::new("Count"), |context| Ok(count(&context)))
                .map(|job| Json(job.id().clone()))
                .map_err(ApiError::from)
        };
        Ok(Site::new().main_plugin(plugin(), Router::new().route("/run", post(run))))
    })
    .await;
    let mut page = app.page("?topics=jobs").await;
    for (method, action, state, result) in [
        (Method::POST, "/stop", "stopped", (200, "7")),
        (
            Method::DELETE,
            "",
            "cancelled",
            (404, r#"{"error":"this job has no result"}"#),
        ),
    ] {
        let (status, id) = app.post("/api/run", json!(null)).await;
        assert_eq!(status, 200);
        let path = format!("/api/system/jobs/{}", id.as_str().expect("id"));
        let is_in = |state| {
            let id = id.clone();
            move |jobs: &Value| {
                let jobs = jobs.as_array().expect("list");
                jobs.iter()
                    .any(|job| job["id"] == id && job["state"] == state)
            }
        };
        page.wait_for("jobs", is_in("running")).await;
        let (status, problem) = app.post("/api/run", json!(null)).await;
        assert_eq!(status, 409, "{problem}");
        assert!(problem["error"].is_string());

        let response = app.send(method, &format!("{path}{action}"), None).await;
        assert_eq!(response.status(), 200);
        page.wait_for("jobs", is_in(state)).await;
        let (status, body) = app.get(&format!("{path}/result")).await;
        assert_eq!((status, body.as_str()), result);
    }
    let (status, _) = app.get("/api/system/jobs/unknown").await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn settings_can_be_changed_over_http() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = config(&dir);
    config
        .settings
        .register(SettingDescriptor {
            key: "limit".to_owned(),
            scope: SettingScope::Global,
            tier: SettingTier::Basic,
            label: "Limit".to_owned(),
            summary: "How much is allowed.".to_owned(),
            explanation: String::new(),
            kind: SettingKind::Integer {
                min: Some(1),
                max: Some(9),
            },
            default: SettingValue::Integer(5),
            requires_restart: false,
        })
        .expect("valid descriptor");
    let app = App::start_with(dir, config, async |_| Ok(Site::new())).await;
    let mut page = app.page("?topics=settings").await;
    let change = |key: &str, number: u8| {
        json!({
            "scope": "global",
            "key": key,
            "value": { "type": "integer", "value": number },
        })
    };
    for (key, number, expected) in [("limit", 7, 200), ("limit", 10, 400), ("other", 1, 404)] {
        let (status, answer) = app.post("/api/system/settings", change(key, number)).await;
        assert_eq!(status, expected, "{answer}");
        assert_eq!(answer["error"].is_string(), expected != 200, "{answer}");
    }
    let seven = json!({ "type": "integer", "value": 7 });
    page.wait_for("settings", |settings| {
        settings["values"]["global"]["limit"] == seven
    })
    .await;
    let value = app.host().settings.get(&SettingScope::Global, "limit");
    assert_eq!(value.expect("known"), SettingValue::Integer(7));
}

#[tokio::test]
async fn telemetry_stays_off_once_somebody_turned_it_off() {
    let app = App::start(async |_| Ok(Site::new())).await;
    let path = "/api/system/telemetry";
    let (status, answer) = app.post(path, json!({ "enabled": false })).await;
    assert_eq!((status, &answer["enabled"]), (200, &json!(false)));
    let (status, _) = app.post(path, json!({ "enable": true })).await;
    assert_eq!(status, 400, "typing errors are noticed");
    let App { running, dir, .. } = app;
    running.shutdown(PATIENCE).await;

    let config = config(&dir);
    let app = App::start_with(dir, config, async |_| Ok(Site::new())).await;
    assert!(!app.host().telemetry.status().enabled);
    assert_eq!(app.get("/api/system/telemetry/waiting").await.1, "[]");
}

#[tokio::test]
async fn regular_work_can_be_started_by_hand() {
    let app = App::start(async |host| {
        let activity = host.activity.clone();
        host.scheduler
            .add("refresh", Schedule::on_trigger(), move |_| {
                activity.record(Activity::ok("refresh", "data", "up to date"));
                async { Ok::<_, String>(()) }
            })?;
        Ok(Site::new())
    })
    .await;
    let mut page = app.page("?topics=activity").await;
    let (status, _) = app.post("/api/system/tasks/refresh/run", json!(null)).await;
    assert_eq!(status, 202);
    page.wait_for("activity", |entries| entries[0]["subject"] == "data")
        .await;
    let (status, _) = app.post("/api/system/tasks/other/run", json!(null)).await;
    assert_eq!(status, 404);
    let (_, tasks) = app.get("/api/system/tasks").await;
    assert!(tasks.contains("refresh"), "{tasks}");
}

#[tokio::test]
async fn requests_that_cannot_work_say_why() {
    let app = App::start(async |_| Ok(Site::new())).await;
    let target = app.dir.path().join("other");
    for (path, body, expected, reason) in [
        (
            "/api/system/data-dir",
            json!({ "target": target }),
            409,
            "start option",
        ),
        (
            "/api/system/log-filter",
            json!({ "filter": "info" }),
            409,
            "logging",
        ),
        (
            "/api/system/log-filter",
            json!({ "filter": "a=loud" }),
            400,
            "filter",
        ),
        ("/api/system/log-filter", json!([1]), 400, "invalid request"),
    ] {
        let (status, answer) = app.post(path, body).await;
        assert_eq!(status, expected, "{answer}");
        let error = answer["error"].as_str().expect("reason");
        assert!(error.contains(reason), "{error}");
    }
    assert!(!target.exists());
}

#[tokio::test]
async fn diagnostics_have_everything_but_private_data() {
    let app = App::start(async |host| {
        host.activity.record(Activity::warn(
            "sync",
            "device-01",
            "failed with token=hunter2",
        ));
        Ok(Site::new().diagnostics(|bundle| {
            bundle.add_json("example.json", &json!({ "items": 3 }))?;
            Ok(())
        }))
    })
    .await;
    let response = app.send(Method::GET, "/api/system/diagnostics", None).await;
    assert_eq!(response.status(), 200);
    let name = response.headers()["content-disposition"].to_str();
    let name = name.expect("text").to_owned();
    assert!(
        name.starts_with("attachment; filename=\"sample-app-diagnostics-"),
        "{name}"
    );
    let bytes = response.bytes().await.expect("archive");
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("archive");
    let names = archive.file_names();
    let mut names: Vec<_> = names.map(|name| name.expect("name").into_owned()).collect();
    names.sort();
    let expected = [
        "README.txt",
        "activity.json",
        "example.json",
        "host.json",
        "jobs.json",
        "settings.json",
        "system.json",
        "tasks.json",
        "telemetry.json",
        #[cfg(feature = "updates")]
        "update.json",
    ];
    assert_eq!(names, expected);
    let home = std::env::home_dir().expect("home folder");
    let home = home.to_str().expect("text").replace('\\', "\\\\");
    for name in names {
        let file = archive.by_name(&name).expect("entry");
        let text = std::io::read_to_string(file).expect("text");
        assert!(!text.contains("hunter2"), "{name}: {text}");
        assert!(!text.contains(&home), "{name}: {text}");
    }
}

#[cfg(feature = "updates")]
#[tokio::test]
async fn without_a_release_server_nothing_updates_itself() {
    let app = App::start(async |_| Ok(Site::new())).await;
    let (status, body) = app.get("/api/system/update").await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_str(&body).expect("JSON");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["core_version"], app.host().info.build.version);

    let response = app
        .send(Method::POST, "/api/system/update/install", None)
        .await;
    assert_eq!(response.status(), 409);
    assert_eq!(app.host().jobs.jobs().len(), 0);
}

#[tokio::test]
async fn private_data_stops_the_diagnostics() {
    let app = App::start(async |_| {
        Ok(Site::new().diagnostics(|bundle| {
            bundle.add_text("notes.txt", "Authorization: Bearer hunter2hunter2")?;
            Ok(())
        }))
    })
    .await;
    let (status, body) = app.get("/api/system/diagnostics").await;
    assert_eq!(status, 500);
    assert!(body.starts_with("{\"error\":"), "{body}");
    assert!(!body.contains("hunter2"), "{body}");
}

#[tokio::test]
async fn a_failed_start_leaves_nothing_behind() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (sender, stopped) = tokio::sync::oneshot::channel::<()>();
    let error = RunningHost::start(config(&dir), async |host| {
        let stop = host.tasks.token();
        host.tasks.spawn("worker", async move {
            stop.cancelled().await;
            drop(sender);
        });
        Err("no database".into())
    })
    .await
    .expect_err("the setup failed");
    assert!(matches!(error, HostError::Setup(_)), "{error}");
    assert_eq!(error.to_string(), "no database");
    let stopped = timeout(PATIENCE, stopped).await.expect("in time");
    assert!(stopped.is_err(), "the worker has ended");
}

#[tokio::test]
async fn a_taken_port_is_reported() {
    let app = App::start(async |_| Ok(Site::new())).await;
    let mut config = config(&app.dir);
    config.port = app.host().address.port();
    let error = RunningHost::start(config, async |_| Ok(Site::new()))
        .await
        .expect_err("the port is taken");
    assert!(matches!(error, HostError::Bind { .. }), "{error}");
}
