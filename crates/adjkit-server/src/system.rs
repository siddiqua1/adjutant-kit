//! Routes that every application has, below `/api/system/`.

use std::path::{Component, PathBuf, Prefix};
use std::sync::Arc;
use std::time::Duration;

use adjkit_core::{DataDirError, DataDirInfo, SettingScope, SettingValue, SettingsSnapshot};
use adjkit_obs::logging::{LogFilterError, log_dir, log_prefix};
use adjkit_obs::telemetry::{HardwareSummary, TelemetryStatus};
use adjkit_obs::{DiagnosticsBuilder, DiagnosticsBundle, DiagnosticsError, TelemetryEvent};
use adjkit_sched::{JobId, JobInfo, TaskStatus};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::site::AddDiagnostics;
use crate::{ApiError, ApiJson, Assets, CLIENT_JS, Host, HostInfo, StopReason};

const RECENT_LOGS: Duration = Duration::from_hours(24);
/// Most events that the preview of waiting telemetry shows.
const MAX_WAITING_SHOWN: usize = 100;

#[derive(Clone)]
struct System {
    host: Host,
    diagnostics: Arc<[AddDiagnostics]>,
}

pub(crate) fn routes(host: Host, diagnostics: Vec<AddDiagnostics>) -> Router {
    #[cfg(feature = "updates")]
    let updates = crate::updates::routes(&host);
    #[cfg(not(feature = "updates"))]
    let updates = Router::new();
    Router::new()
        .route("/health", get(health))
        .route("/client.js", get(client))
        .route("/events", get(events))
        .route("/state/{*topic}", get(state))
        .route("/jobs", get(jobs))
        .route("/jobs/{id}", get(job).delete(cancel_job))
        .route("/jobs/{id}/result", get(job_result))
        .route("/jobs/{id}/stop", post(stop_job))
        .route("/tasks", get(tasks))
        .route("/tasks/{name}/run", post(run_task))
        .route("/settings", get(settings).post(change_setting))
        .route("/telemetry", get(telemetry).post(change_telemetry))
        .route("/telemetry/waiting", get(waiting_telemetry))
        .route("/data-dir", get(data_dir).post(move_data_dir))
        .route("/diagnostics", get(download_diagnostics))
        .route("/log-filter", post(change_log_filter))
        .route("/restart", post(restart))
        .route("/exit", post(exit))
        .with_state(System {
            host,
            diagnostics: diagnostics.into(),
        })
        .merge(updates)
}

async fn health(State(system): State<System>) -> Json<HostInfo> {
    Json(HostInfo::clone(&system.host.info))
}

async fn client() -> Response {
    const PATH: &str = "/client.js";
    const FILE: Assets =
        Assets::new(&[(PATH, "text/javascript; charset=utf-8", CLIENT_JS.as_bytes())]);
    FILE.serve(PATH)
}

#[derive(Deserialize)]
struct EventsQuery {
    /// Topics separated by commas.
    topics: Option<String>,
}

async fn events(State(system): State<System>, Query(query): Query<EventsQuery>) -> Response {
    let topics = query
        .topics
        .map(|topics| topics.split(',').map(str::to_owned).collect());
    system.host.live.events(topics, system.host.tasks.token())
}

async fn state(
    State(system): State<System>,
    Path(topic): Path<String>,
) -> Result<Response, ApiError> {
    let json = system
        .host
        .live
        .get(&topic)
        .ok_or_else(|| ApiError::not_found("there is no such topic"))?;
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        json.to_string(),
    )
        .into_response())
}

async fn jobs(State(system): State<System>) -> Json<Vec<JobInfo>> {
    Json(system.host.jobs.jobs())
}

fn find_job(system: &System, id: &str) -> Result<JobInfo, ApiError> {
    system
        .host
        .jobs
        .job(&JobId::from(id))
        .ok_or_else(|| ApiError::not_found("there is no such job"))
}

async fn job(
    State(system): State<System>,
    Path(id): Path<String>,
) -> Result<Json<JobInfo>, ApiError> {
    find_job(&system, &id).map(Json)
}

async fn job_result(
    State(system): State<System>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let job = find_job(&system, &id)?;
    let result = system
        .host
        .jobs
        .result(&job.id)
        .ok_or_else(|| ApiError::not_found("this job has no result"))?;
    Ok(Json(&*result).into_response())
}

