//! A small companion application that shows how the parts of the kit fit together.
//!
//! It counts prime numbers, which stands for any calculation that takes a while. Everything else
//! comes from the kit: progress on every open page, settings, regular work, the activity list,
//! telemetry, diagnostics, logs, updates, and restarts.

mod primes;

use std::time::Duration;

use adjkit_compute::{CpuLimits, CpuPool};
use adjkit_core::{
    AppIdentity, PluginId, SettingDescriptor, SettingKind, SettingScope, SettingTier, SettingValue,
    build_info,
};
use adjkit_obs::telemetry::FieldRule;
use adjkit_obs::{Activity, TelemetrySchema};
use adjkit_sched::{Job, JobId, Lane, LaneConfig, Schedule, SubmitError, WhenBusy};
use adjkit_server::{
    ApiError, Host, HostConfig, HostOptions, SetupError, Site, UpdateSource, embedded_ui,
};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;

use crate::primes::Count;

const PORT: u16 = 8790;
const MILLIONS: &str = "millions";
const DEFAULT_MILLIONS: i64 = 50;
const HOUR: Duration = Duration::from_hours(1);

fn plugin() -> PluginId {
    PluginId::new("example-plugin").expect("a valid id")
}

/// Describes the application to the kit.
///
/// # Panics
///
/// Panics if the application was built with a malformed key for updates.
#[must_use]
pub fn config(options: HostOptions) -> HostConfig {
    let app = AppIdentity::new("sample-app", "Sample Companion");
    let mut config = HostConfig::new(app, build_info!(), PORT);
    config.options = options;
    config
        .settings
        .register(SettingDescriptor {
            key: MILLIONS.to_owned(),
            scope: SettingScope::Plugin(plugin()),
            tier: SettingTier::Basic,
            label: "Count up to (in millions)".to_owned(),
            summary: "Larger numbers take longer.".to_owned(),
            explanation: String::new(),
            kind: SettingKind::Integer {
                min: Some(1),
                max: Some(1000),
            },
            default: SettingValue::Integer(DEFAULT_MILLIONS),
            requires_restart: false,
        })
        .expect("a valid setting");
    // Only what is listed here can ever be sent.
    config.telemetry_schema = TelemetrySchema::default().event(
        "calculation_ended",
        [
            ("millions", FieldRule::Integer),
            ("is_complete", FieldRule::Bool),
        ],
    );
    config.updates = update_source();
    config
}

/// Returns where new versions come from.
///
/// Only official builds know that, because these variables are set while they are built. All
/// others never look for updates.
fn update_source() -> Option<UpdateSource> {
    let server = option_env!("SAMPLE_APP_RELEASE_SERVER")?;
    let key = option_env!("SAMPLE_APP_RELEASE_KEY")?;
    let key = key.parse().expect("a public key");
    Some(UpdateSource::new(server, [key]))
}

/// Starts the work of the application and returns what it offers over HTTP.
///
/// # Errors
///
/// Returns an error if two parts of the application use the same name for their regular work.
pub fn start(host: &Host) -> Result<Site, SetupError> {
    let calculator = Calculator {
        // One calculation at a time. A second one is refused, and the page says why.
        lane: host
            .jobs
            .lane("primes", LaneConfig::single(WhenBusy::Reject)),
        threads: CpuPool::new(CpuLimits::detect(1 << 20)),
        host: host.clone(),
    };

    let regular = calculator.clone();
    host.scheduler.add(
        "count-again",
        Schedule::every(HOUR).first_after(HOUR),
        move |_| {
            let started = regular.start();
            async move { started.map(drop) }
        },
    )?;

    let api = Router::new()
        .route("/calculations", post(start_calculation))
        .with_state(calculator);
    Ok(Site::new()
        .main_plugin(plugin(), api)
        .assets(embedded_ui!())
        .diagnostics(|bundle| {
            bundle.add_json("example.json", &json!({ "smallest_prime": 2 }))?;
            Ok(())
        }))
}

async fn start_calculation(
    State(calculator): State<Calculator>,
) -> Result<(StatusCode, Json<JobId>), ApiError> {
    Ok((StatusCode::ACCEPTED, Json(calculator.start()?)))
}

#[derive(Clone)]
struct Calculator {
    host: Host,
    lane: Lane,
    threads: CpuPool,
}

impl Calculator {
    /// Starts to count. Open pages show the progress without any further code.
    fn start(&self) -> Result<JobId, SubmitError> {
        let setting = self
            .host
            .settings
            .get(&SettingScope::Plugin(plugin()), MILLIONS);
        let millions = match setting {
            Ok(SettingValue::Integer(millions)) => millions.unsigned_abs(),
            _ => DEFAULT_MILLIONS.unsigned_abs(),
        };
        let job = Job::new(format!("Count primes up to {millions} million")).for_plugin(plugin());
        let calculator = self.clone();
        let handle = self.lane.submit_blocking(job, move |context| {
            let limit = millions * 1_000_000;
            let count = calculator.threads.run(|| primes::count(limit, &context))?;
            calculator.finish(count);
            Ok(count)
        })?;
        Ok(handle.id().clone())
    }

    fn finish(&self, count: Count) {
        let detail = format!(
            "{} primes among {} million numbers",
            count.primes,
            count.checked / 1_000_000
        );
        let host = &self.host;
        host.activity
            .record(Activity::ok("calculation", "primes", detail));
        host.live.for_plugin(&plugin()).publish("latest", &count);
        host.telemetry.for_plugin(plugin()).record(
            "calculation_ended",
            json!({
                "millions": count.limit / 1_000_000,
                "is_complete": count.checked == count.limit,
            }),
        );
    }
}
