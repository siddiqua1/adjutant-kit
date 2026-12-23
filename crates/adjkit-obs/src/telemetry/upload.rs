//! Sends waiting events in the background.

use std::time::Duration;

use adjkit_core::{BackoffPolicy, is_secure_url};
use adjkit_sched::{Schedule, ScheduleError, Scheduler};
use reqwest::StatusCode;
use reqwest::redirect::Policy;
use tokio_util::sync::CancellationToken;

use super::{Telemetry, TelemetryError, TelemetryEvent};

/// Name of the background task in [`Scheduler::status`].
pub const UPLOAD_TASK: &str = "telemetry-upload";

const EVENTS_PER_REQUEST: usize = 50;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Events that happen shortly after each other share one request.
const COLLECT_TIME: Duration = Duration::from_secs(10);
const RETRY_SECS: [u64; 5] = [30, 60, 120, 300, 900];

/// Whether a server took the events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadOutcome {
    /// The server has them.
    Accepted,
    /// The server does not want them, so sending them again is pointless.
    Refused(StatusCode),
}

/// Sends events to a telemetry server.
///
/// Connects directly and ignores the proxy settings of the system, because those may point to
/// a proxy of this very application.
#[derive(Debug, Clone)]
pub struct TelemetryUploader {
    client: reqwest::Client,
    url: String,
}

impl TelemetryUploader {
    /// Creates an uploader for the server at `endpoint`, such as `https://telemetry.example.com`.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError::InsecureEndpoint`], or [`TelemetryError::Upload`] if the TLS
    /// library cannot be set up.
    pub fn new(endpoint: &str, app_id: &str, app_version: &str) -> Result<Self, TelemetryError> {
        if !is_secure_url(endpoint) {
            return Err(TelemetryError::InsecureEndpoint);
        }
        let client = reqwest::Client::builder()
            .user_agent(format!("{app_id}/{app_version}"))
            .timeout(REQUEST_TIMEOUT)
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .map_err(upload_error)?;
        let endpoint = endpoint.trim_end_matches('/');
        Ok(Self {
            client,
            url: format!("{endpoint}/v1/apps/{app_id}/events"),
        })
    }

    /// Sends events with one request.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError::Upload`] if it is worth trying again later.
    pub async fn send(&self, events: &[TelemetryEvent]) -> Result<UploadOutcome, TelemetryError> {
        let response = self
            .client
            .post(&self.url)
            .json(&serde_json::json!({ "events": events }))
            .send()
            .await
            .map_err(upload_error)?;
        match response.status() {
            status if status.is_success() => Ok(UploadOutcome::Accepted),
            status @ (StatusCode::BAD_REQUEST
            | StatusCode::PAYLOAD_TOO_LARGE
            | StatusCode::UNPROCESSABLE_ENTITY) => Ok(UploadOutcome::Refused(status)),
            status => Err(TelemetryError::Upload(format!("the server said {status}"))),
        }
    }
}

fn upload_error(error: reqwest::Error) -> TelemetryError {
    // The address may be private to the operator of the server.
    TelemetryError::Upload(error.without_url().to_string())
}

impl Telemetry {
    /// Sends waiting events in the background until the task group of `scheduler` stops.
    ///
    /// Does nothing if there is no server to send them to. What could not be sent in time is
    /// sent after the next start.
    ///
    /// # Errors
    ///
    /// Returns an error if uploads were already started or the uploader cannot be set up.
    ///
    /// # Panics
    ///
    /// Panics outside of a Tokio runtime.
    pub fn start_uploads(&self, scheduler: &Scheduler) -> Result<(), TelemetryError> {
        self.start_uploads_after(scheduler, COLLECT_TIME)
    }

    fn start_uploads_after(
        &self,
        scheduler: &Scheduler,
        collect: Duration,
    ) -> Result<(), TelemetryError> {
        let config = &self.shared.config;
        let Some(endpoint) = &config.endpoint else {
            return Ok(());
        };
        let uploader = TelemetryUploader::new(endpoint, &config.app_id, &config.app_version)?;
        let telemetry = self.clone();
        let retry = BackoffPolicy::schedule(RETRY_SECS.map(Duration::from_secs));
        let upload = move |stop: CancellationToken| {
            let (telemetry, uploader) = (telemetry.clone(), uploader.clone());
            async move {
                let sending = async {
                    tokio::time::sleep(collect).await;
                    telemetry.send_waiting(&uploader).await
                };
                stop.run_until_cancelled(sending).await.unwrap_or(Ok(()))
            }
        };
        let task = scheduler
            .add(UPLOAD_TASK, Schedule::on_trigger().retry(retry), upload)
            .map_err(|error: ScheduleError| TelemetryError::Upload(error.to_string()))?;
        // Events from the last run may wait.
        task.trigger();
        let _ = self.shared.upload.set(task);
        Ok(())
    }