/// Ends a job early but keeps what it found so far.
async fn stop_job(
    State(system): State<System>,
    Path(id): Path<String>,
) -> Result<Json<JobInfo>, ApiError> {
    let job = find_job(&system, &id)?;
    system.host.jobs.stop(&job.id);
    find_job(&system, &id).map(Json)
}

async fn cancel_job(
    State(system): State<System>,
    Path(id): Path<String>,
) -> Result<Json<JobInfo>, ApiError> {
    let job = find_job(&system, &id)?;
    system.host.jobs.cancel(&job.id);
    find_job(&system, &id).map(Json)
}

async fn tasks(State(system): State<System>) -> Json<Vec<TaskStatus>> {
    Json(system.host.scheduler.status())
}

async fn run_task(
    State(system): State<System>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    if system.host.scheduler.trigger(&name) {
        Ok(StatusCode::ACCEPTED)
    } else {
        Err(ApiError::not_found("there is no such task"))
    }
}

async fn settings(State(system): State<System>) -> Json<SettingsSnapshot> {
    Json(system.host.settings.snapshot())
}

#[derive(Deserialize)]
struct SettingChange {
    #[serde(flatten)]
    scope: SettingScope,
    key: String,
    /// Without a value, the setting goes back to its default.
    #[serde(default)]
    value: Option<SettingValue>,
}

async fn change_setting(
    State(system): State<System>,
    ApiJson(change): ApiJson<SettingChange>,
) -> Result<Json<SettingsSnapshot>, ApiError> {
    use adjkit_core::SettingError;

    let settings = system.host.settings;
    settings
        .set(change.scope, &change.key, change.value)
        .map_err(|error| match error {
            SettingError::UnknownKey { .. } => ApiError::not_found(error.to_string()),
            SettingError::Io(_) => ApiError::internal(error),
            _ => ApiError::bad_request(error.to_string()),
        })?;
    Ok(Json(settings.snapshot()))
}

