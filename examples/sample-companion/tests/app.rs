//! Uses the whole application like a person with a browser.

use std::time::Duration;

use adjkit_server::{HostOptions, RunningHost};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

#[tokio::test]
async fn the_application_counts_primes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let options = HostOptions {
        port: Some(0),
        data_dir: Some(dir.path().into()),
        ..HostOptions::default()
    };
    let app = RunningHost::start(sample_companion::config(options), async |host| {
        sample_companion::start(&host)
    });
    let app = app.await.expect("started");
    let client = Client::new();
    let address = |path: &str| format!("{}{path}", app.host().url());
    let get = async |path: &str| {
        let response = client.get(address(path)).send().await.expect("response");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        response
    };
    let post = async |path: &str, body: Value| {
        let request = client.post(address(path)).json(&body);
        request.send().await.expect("response").status()
    };

    let page = get("/").await.text().await.expect("text");
    assert!(page.contains("<h1>Sample Companion</h1>"), "{page}");
    let script = get("/app.js").await;
    assert_eq!(
        script.headers()["content-type"],
        "text/javascript; charset=utf-8"
    );
    let about: Value = get("/api/system/health").await.json().await.expect("JSON");
    let stamp = about["build"]["ui_stamp"].as_str().expect("a stamp");
    assert_eq!(stamp.len(), 64);

    let change = json!({
        "scope": "plugin",
        "plugin_id": "example-plugin",
        "key": "millions",
        "value": { "type": "integer", "value": 1 },
    });
    assert_eq!(post("/api/system/settings", change).await, StatusCode::OK);
    let status = post("/api/calculations", Value::Null).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let result = loop {
        if let Some(result) = app.host().live.get("example-plugin/latest") {
            break result;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let result: Value = serde_json::from_str(&result).expect("JSON");
    let expected = json!({ "limit": 1_000_000, "checked": 1_000_000, "primes": 78_498 });
    assert_eq!(result, expected);

    let archive = get("/api/system/diagnostics").await;
    assert_eq!(archive.headers()["content-type"], "application/zip");
    let stuck = app.shutdown(Duration::from_secs(10)).await;
    assert_eq!(stuck, Vec::<String>::new());
}