    pub(super) fn wake_uploads(&self) {
        // After a failure, the next attempt is already planned. New events must not hurry it,
        // or a server in trouble would get even more requests.
        if let Some(task) = self.shared.upload.get()
            && task.status().failures_in_a_row == 0
        {
            task.trigger();
        }
    }

    async fn send_waiting(&self, uploader: &TelemetryUploader) -> Result<(), TelemetryError> {
        loop {
            // Listens before it looks, so that it cannot miss when telemetry is turned off.
            let turned_off = self.shared.turned_off.notified();
            if !self.is_active() {
                return Ok(());
            }
            let events = self.shared.spool.peek(EVENTS_PER_REQUEST);
            if events.is_empty() {
                return Ok(());
            }
            let outcome = tokio::select! {
                biased;
                () = turned_off => return Ok(()),
                outcome = uploader.send(&events) => outcome?,
            };
            if let UploadOutcome::Refused(status) = outcome {
                tracing::warn!(%status, count = events.len(), "telemetry server refused events");
            }
            self.shared.spool.remove(&events)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use adjkit_sched::TaskGroup;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;
    use crate::lock;
    use crate::telemetry::TelemetryConfig;
    use crate::telemetry::event::tests::schema;

    const GRACE: Duration = Duration::from_secs(5);

    #[derive(Debug)]
    struct Request {
        head: String,
        events: Vec<Value>,
    }

    /// Answers one request per status and then stops listening.
    async fn server(statuses: &'static [u16]) -> (String, Arc<Mutex<Vec<Request>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        tokio::spawn(async move {
            for status in statuses {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut raw = Vec::new();
                let request = loop {
                    let mut chunk = [0; 4_096];
                    let count = stream.read(&mut chunk).await.expect("read");
                    raw.extend_from_slice(&chunk[..count]);
                    let text = String::from_utf8_lossy(&raw);
                    if let Some((head, body)) = text.split_once("\r\n\r\n")
                        && let Ok(mut body) = serde_json::from_str::<Value>(body)
                    {
                        let events = body["events"].as_array_mut().expect("events");
                        break Request {
                            head: head.to_owned(),
                            events: std::mem::take(events),
                        };
                    }
                };
                lock(&seen).push(request);
                let answer = format!(
                    "HTTP/1.1 {status} Test\r\nlocation: /elsewhere\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                stream.write_all(answer.as_bytes()).await.expect("answer");
            }
        });
        (url, requests)
    }

    fn telemetry(dir: &Path, endpoint: &str) -> Telemetry {
        let config =
            TelemetryConfig::new("sample-app", "1.0.0", dir, schema()).with_endpoint(endpoint);
        Telemetry::open(config).expect("open")
    }

    async fn wait_for(mut condition: impl FnMut() -> bool) {
        let waiting = async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        // Only a test that hangs gets this far, even on a busy computer.
        tokio::time::timeout(Duration::from_secs(60), waiting)
            .await
            .expect("in time");
    }

    #[tokio::test]
    async fn waiting_events_are_sent_in_batches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, requests) = server(&[200, 202, 204]).await;
        let telemetry = telemetry(dir.path(), &url);
        for number in 0..70 {
            telemetry.record("search_finished", json!({ "elapsed_ms": number }));
        }
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        let start = || telemetry.start_uploads_after(&scheduler, Duration::ZERO);
        start().expect("start");
        assert!(start().is_err(), "uploads run only once");
        wait_for(|| telemetry.status().waiting_events == 0).await;
        // An event that comes later wakes the task again.
        telemetry.record("search_finished", json!({ "elapsed_ms": 70 }));
        wait_for(|| telemetry.status().waiting_events == 0).await;
        assert_eq!(tasks.shutdown(GRACE).await, [""; 0]);