async fn telemetry(State(system): State<System>) -> Json<TelemetryStatus> {
    Json(system.host.telemetry.status())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TelemetryChange {
    enabled: Option<bool>,
    #[serde(default)]
    notice_dismissed: bool,
}

async fn change_telemetry(
    State(system): State<System>,
    ApiJson(change): ApiJson<TelemetryChange>,
) -> Result<Json<TelemetryStatus>, ApiError> {
    let telemetry = system.host.telemetry;
    if let Some(enabled) = change.enabled {
        telemetry.set_enabled(enabled).map_err(ApiError::internal)?;
    }
    if change.notice_dismissed {
        telemetry.dismiss_notice().map_err(ApiError::internal)?;
    }
    let status = telemetry.status();
    system.host.live.publish("telemetry", &status);
    Ok(Json(status))
}

/// Shows people exactly what would be sent.
async fn waiting_telemetry(State(system): State<System>) -> Json<Vec<TelemetryEvent>> {
    Json(system.host.telemetry.waiting(MAX_WAITING_SHOWN))
}

async fn data_dir(State(system): State<System>) -> Json<DataDirInfo> {
    Json(system.host.info.data_dir.clone())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveDataDir {
    target: PathBuf,
}

#[derive(Serialize)]
struct Moved {
    data_dir: DataDirInfo,
    restarting: bool,
}

/// Copies the data to another folder and restarts the application, which then uses that folder.
async fn move_data_dir(
    State(system): State<System>,
    ApiJson(request): ApiJson<MoveDataDir>,
) -> Result<Json<Moved>, ApiError> {
    if is_elsewhere(&request.target) {
        let hint = "choose a folder on this computer, or start the application with `--data-dir`";
        return Err(ApiError::bad_request(hint));
    }
    let host = system.host.clone();
    let data_dir = tokio::task::spawn_blocking(move || host.move_data_dir(&request.target))
        .await
        .map_err(ApiError::internal)?
        .map_err(|error| match error {
            DataDirError::PortableRelocationUnsupported | DataDirError::ChosenAtStart => {
                ApiError::conflict(error.to_string())
            }
            DataDirError::InvalidTarget(_) => ApiError::bad_request(error.to_string()),
            _ => ApiError::internal(error),
        })?;
    system.host.request_stop(StopReason::Restart);
    Ok(Json(Moved {
        data_dir,
        restarting: true,
    }))
}

/// Says whether a path leads to another computer, such as `\\server\share`, or to a device.
///
/// Windows logs in to every computer whose folders it opens, and the data would be sent there. So
/// this is only possible for people who can start the application, not for every request.
fn is_elsewhere(path: &std::path::Path) -> bool {
    // Windows knows more ways to write these paths than Rust, such as `\\server\\share`.
    let Ok(path) = std::path::absolute(path) else {
        return true;
    };
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogFilterChange {
    filter: String,
}

async fn change_log_filter(
    State(system): State<System>,
    ApiJson(change): ApiJson<LogFilterChange>,
) -> Result<StatusCode, ApiError> {
    system
        .host
        .log_filter
        .set(&change.filter)
        .map_err(|error| match error {
            LogFilterError::Invalid(_) => ApiError::bad_request(error.to_string()),
            LogFilterError::NotInstalled => ApiError::conflict(error.to_string()),
        })?;
    tracing::info!(filter = change.filter, "changed what is logged");
    Ok(StatusCode::NO_CONTENT)
}

async fn restart(State(system): State<System>) -> StatusCode {
    system.host.request_stop(StopReason::Restart);
    StatusCode::ACCEPTED
}

async fn exit(State(system): State<System>) -> StatusCode {
    system.host.request_stop(StopReason::Exit);
    StatusCode::ACCEPTED
}

async fn download_diagnostics(State(system): State<System>) -> Result<Response, ApiError> {
    let bundle = tokio::task::spawn_blocking(move || build_diagnostics(&system))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    let headers = [
        (header::CONTENT_TYPE, "application/zip".to_owned()),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", bundle.filename),
        ),
        (header::CACHE_CONTROL, "no-store".to_owned()),
    ];
    Ok((headers, bundle.bytes).into_response())
}

fn build_diagnostics(system: &System) -> Result<DiagnosticsBundle, DiagnosticsError> {
    let host = &system.host;
    let update = if cfg!(feature = "updates") {
        "update.json     newest version and data\n"
    } else {
        ""
    };
    let readme = format!(
        "Diagnostics of {} {}\n\n\
         This archive helps to find out what went wrong. Everything in it was checked for\n\
         private data, and your home folder is shown as <HOME>. You can read every file\n\
         before you share it.\n\n\
         host.json       version of the application and where its data is\n\
         system.json     operating system, processor, and memory\n\
         activity.json   what the application did recently\n\
         jobs.json       recent calculations\n\
         tasks.json      work that happens regularly\n\
         settings.json   settings\n\
         telemetry.json  whether usage statistics are sent\n\
         {update}\
         logs/           technical log of the last day\n",
        host.info.name, host.info.build.version
    );
    let mut bundle = DiagnosticsBuilder::new(&host.info.app_id, Arc::clone(&host.redaction));
    bundle
        .add_text("README.txt", readme)?
        .add_redacted_json("host.json", &*host.info)?
        .add_redacted_json("system.json", &HardwareSummary::detect())?
        .add_redacted_json("activity.json", &host.activity.recent())?
        .add_redacted_json("jobs.json", &host.jobs.jobs())?
        .add_redacted_json("tasks.json", &host.scheduler.status())?
        .add_redacted_json("settings.json", &host.settings.snapshot().values)?
        .add_redacted_json("telemetry.json", &host.telemetry.status())?
        .add_recent_logs(
            &log_dir(host.data_dir()),
            &log_prefix(&host.info.app_id),
            RECENT_LOGS,
        )?;
    #[cfg(feature = "updates")]
    bundle.add_redacted_json("update.json", &host.updater.status())?;
    for add in &*system.diagnostics {
        add(&mut bundle)?;
    }
    bundle.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_on_other_computers_are_recognized() {
        for path in [
            r"\\server\share\data",
            r"\\server\\share\data",
            "//server/share/data",
            r"/\server/share",
            r"\\?\UNC\server\share",
            r"\\.\pipe\data",
            "NUL",
        ] {
            // Other systems have no such paths.
            assert_eq!(is_elsewhere(path.as_ref()), cfg!(windows), "{path}");
        }
        for path in [r"D:\Data", r"\\?\D:\Data", "D:Data", "/data", "data"] {
            assert!(!is_elsewhere(path.as_ref()), "{path}");
        }
        assert!(is_elsewhere("".as_ref()));
    }
}
