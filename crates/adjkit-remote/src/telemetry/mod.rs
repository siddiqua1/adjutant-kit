//! Receives telemetry events of one application.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adjkit_core::RedactionPolicy;
use adjkit_core::time::today_utc_days;
use adjkit_obs::TelemetryEvent;
use adjkit_obs::telemetry::MAX_EVENT_BYTES;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequest as _, Request, State};
use axum::http::header::{CACHE_CONTROL, RETRY_AFTER};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::config::IngestConfig;
use crate::error::{ApiError, blocking};
use crate::limit::{RateLimiter, sender};
use crate::{RemoteError, lock};
use store::{EventStore, StoreError};

mod store;

const FOLDER: &str = "telemetry";
/// How long a request may take to arrive.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// Requests that are checked and stored at the same time.
const MAX_CONCURRENT: usize = 16;

/// Accepts events that fit the schema and contain nothing private.
struct Ingest {
    app_id: String,
    config: IngestConfig,
    policy: RedactionPolicy,
    store: Mutex<EventStore>,
    limiter: RateLimiter,
    trusted_proxies: usize,
    permits: Arc<Semaphore>,
}

/// The body of a request.
///
/// The events stay text until their size was checked, because small values can need a hundred
/// times more memory than their text.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch<'a> {
    #[serde(borrow)]
    events: Vec<&'a RawValue>,
}

/// Tells the sender what happened to a batch.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Report {
    /// Events that were stored.
    accepted: usize,
    /// Events that were already there.
    duplicates: usize,
    /// Events that will never be accepted.
    refused: usize,
    /// Why the first of them was refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Creates the routes of an application that sends telemetry. `dir` is its folder.
pub(crate) fn routes(
    app_id: &str,
    config: &IngestConfig,
    dir: &Path,
    trusted_proxies: usize,
) -> Result<Router, RemoteError> {
    let ingest = Ingest::open(
        app_id,
        config.clone(),
        dir,
        trusted_proxies,
        today_utc_days(),
    )?;
    let max_body_bytes = DefaultBodyLimit::max(config.max_body_bytes);
    Ok(Router::new()
        .route("/events", post(receive).layer(max_body_bytes))
        .route("/stats", get(stats))
        .with_state(Arc::new(ingest)))
}

async fn receive(
    State(ingest): State<Arc<Ingest>>,
    request: Request,
) -> Result<Response, ApiError> {
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
    let peer = peer.map(|ConnectInfo(address)| *address);
    let sender = sender(request.headers(), peer, ingest.trusted_proxies);
    // Before reading anything, so that refusing is cheap.
    if !ingest.limiter.allow(sender, Instant::now()) {
        let error = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too many requests");
        return Ok(([(RETRY_AFTER, "60")], error).into_response());
    }
    let body = timeout(BODY_TIMEOUT, Bytes::from_request(request, &())).await;
    let body = body
        .map_err(|_| ApiError::new(StatusCode::REQUEST_TIMEOUT, "the request is too slow"))?
        .map_err(|error| ApiError::new(error.status(), error.body_text()))?;
    // Only now, so that slow senders do not block the others.
    let permit = Arc::clone(&ingest.permits).try_acquire_owned();
    let permit = permit
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "too much work right now"))?;
    let report = blocking(move || {
        let _permit = permit;
        ingest.take(&body, today_utc_days())
    })
    .await?;
    // Some accepted events are enough, because the sender must not repeat the whole batch.
    let status = if report.accepted + report.duplicates > 0 {
        StatusCode::ACCEPTED
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    Ok((status, Json(report)).into_response())
}

async fn stats(State(ingest): State<Arc<Ingest>>) -> Result<Response, ApiError> {
    let stats = blocking(move || {
        let stats = lock(&ingest.store).stats(today_utc_days());
        stats.map_err(ApiError::internal)
    });
    let cache = HeaderValue::from_static("public, max-age=60");
    Ok(([(CACHE_CONTROL, cache)], Json(stats.await?)).into_response())
}

