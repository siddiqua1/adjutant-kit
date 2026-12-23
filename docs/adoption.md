# Moving an application to the kit

This guide is for applications that already have their own version of what the kit offers. Take one step at a time. The application works after each of them, and the old code of that step can go.

| Step | Takes the place of | Crates |
| --- | --- | --- |
| [1](#1-names-version-and-data-folder) | Names, version information, data folder | `adjkit-core`, `adjkit-build` |
| [2](#2-logs) | Log setup, removal of private data | `adjkit-core`, `adjkit-obs` |
| [3](#3-diagnostics) | Archive for bug reports | `adjkit-obs` |
| [4](#4-telemetry) | Usage statistics | `adjkit-obs` |
| [5](#5-background-work) | Timers, background tasks, long calculations | `adjkit-sched`, `adjkit-compute` |
| [6](#6-web-server) | Web server, from start to restart | `adjkit-server` |
| [7](#7-updates) | Updater and release server | `adjkit-release`, `adjkit-remote` |
| [8](#8-captured-traffic) | Proxy, certificates, recordings, devices | `adjkit-net`, `adjkit-android` |

Steps 1 to 4 do not touch the web server and are easy to check, so they are a good start. Step 6 removes the most code, and is easier once the others are done. The [sample application](../examples/sample-companion) shows how everything looks in the end.

The code in this guide is part of the tests of the kit, so it always compiles.

## 1. Names, version, and data folder

People who update must find their data again. So if the application used other names than the ones that follow from its id, keep the old ones:

```rust
use adjkit_core::AppIdentity;

let mut app = AppIdentity::new("sample-app", "Sample App");
app.dir_name = "SampleApp".to_owned();
app.portable_dir_name = "sample-data".to_owned();
app.env_prefix = "SAMPLE".to_owned();
```

The data folder needs a list of everything that has to come along when a person moves it. Only folders are copied, so a file that lies directly in the data folder has to move into one.

Existing pages and scripts may expect more fields than the kit has. A struct around the kit's one keeps them working:

```rust
use std::path::{Path, PathBuf};

use adjkit_core::{AppIdentity, DataDirError, DataDirInfo, DataDirSpec, resolve_data_dir};
use serde::Serialize;

#[derive(Serialize)]
struct AppDataDir {
    #[serde(flatten)]
    base: DataDirInfo,
    recordings: PathBuf,
}

fn find_data_dir(app: &AppIdentity, chosen: Option<&Path>) -> Result<AppDataDir, DataDirError> {
    let mut spec = DataDirSpec::new(&app.dir_name, &app.portable_dir_name);
    spec.env_override_var = Some(format!("{}_DATA_DIR", app.env_prefix));
    spec.mutable_subdirs = ["config", "recordings"].map(str::to_owned).to_vec();
    let base = resolve_data_dir(&spec, chosen)?;
    Ok(AppDataDir { recordings: base.data_dir.join("recordings"), base })
}
```

If the file that remembers a moved folder is damaged, this is an error, and the application should end with it. Going on with an empty folder would look as if everything was lost.

Private keys do not move along. They belong in `DataDirInfo::private_dir`, which is always in the profile of the person. Windows lets nobody else read it, while a folder such as `D:\Data` is often open to every account of the computer.

`relocate_data_dir` is strict. It refuses to move the data to where it already is, and it refuses to move anything if the folder comes from the command line or an environment variable, because the new place would be forgotten at the next start.

Version information comes from the build script, with `adjkit-build` as a build dependency:

```rust,no_run
// build.rs, with the paths of the repository and of the finished web files
fn main() {
    adjkit_build::emit_build_info("../..");
    adjkit_build::embed_ui("../../frontend/dist");
}
```

`adjkit_core::build_info!()` then returns it. A build that is not from a clean checkout says so, even if a file was changed after the last build.

## 2. Logs

One `RedactionPolicy` describes what is private. Use the same one for logs, diagnostics, telemetry, and recordings. It knows common credentials and hides the folder of the user. Add what only this application knows:

```rust
use std::path::Path;
use std::sync::Arc;

use adjkit_core::RedactionPolicy;
use adjkit_obs::{LogConfig, LogGuard, init_logging};

fn start_logging(data_dir: &Path) -> (Arc<RedactionPolicy>, LogGuard) {
    let policy = RedactionPolicy::for_current_user()
        // Names of fields and headers, such as `giftVoucher`.
        .with_deny_key_part("voucher")
        .with_deny_substring("x-sample-session");
    let policy = Arc::new(policy);
    let config = LogConfig {
        redaction: Arc::clone(&policy),
        ..LogConfig::new("sample-app", "info,sample_app=debug")
    };
    (policy, init_logging(data_dir, &config))
}
```

- Keep the guard until the end of `main`. Otherwise, the last lines are missing.
- Only what goes through `tracing` is redacted and reaches the file. Replace `println!` and `eprintln!` in code that runs in the background.
- The files are called `<app_id>.log.YYYY-MM-DD`. The kit does not delete files with other names.

## 3. Diagnostics

```rust
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use adjkit_core::RedactionPolicy;
use adjkit_obs::logging::{log_dir, log_prefix};
use adjkit_obs::{DiagnosticsBuilder, DiagnosticsBundle, DiagnosticsError};
use serde_json::Value;

fn diagnostics(
    data_dir: &Path,
    policy: Arc<RedactionPolicy>,
    state: &Value,
) -> Result<DiagnosticsBundle, DiagnosticsError> {
    let day = Duration::from_hours(24);
    let mut bundle = DiagnosticsBuilder::new("sample-app", policy);
    bundle.add_redacted_json("state.json", state)?;
    bundle.add_recent_logs(&log_dir(data_dir), &log_prefix("sample-app"), day)?;
    bundle.build()
}
```

The methods with `redacted` in their name remove private data. The others expect that there is none, and `build` checks this: if anything private is left, there is no archive at all. An error here is therefore a bug in the application and not something to ignore.

## 4. Telemetry

The application decides what it records. The kit takes care of the choice of the person, of storing, and of sending.

1. List every event and field in a `TelemetrySchema`. Nothing else can be sent.
2. Describe the fields with one struct that can be serialized. A field that does not apply can be `None`.
3. Keep the choice that people made earlier. This matters most for those who turned telemetry off.

```rust
use std::path::Path;

use adjkit_obs::telemetry::FieldRule;
use adjkit_obs::{Telemetry, TelemetryConfig, TelemetryError, TelemetrySchema};
use serde::Serialize;

#[derive(Serialize)]
struct SearchEnded {
    elapsed_ms: u64,
    mode: Option<&'static str>,
}

fn open_telemetry(
    data_dir: &Path,
    server: &str,
    was_enabled: bool,
    forced_off: bool,
) -> Result<Telemetry, TelemetryError> {
    let schema = TelemetrySchema::new().event(
        "search_ended",
        [
            ("elapsed_ms", FieldRule::Integer),
            ("mode", FieldRule::one_of(["fast", "exact"])),
        ],
    );
    let version = env!("CARGO_PKG_VERSION");
    let mut config =
        TelemetryConfig::new("sample-app", version, data_dir, schema).with_endpoint(server);
    // Only counts until the person decides again.
    config.on_by_default = was_enabled;
    // For a command line option such as `--no-telemetry`.
    config.forced_off = forced_off;
    Telemetry::open(config)
}

fn search_ended(telemetry: &Telemetry, elapsed_ms: u64) {
    telemetry.record("search_ended", SearchEnded { elapsed_ms, mode: Some("fast") });
}
```

`Telemetry::start_uploads` sends the events in the background. The address of the server has to start with `https://`; only one on this computer may do without. The server gets the same schema as JSON, see [remote-server.md](remote-server.md).

Installed copies of older versions keep sending their old format to the old address. Leave the old server running until hardly anyone uses them.

## 5. Background work

Everything that runs in the background belongs to one `TaskGroup`. Its `shutdown` asks all of it to stop and waits for it, which takes the place of a channel for each task.

| What there is now | What to use |
| --- | --- |
| `tokio::spawn` and a channel that says when to stop | `TaskGroup::spawn` with `TaskGroup::token` |
| A loop with `sleep` | `Scheduler` with `Schedule::every` |
| Waiting longer after every failure | `Schedule::retry` with a `BackoffPolicy` |
| Saving a file after every change | `Debouncer` |
| A flag or semaphore, so that only one calculation runs | A lane with `LaneConfig::single` |
| A new calculation that replaces the running one | `WhenBusy::Replace` |
| A list of calculations with ids, states, and progress | `JobRunner` |
| An `AtomicBool` that a calculation checks | `JobContext::cancel_flag` and `JobContext::stop_flag` |
| A thread pool | `CpuPool` with `CpuLimits::detect` |
| A graphics device in a `OnceLock` | `DevicePool` |

A calculation then looks like this:

```rust
use std::time::Duration;

use adjkit_compute::CpuPool;
use adjkit_sched::{Job, JobId, JobProgress, Lane, SubmitError};

/// Pages see the progress of this job without any further code.
fn start_search(lane: &Lane, threads: CpuPool, options: u64) -> Result<JobId, SubmitError> {
    let job = Job::new("Find the best option").time_limit(Duration::from_secs(60));
    let handle = lane.submit_blocking(job, move |context| {
        let mut best = 0;
        for done in 0..options {
            // True if somebody cancels the job, wants the best result so far, or if it takes too
            // long. The job reports how it ended on its own.
            if context.should_stop() {
                break;
            }
            best = best.max(threads.run(|| done * 7 % 1000));
            context.report_with(|| {
                let summary = format!("{done} of {options} options checked");
                JobProgress::new("search", "Comparing options", summary).with_count(done, options)
            });
        }
        Ok(best)
    })?;
    Ok(handle.id().clone())
}
```

A task does not end by itself when the group stops. If it has nothing to clean up, wrap it in `token.run_until_cancelled(…)`.

## 6. Web server

`adjkit_server::run` is all that `main` has to do. It replaces the code for logs, the port, the browser, Ctrl+C, a second start while the application is running, and the orderly end.

```rust,no_run
use std::process::ExitCode;

use adjkit_core::{AppIdentity, PluginId, build_info};
use adjkit_server::{HostConfig, HostOptions, Site, run};
use axum::routing::get;
use axum::{Json, Router};
use clap::Parser;

#[derive(Parser)]
struct Options {
    /// Options of the kit, such as `--port` and `--data-dir`.
    #[command(flatten)]
    host: HostOptions,
    /// An option of this application.
    #[arg(long)]
    replay: Option<std::path::PathBuf>,
}

fn main() -> ExitCode {
    let options = Options::parse();
    let app = AppIdentity::new("sample-app", "Sample App");
    let mut config = HostConfig::new(app, build_info!(), 8790);
    config.options = options.host;
    // The folders from step 1 that the kit does not know.
    config.data_folders = vec!["recordings".to_owned()];

    run(config, async move |host| {
        let plugin = PluginId::new("example-plugin")?;
        let live = host.live.for_plugin(&plugin);
        live.publish("replay", &options.replay);
        // The routes that the application already has.
        let api = Router::new().route("/items", get(async || Json([1, 2, 3])));
        Ok(Site::new().main_plugin(plugin, api))
    })
}
```

- **Existing routes** can stay as they are. `main_plugin` puts them below `/api/`, so `/items` is still at `/api/items`.
- **The event stream** of the application becomes `host.live.publish(topic, &value)`. The pages use [`live.js`](../examples/sample-companion/ui/live.js) in place of their own code, see [local-server.md](local-server.md).
- **Settings** are described in `HostConfig::settings`. The kit stores them and offers them to the pages.
- **Files for other programs**, such as a PAC script, go into `Site::public`. Everything below `/api/` is refused to other websites.
- **The end** is the same whatever causes it. A task that has to clean up waits for `host.tasks.token()`, cleans up, and returns. It has `HostConfig::shutdown_time` for that, no matter how often somebody presses Ctrl+C, but at most four seconds after the window was closed. When Windows shuts down, it does not ask first, so repair at every start what the last run left behind. The documentation of `run` has the details.
- **Steps 2 to 4** are now done by `run`. Move their settings into `HostConfig`, where the fields have similar names, and entries of the diagnostics archive into `Site::diagnostics`.
- **Tests** start the whole application with `RunningHost::start`, with port 0 and a temporary folder. The [test of the sample](../examples/sample-companion/tests/app.rs) shows how.

If this is too much at once, `OriginGuard`, `LiveState`, `Assets`, and `ApiError` also work in an `axum` server of your own.

## 7. Updates

Official builds get the address of the release server and the public key when they are compiled. All others never look for updates:

```rust
use adjkit_core::PluginId;
use adjkit_release::client::EnabledPlugin;
use adjkit_server::{Host, UpdateSource};

fn update_source() -> Option<UpdateSource> {
    let server = option_env!("SAMPLE_APP_RELEASE_SERVER")?;
    let key = option_env!("SAMPLE_APP_RELEASE_KEY")?;
    Some(UpdateSource::new(server, [key.parse().expect("a public key")]))
}

/// Says which data the application needs. Without this, it only updates itself.
fn use_data(host: &Host, plugin: PluginId) {
    let enabled = EnabledPlugin::new(plugin.clone(), "0.3.0").with_region("north");
    host.updater.set_plugins([enabled]);
    // The newest data that is installed, or `None` until the first download.
    let _folder = host.packs.current(&plugin, "north").map(|pack| pack.dir);
}
```

Set `HostConfig::updates` to the result. `host.updater.subscribe()` tells when new data was installed. If the data must match something that the application sees at run time, name the version with `host.updater.set_wanted_version(…)`.

Installed copies only know the old server and its format. Give them one last release the old way, which contains the new updater. [remote-server.md](remote-server.md) explains how to run the new server.

## 8. Captured traffic

The documentation of [`adjkit-net`](../crates/adjkit-net/src/lib.rs) and [`adjkit-android`](../crates/adjkit-android/src/lib.rs) starts with a complete example each. Besides that:

- One `CaptureBus` carries the exchanges of all sources to one consumer. Each says where it comes from, so the code that decodes them does not have to guess.
- `CertStore::open_or_create` accepts an existing `ca.crt` and `ca.key` in PEM format, so nobody has to install a new certificate. Keep both files in a folder below `private_dir()`. If the application used to move them along with the data, bring them back first and delete the copies.
- The kit does not understand saved proxy settings of other code. Keep the old code that restores them for one more release.
- Call `SystemProxyGuard::recover` at every start, also when the system proxy is not wanted this time. `is_active` tells whether the traffic still arrives, or whether somebody else has changed the settings since.
- `UserProxySettings::open` needs a function that tells Windows about the change. It has to call a system function in unsafe code, which the kit does not contain. Put it into a small crate of the application.
- Tests must never touch the certificates of the computer they run on. `CertStore::ensure_trusted` takes a `RunCommand`, so tests can pass one that does nothing.

## What stays in the application

Everything about its subject: which hosts to capture, how to decode the messages, what to calculate, and the pages. If something in there would be useful to another application, it probably belongs in the kit.