        let requests = lock(&requests);
        let counts: Vec<usize> = requests
            .iter()
            .map(|request| request.events.len())
            .collect();
        assert_eq!(counts, [50, 20, 1]);
        let head = requests[0].head.to_ascii_lowercase();
        assert!(
            head.starts_with("post /v1/apps/sample-app/events http/1.1"),
            "{head}"
        );
        assert!(head.contains("user-agent: sample-app/1.0.0"), "{head}");
        let sent: Vec<u64> = requests
            .iter()
            .flat_map(|request| &request.events)
            .map(|event| event["payload"]["elapsed_ms"].as_u64().expect("number"))
            .collect();
        assert!(sent.iter().copied().eq(0..=70), "{sent:?}");
    }

    #[tokio::test]
    async fn events_wait_when_the_server_has_a_problem() {
        let dir = tempfile::tempdir().expect("tempdir");
        for statuses in [&[503][..], &[404], &[302], &[]] {
            let (url, _) = server(statuses).await;
            let telemetry = telemetry(dir.path(), &url);
            telemetry.record("search_finished", json!({}));
            let waiting = telemetry.status().waiting_events;
            let tasks = TaskGroup::new();
            let scheduler = Scheduler::new(&tasks);
            telemetry
                .start_uploads_after(&scheduler, Duration::ZERO)
                .expect("start");
            wait_for(|| scheduler.status()[0].failures_in_a_row == 1).await;
            // New events do not lead to more requests while the server is in trouble.
            telemetry.record("search_finished", json!({}));
            tokio::time::sleep(Duration::from_millis(50)).await;
            let status = &scheduler.status()[0];
            assert_eq!((status.runs, status.running), (1, false));
            let error = status.last_error.as_deref().expect("error");
            assert!(!error.contains("127.0.0.1"), "{error}");
            assert_eq!(telemetry.status().waiting_events, waiting + 1);
            tasks.shutdown(GRACE).await;
        }
    }

    #[tokio::test]
    async fn events_that_a_server_refuses_do_not_block_others() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, requests) = server(&[422, 200]).await;
        let telemetry = telemetry(dir.path(), &url);
        for _ in 0..60 {
            telemetry.record("search_finished", json!({}));
        }
        let tasks = TaskGroup::new();
        telemetry
            .start_uploads_after(&Scheduler::new(&tasks), Duration::ZERO)
            .expect("start");
        wait_for(|| telemetry.status().waiting_events == 0).await;
        assert_eq!(lock(&requests).len(), 2);
        tasks.shutdown(GRACE).await;
    }

    #[tokio::test]
    async fn nothing_is_sent_after_telemetry_was_turned_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, requests) = server(&[200]).await;
        let telemetry = telemetry(dir.path(), &url);
        telemetry.record("search_finished", json!({}));
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        telemetry
            .start_uploads_after(&scheduler, Duration::from_millis(50))
            .expect("start");
        telemetry.set_enabled(false).expect("store");
        wait_for(|| scheduler.status()[0].runs == 1).await;
        assert!(lock(&requests).is_empty());
        tasks.shutdown(GRACE).await;
    }

    #[tokio::test]
    async fn turning_telemetry_off_stops_a_running_upload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let telemetry = telemetry(dir.path(), &url);
        telemetry.record("search_finished", json!({}));
        let tasks = TaskGroup::new();
        let scheduler = Scheduler::new(&tasks);
        telemetry
            .start_uploads_after(&scheduler, Duration::ZERO)
            .expect("start");
        // This server never answers.
        let (mut stream, _) = listener.accept().await.expect("accept");
        stream.read_u8().await.expect("start of the request");
        telemetry.set_enabled(false).expect("store");
        // The connection ends right away, and not only when the request takes too long.
        let end = async { while stream.read_u8().await.is_ok() {} };
        tokio::time::timeout(GRACE, end).await.expect("in time");
        wait_for(|| scheduler.status()[0].runs == 1).await;
        assert_eq!(scheduler.status()[0].failures_in_a_row, 0);
        tasks.shutdown(GRACE).await;
    }

    #[test]
    fn events_are_not_sent_without_encryption() {
        let uploader = |endpoint| TelemetryUploader::new(endpoint, "sample-app", "1.0.0");
        assert!(uploader("https://telemetry.example.com").is_ok());
        let error = uploader("http://telemetry.example.com").expect_err("anyone could read them");
        assert!(matches!(error, TelemetryError::InsecureEndpoint), "{error}");
    }
}