impl Ingest {
    fn open(
        app_id: &str,
        config: IngestConfig,
        dir: &Path,
        trusted_proxies: usize,
        today: i64,
    ) -> Result<Self, RemoteError> {
        let dir = dir.join(FOLDER);
        let store = EventStore::open(dir.clone(), config.max_total_bytes, config.keep_days, today);
        Ok(Self {
            app_id: app_id.to_owned(),
            policy: RedactionPolicy::standard(),
            store: Mutex::new(store.map_err(RemoteError::io(dir))?),
            limiter: RateLimiter::new(config.requests_per_minute),
            trusted_proxies,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT)),
            config,
        })
    }

    /// Checks a batch and stores what is good.
    fn take(&self, body: &[u8], today: i64) -> Result<Report, ApiError> {
        let bad_request = |message: &str| ApiError::new(StatusCode::BAD_REQUEST, message);
        let Ok(batch) = serde_json::from_slice::<Batch>(body) else {
            return Err(bad_request(r#"expected {"events": […]}"#));
        };
        if batch.events.is_empty() {
            return Err(bad_request("there are no events"));
        }
        let max_events = self.config.max_events_per_request;
        if batch.events.len() > max_events {
            let message = format!("a request can have up to {max_events} events");
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, message));
        }

        let mut report = Report::default();
        let mut events = Vec::with_capacity(batch.events.len());
        for event in batch.events {
            match self.check(event.get(), today) {
                Ok(event) => events.push(event),
                Err(reason) => {
                    report.refused += 1;
                    report.error.get_or_insert(reason);
                }
            }
        }
        let stored = lock(&self.store).add(&events, today);
        let stored = stored.map_err(|error| match error {
            StoreError::Full => {
                tracing::error!(app_id = self.app_id, "there is no space for more events");
                ApiError::new(StatusCode::INSUFFICIENT_STORAGE, error.to_string())
            }
            StoreError::Io(error) => ApiError::internal(error),
        })?;
        report.accepted = stored.new;
        report.duplicates = stored.duplicates;
        tracing::debug!(
            app_id = self.app_id,
            accepted = report.accepted,
            duplicates = report.duplicates,
            refused = report.refused,
            "received events"
        );
        Ok(report)
    }

    /// Returns the event and the line to store, or why it is refused.
    fn check(&self, event: &str, today: i64) -> Result<(TelemetryEvent, String), String> {
        if event.len() > MAX_EVENT_BYTES {
            return Err("this event is too large".to_owned());
        }
        // The reason from the parser may repeat something private.
        let event: TelemetryEvent =
            serde_json::from_str(event).map_err(|_| "this is not an event".to_owned())?;
        let line = event.check(&self.config.events, &self.policy);
        let line = line.map_err(|error| error.to_string())?;
        // One server receives the events of several applications.
        if event.app_id != self.app_id {
            return Err("this event is from another application".to_owned());
        }
        // The clock of the sender may be wrong. Close to midnight, it may already be tomorrow.
        let first = today - i64::from(self.config.keep_days);
        let is_plausible = store::parse_day(&event.observed_day)
            .is_some_and(|day| (first..=today + 1).contains(&day));
        if !is_plausible {
            return Err("this event is too old or from the future".to_owned());
        }
        Ok((event, line))
    }
}

#[cfg(test)]
mod tests {
    use adjkit_core::random_id;
    use adjkit_core::time::utc_today;
    use adjkit_obs::TelemetrySchema;
    use adjkit_obs::telemetry::FieldRule;
    use serde_json::{Value, json};

    use super::*;

    const TODAY: i64 = 20_000;

    fn ingest(dir: &Path) -> Ingest {
        let note = FieldRule::text(2 * MAX_EVENT_BYTES);
        let events = TelemetrySchema::new().event("started", [("note", note)]);
        let config = IngestConfig {
            events,
            max_events_per_request: 10,
            keep_days: 30,
            ..IngestConfig::default()
        };
        Ingest::open("sample-app", config, dir, 0, TODAY).expect("open")
    }

    fn event(day: &str, note: &str) -> Value {
        json!({
            "schema_version": 1,
            "event_id": random_id(),
            "run_id": random_id(),
            "observed_day": day,
            "app_id": "sample-app",
            "app_version": "1.0.0",
            "event_kind": "started",
            "payload": { "note": note }
        })
    }

    fn take(ingest: &Ingest, events: &[Value]) -> Result<Report, StatusCode> {
        let body = json!({ "events": events }).to_string();
        let report = ingest.take(body.as_bytes(), TODAY);
        report.map_err(|error| error.status)
    }

    #[test]
    fn one_bad_event_does_not_cost_the_good_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ingest = ingest(dir.path());
        let good = event("2024-10-04", "fine");
        let with = |field: &str, value: Value| {
            let mut event = event("2024-10-04", "fine");
            event[field] = value;
            event
        };
        let bad = [
            ("not an event", json!("event")),
            ("not an event", with("account", json!("acct-alpha"))),
            ("schema_version", with("schema_version", json!(2))),
            ("other", with("event_kind", json!("other"))),
            ("other", with("payload", json!({ "other": 1 }))),
            ("private", event("2024-10-04", "C:\\Users\\someone\\file")),
            ("another application", with("app_id", json!("other-app"))),
            ("too old", event("2024-09-03", "31 days ago")),
            ("future", event("2024-10-06", "the day after tomorrow")),
            (
                "too large",
                event("2024-10-04", &"x".repeat(MAX_EVENT_BYTES)),
            ),
        ];
        for (expected, bad) in &bad {
            let report = take(&ingest, std::slice::from_ref(bad)).expect("report");
            assert_eq!((report.accepted, report.refused), (0, 1), "{expected}");
            let error = report.error.expect("reason");
            assert!(error.contains(expected), "{error}");
            assert!(
                !error.contains("acct-alpha") && !error.contains("someone"),
                "{error}"
            );
        }
        let bad = bad.into_iter().map(|(_, event)| event);
        let mut batch: Vec<Value> = bad.take(9).collect();
        batch.insert(4, good.clone());
        let report = take(&ingest, &batch).expect("report");
        assert_eq!((report.accepted, report.refused), (1, 9));
        let report = take(&ingest, &[good]).expect("report");
        assert_eq!((report.accepted, report.duplicates), (0, 1));
        let edges = ["2024-09-04", "2024-10-05"].map(|day| event(day, "just in time"));
        assert_eq!(take(&ingest, &edges).expect("report").accepted, 2);

        let path = dir.path().join("telemetry").join("events-2024-10-04.jsonl");
        let stored = std::fs::read_to_string(path).expect("read");
        assert_eq!(stored.lines().count(), 3);
        assert!(
            !stored.contains("someone") && !stored.contains("other"),
            "{stored}"
        );
    }

    #[tokio::test]
    async fn too_much_work_is_put_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ingest = Arc::new(ingest(dir.path()));
        let send = async || {
            let events = [event(&utc_today(), "")];
            let request = Request::new(json!({ "events": events }).to_string().into());
            let response = receive(State(Arc::clone(&ingest)), request).await;
            response.map_or_else(|error| error.status, |response| response.status())
        };
        let permits = Arc::clone(&ingest.permits);
        let work = permits.try_acquire_many_owned(16).expect("idle");
        assert_eq!(send().await, StatusCode::SERVICE_UNAVAILABLE);
        drop(work);
        assert_eq!(send().await, StatusCode::ACCEPTED);
    }

    #[test]
    fn requests_that_make_no_sense_are_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ingest = ingest(dir.path());
        for body in [
            "",
            "[]",
            "{}",
            r#"{ "events": [], "sender": 1 }"#,
            r#"{ "events": [] }"#,
        ] {
            let error = ingest.take(body.as_bytes(), TODAY).expect_err(body);
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{body}");
        }
        let events: Vec<Value> = (0..11).map(|_| event("2024-10-04", "")).collect();
        assert_eq!(take(&ingest, &events), Err(StatusCode::PAYLOAD_TOO_LARGE));
        assert_eq!(take(&ingest, &events[1..]).expect("report").accepted, 10);
    }
}
