//! Starts and stops an application.

use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adjkit_core::data_dir::{default_config_root, resolve_data_dir};
use adjkit_core::time::now_epoch_millis;
use adjkit_core::{
    AppIdentity, BuildInfo, DataDirError, DataDirInfo, DataDirSpec, RedactionPolicy,
    SettingsRegistry, create_private_dir, random_id, relocate_data_dir,
};
use adjkit_obs::{
    ActivityFeed, LogConfig, LogFilter, Telemetry, TelemetryConfig, TelemetryError,
    TelemetrySchema, init_logging,
};
#[cfg(feature = "updates")]
use adjkit_release::{
    PackStore,
    client::{UpdateError, Updater},
};
use adjkit_sched::{JobRunner, Scheduler, TaskGroup};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::time::{Instant, sleep};

use crate::ending::Ending;
use crate::program::ThisProgram;
#[cfg(feature = "updates")]
use crate::updates::{self, UpdateSource};
use crate::{LiveState, OriginGuard, Settings, Site, desktop, lock};

/// How long tasks may take to clean up, unless the application says something else.
const SHUTDOWN_TIME: Duration = Duration::from_secs(10);
/// How long a restarted application waits until its predecessor has let go of the port.
const HANDOVER_TIME: Duration = Duration::from_secs(10);
/// Pause between updates of a topic. The job list, for one, can change many times per second.
const PUBLISH_PAUSE: Duration = Duration::from_millis(50);
const ACTIVITY_ENTRIES: usize = 100;
/// Folders in the data folder that this crate and the crates below it use.
const OWN_FOLDERS: [&str; 6] = [
    "accounts",
    "config",
    "packs",
    "plugins",
    "telemetry",
    "updates",
];

/// Options that people can set when they start an application.
///
/// With the feature `cli`, this is a group of command line arguments. Add it to your own with
/// `#[command(flatten)]`.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct HostOptions {
    /// Port of the user interface.
    #[cfg_attr(feature = "cli", arg(long))]
    pub port: Option<u16>,
    /// Network address to listen on. By default, only this computer can connect. There is no
    /// password: everyone who can connect can use the application.
    #[cfg_attr(feature = "cli", arg(long, value_name = "IP"))]
    pub bind: Option<IpAddr>,
    /// Folder for everything the application stores.
    #[cfg_attr(feature = "cli", arg(long, value_name = "DIR"))]
    pub data_dir: Option<PathBuf>,
    /// Do not open the user interface in a browser.
    #[cfg_attr(feature = "cli", arg(long))]
    pub no_open: bool,
    /// Do not send usage statistics, whatever the settings say.
    #[cfg_attr(feature = "cli", arg(long))]
    pub no_telemetry: bool,
    /// Do not look for new versions.
    #[cfg(feature = "updates")]
    #[cfg_attr(feature = "cli", arg(long))]
    pub no_updates: bool,
    /// Address of a development server whose pages may use the API.
    #[cfg_attr(feature = "cli", arg(long, value_name = "URL"))]
    pub dev_origin: Vec<String>,
}

/// Describes an application to [`run`].
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Names of the application.
    pub app: AppIdentity,
    /// Version of the application.
    pub build: BuildInfo,
    /// Port to listen on, unless the options contain another one.
    pub port: u16,
    /// What people chose at the start.
    pub options: HostOptions,
    /// What is logged, see [`LogConfig::default_filter`].
    pub log_filter: String,
    /// Finds private data in logs, diagnostics, and telemetry.
    pub redaction: RedactionPolicy,
    /// Settings that people can change.
    pub settings: SettingsRegistry,
    /// Telemetry events that may be sent.
    pub telemetry_schema: TelemetrySchema,
    /// Server for telemetry, with `https://` at the start. Without one, nothing is sent.
    pub telemetry_endpoint: Option<String>,
    /// Whether telemetry is on until people turn it off.
    pub telemetry_on_by_default: bool,
    /// Where new versions come from. Without this, the application does not update itself.
    #[cfg(feature = "updates")]
    pub updates: Option<UpdateSource>,
    /// Folders in the data folder that have to move along with it. The ones of the kit are
    /// always included.
    ///
    /// Keys do not belong in there, see [`Host::private_dir`].
    pub data_folders: Vec<String>,
    /// Optional marker file beside the executable that enables portable mode even before the
    /// portable data folder exists.
    pub portable_marker_name: Option<String>,
    /// How long tasks may take to clean up at the end, see [`run`]. Ten seconds by default.
    pub shutdown_time: Duration,
}

impl HostConfig {
    /// Creates a configuration without settings and telemetry.
    #[must_use]
    pub fn new(app: AppIdentity, build: BuildInfo, port: u16) -> Self {
        Self {
            app,
            build,
            port,
            options: HostOptions::default(),
            log_filter: "info".to_owned(),
            redaction: RedactionPolicy::for_current_user(),
            settings: SettingsRegistry::new(),
            telemetry_schema: TelemetrySchema::default(),
            telemetry_endpoint: None,
            telemetry_on_by_default: true,
            #[cfg(feature = "updates")]
            updates: None,
            data_folders: Vec::new(),
            portable_marker_name: None,
            shutdown_time: SHUTDOWN_TIME,
        }
    }

    fn data_dir_spec(&self) -> DataDirSpec {
        let mut spec = DataDirSpec::new(&self.app.dir_name, &self.app.portable_dir_name);
        spec.portable_marker_name
            .clone_from(&self.portable_marker_name);
        spec.env_override_var = Some(format!("{}_DATA_DIR", self.app.env_prefix));
        spec.mutable_subdirs = OWN_FOLDERS.map(str::to_owned).to_vec();
        spec.mutable_subdirs.extend(self.data_folders.clone());
        spec
    }

    fn resolve_data_dir(&self) -> Result<DataDirInfo, HostError> {
        resolve_data_dir(&self.data_dir_spec(), self.options.data_dir.as_deref())
            .map_err(HostError::DataDir)
    }

    fn address(&self) -> SocketAddr {
        SocketAddr::new(
            self.options.bind.unwrap_or(Ipv4Addr::LOCALHOST.into()),
            self.options.port.unwrap_or(self.port),
        )
    }
}

/// Facts about a running application that never change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostInfo {
    /// Identifies the application.
    pub app_id: String,
    /// Name for people.
    pub name: String,
    /// Different after every start. A page that sees a new one should reload itself, because
    /// the application may have been updated.
    pub run_id: String,
    /// Start in milliseconds since the Unix epoch.
    pub started_ms: u64,
    /// Version of the application.
    pub build: BuildInfo,
    /// Folder for everything the application stores.
    pub data_dir: DataDirInfo,
}

/// Why an application should stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// It is not needed any more.
    Exit,
    /// It should start again, for example after an update.
    Restart,
}

/// Everything that the parts of an application share. Clones are cheap.
#[derive(Debug, Clone)]
pub struct Host {
    /// Facts about this application.
    pub info: Arc<HostInfo>,
    /// Address that the server listens on.
    pub address: SocketAddr,
    /// Finds private data. Use it for everything that leaves the application.
    pub redaction: Arc<RedactionPolicy>,
    /// Background work that has to end with the application.
    ///
    /// Responses without an end, such as event streams, have to stop when the token of this group
    /// is cancelled. Otherwise they hold up the end of the application.
    pub tasks: TaskGroup,
    /// Work that happens regularly.
    pub scheduler: Scheduler,
    /// Work that somebody waits for.
    pub jobs: JobRunner,
    /// What open pages show.
    pub live: LiveState,
    /// What the application did recently.
    pub activity: ActivityFeed,
    /// Usage statistics.
    pub telemetry: Telemetry,
    /// Settings that people can change.
    pub settings: Settings,
    /// Data packs that are installed.
    #[cfg(feature = "updates")]
    pub packs: PackStore,
    /// Looks for new versions. It has to know which plugins are enabled, see
    /// [`Updater::set_plugins`].
    #[cfg(feature = "updates")]
    pub updater: Updater,
    pub(crate) log_filter: LogFilter,
    program: Arc<ThisProgram>,
    data_dir_spec: Arc<DataDirSpec>,
    moved_to: Arc<Mutex<Option<PathBuf>>>,
    stop: Arc<watch::Sender<Option<StopReason>>>,
}

impl Host {
    /// Returns the folder for everything the application stores.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.info.data_dir.data_dir
    }

    /// Returns the folder for keys, and for settings of the system that have to be restored.
    ///
    /// It stays where it is when people move their data, see [`DataDirInfo::private_dir`].
    #[must_use]
    pub fn private_dir(&self) -> &Path {
        self.info.data_dir.private_dir()
    }

    /// Returns the address of the user interface for a browser on this computer.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", from_this_computer(self.address))
    }

    /// Stops the application. Requests that are being answered are finished first, unless they take
    /// longer than [`HostConfig::shutdown_time`].
    pub fn request_stop(&self, reason: StopReason) {
        self.stop.send_replace(Some(reason));
    }

    pub(crate) fn move_data_dir(&self, target: &Path) -> Result<DataDirInfo, DataDirError> {
        // Holding the lock keeps two moves apart.
        let mut moved_to = lock(&self.moved_to);
        let moved = relocate_data_dir(&self.data_dir_spec, &self.info.data_dir, target)?;
        *moved_to = Some(moved.data_dir.clone());
        Ok(moved)
    }

    /// Copies what was written after the data was moved. Call it when nothing writes any more.
    fn finish_move(&self) {
        let Some(target) = lock(&self.moved_to).take() else {
            return;
        };
        if let Err(error) = relocate_data_dir(&self.data_dir_spec, &self.info.data_dir, &target) {
            tracing::error!(%error, "the last changes did not reach the new data folder");
        }
    }
}

/// Returns the address under which this computer reaches a server that listens on `address`.
fn from_this_computer(mut address: SocketAddr) -> SocketAddr {
    match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => address.set_ip(Ipv4Addr::LOCALHOST.into()),
        IpAddr::V6(ip) if ip.is_unspecified() => address.set_ip(Ipv6Addr::LOCALHOST.into()),
        _ => {}
    }
    address
}

/// Any error, for example from `anyhow` or `?`.
pub type SetupError = Box<dyn std::error::Error + Send + Sync>;

/// Why an application did not start.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// The port is taken or not allowed.
    #[error("cannot listen on {address}: {source}")]
    Bind {
        /// Address that was tried.
        address: SocketAddr,
        /// Reason from the operating system.
        source: io::Error,
    },
    /// The data folder cannot be found or created.
    #[error("cannot use the data folder: {0}")]
    DataDir(#[source] DataDirError),
    /// The application has an invalid name or version.
    #[error("cannot set up telemetry: {0}")]
    Telemetry(#[from] TelemetryError),
    /// The release server has no valid address or keys.
    #[cfg(feature = "updates")]
    #[error("cannot set up updates: {0}")]
    Updates(#[from] UpdateError),
    /// The application itself reported an error.
    #[error("{0}")]
    Setup(SetupError),
    /// The async runtime did not start.
    #[error("cannot start the async runtime: {0}")]
    Runtime(#[source] io::Error),
}

/// An application that was started inside an existing async runtime.
///
/// Tests use this. Most programs call [`run`], which also takes care of logging, signals, and
/// restarts.
#[derive(Debug)]
pub struct RunningHost {
    host: Host,
}

impl RunningHost {
    /// Listens, lets `setup` start the application, and then answers requests.
    ///
    /// # Errors
    ///
    /// Returns a [`HostError`] if the address or the data folder cannot be used, or if `setup`
    /// fails.
    pub async fn start<Setup>(config: HostConfig, setup: Setup) -> Result<Self, HostError>
    where
        Setup: AsyncFnOnce(Host) -> Result<Site, SetupError>,
    {
        let process = Process {
            data_dir: config.resolve_data_dir()?,
            log_filter: LogFilter::default(),
            program: Arc::new(ThisProgram::new(&config.app.env_prefix)),
            is_restart: false,
            tasks: TaskGroup::new(),
        };
        let shutdown_time = config.shutdown_time;
        let (running, entrance) = Self::open(process, config).await?;
        if let Err(error) = running.set_up(entrance, setup).await {
            running.shutdown(shutdown_time).await;
            return Err(HostError::Setup(error));
        }
        Ok(running)
    }

    /// Listens, but does not answer yet.
    async fn open(process: Process, config: HostConfig) -> Result<(Self, Entrance), HostError> {
        let address = config.address();
        let bind_error = |source| HostError::Bind { address, source };
        let listener = listen(address, process.is_restart)
            .await
            .map_err(bind_error)?;
        let address = listener.local_addr().map_err(bind_error)?;
        create_private_dir(&process.data_dir.data_dir)
            .map_err(|error| HostError::DataDir(error.into()))?;

        let mut guard = OriginGuard::new(address);
        for origin in &config.options.dev_origin {
            guard = guard.allow_origin(origin);
        }
        // From here on, dropping this stops everything that was started.
        let running = Self {
            host: build_host(process, config, address)?,
        };
        publish_common_topics(&running.host);
        Ok((running, Entrance { listener, guard }))
    }

    /// Starts the application itself, and then answers requests.
    async fn set_up<Setup>(&self, entrance: Entrance, setup: Setup) -> Result<(), SetupError>
    where
        Setup: AsyncFnOnce(Host) -> Result<Site, SetupError>,
    {
        let Entrance { listener, guard } = entrance;
        let host = &self.host;
        let address = host.address;
        let router = setup(host.clone()).await?.into_router(host, guard);
        let stop = host.tasks.token();
        host.tasks.spawn("http-server", async move {
            let served = axum::serve(listener, router)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await;
            if let Err(error) = served {
                tracing::error!(%error, "the server stopped");
            }
        });
        if !address.ip().is_loopback() {
            tracing::warn!(
                %address,
                "every device in the network can use this application, there is no password"
            );
        }
        Ok(())
    }

    /// Returns the shared parts of the application.
    #[must_use]
    pub const fn host(&self) -> &Host {
        &self.host
    }

    /// Waits until something calls [`Host::request_stop`].
    pub async fn stop_requested(&self) -> StopReason {
        let mut stop = self.host.stop.subscribe();
        loop {
            if let Some(reason) = *stop.borrow_and_update() {
                return reason;
            }
            if stop.changed().await.is_err() {
                return StopReason::Exit;
            }
        }
    }

    /// Stops everything and waits up to `grace` for it. Returns the names of tasks that did not
    /// end in time.
    pub async fn shutdown(self, grace: Duration) -> Vec<String> {
        let stuck = self.host.tasks.shutdown(grace).await;
        self.host.finish_move();
        stuck
    }
}

impl Drop for RunningHost {
    fn drop(&mut self) {
        self.host.tasks.token().cancel();
    }
}

/// What is known before the server starts.
struct Process {
    data_dir: DataDirInfo,
    log_filter: LogFilter,
    program: Arc<ThisProgram>,
    is_restart: bool,
    tasks: TaskGroup,
}

/// Where requests come in.
struct Entrance {
    listener: TcpListener,
    guard: OriginGuard,
}

async fn listen(address: SocketAddr, is_restart: bool) -> io::Result<TcpListener> {
    let give_up = Instant::now() + HANDOVER_TIME;
    loop {
        match TcpListener::bind(address).await {
            Err(error)
                if is_restart
                    && error.kind() == io::ErrorKind::AddrInUse
                    && Instant::now() < give_up =>
            {
                sleep(Duration::from_millis(50)).await;
            }
            result => return result,
        }
    }
}

fn build_host(
    process: Process,
    config: HostConfig,
    address: SocketAddr,
) -> Result<Host, HostError> {
    let data_dir_spec = Arc::new(config.data_dir_spec());
    let dir = process.data_dir.data_dir.clone();
    #[cfg(feature = "updates")]
    let (packs, updater) = updates::open(&config, &dir, Arc::clone(&process.program))?;
    let redaction = Arc::new(config.redaction);
    let telemetry = Telemetry::open(TelemetryConfig {
        endpoint: config.telemetry_endpoint,
        redaction: Arc::clone(&redaction),
        forced_off: config.options.no_telemetry,
        on_by_default: config.telemetry_on_by_default,
        ..TelemetryConfig::new(
            &config.app.app_id,
            &config.build.version,
            &dir,
            config.telemetry_schema,
        )
    })?;
    let tasks = process.tasks;
    let scheduler = Scheduler::new(&tasks);
    #[cfg(feature = "telemetry-http")]
    if let Err(error) = telemetry.start_uploads(&scheduler) {
        tracing::warn!(%error, "telemetry is not sent");
    }
    #[cfg(feature = "updates")]
    if let Err(error) = updater.start(&scheduler) {
        tracing::warn!(%error, "nothing looks for new versions");
    }
    Ok(Host {
        info: Arc::new(HostInfo {
            app_id: config.app.app_id,
            name: config.app.display_name,
            run_id: random_id(),
            started_ms: now_epoch_millis(),
            build: config.build,
            data_dir: process.data_dir,
        }),
        address,
        jobs: JobRunner::new(&tasks),
        scheduler,
        tasks,
        live: LiveState::new(),
        activity: ActivityFeed::new(ACTIVITY_ENTRIES, Arc::clone(&redaction)),
        telemetry,
        settings: Settings::open(config.settings, dir.join("config").join("settings.json")),
        #[cfg(feature = "updates")]
        packs,
        #[cfg(feature = "updates")]
        updater,
        redaction,
        log_filter: process.log_filter,
        program: process.program,
        data_dir_spec,
        moved_to: Arc::default(),
        stop: Arc::new(watch::Sender::new(None)),
    })
}

/// Shows the common parts of an application on every open page.
fn publish_common_topics(host: &Host) {
    host.live.publish("host", &*host.info);
    host.live.publish("telemetry", &host.telemetry.status());

    host.live.publish("activity", &host.activity.recent());
    let live = host.live.clone();
    host.activity
        .set_listener(move |feed| live.publish("activity", &feed.recent()));

    let (live, jobs) = (host.live.clone(), host.jobs.clone());
    spawn_until_stopped(host, "publish-jobs", async move {
        loop {
            // The whole list is published, so older changes do not matter any more.
            let mut changes = jobs.subscribe();
            live.publish("jobs", &jobs.jobs());
            sleep(PUBLISH_PAUSE).await;
            if let Err(RecvError::Closed) = changes.recv().await {
                return;
            }
        }
    });

    let scheduler = host.scheduler.clone();
    keep_published(host, "tasks", scheduler.subscribe(), move || {
        scheduler.status()
    });
    let settings = host.settings.clone();
    keep_published(host, "settings", settings.subscribe(), move || {
        settings.snapshot()
    });
    #[cfg(feature = "updates")]
    {
        let updater = host.updater.clone();
        keep_published(host, "update", updater.subscribe(), move || {
            updater.status()
        });
    }
}

/// Publishes a value now and after every change.
fn keep_published<Change: Send + Sync + 'static, Value: Serialize>(
    host: &Host,
    topic: &'static str,
    mut changes: watch::Receiver<Change>,
    value: impl Fn() -> Value + Send + 'static,
) {
    let live = host.live.clone();
    live.publish(topic, &value());
    spawn_until_stopped(host, &format!("publish-{topic}"), async move {
        while changes.changed().await.is_ok() {
            live.publish(topic, &value());
            sleep(PUBLISH_PAUSE).await;
        }
    });
}

/// Runs a task that has nothing to clean up.
fn spawn_until_stopped(host: &Host, name: &str, task: impl Future<Output = ()> + Send + 'static) {
    let stop = host.tasks.token();
    host.tasks.spawn(name, async move {
        stop.run_until_cancelled(task).await;
    });
}

/// Runs an application until it is stopped. This is all that `main` has to do.
///
/// It sets up logging, starts the server, opens the browser, and stops everything in order when
/// somebody wants that. `setup` starts the application itself and returns what it offers over
/// HTTP.
///
/// # The end
///
/// Ctrl+C, a closed window, and [`Host::request_stop`] cancel the token of [`Host::tasks`]. Then
/// the tasks have [`HostConfig::shutdown_time`] to clean up. Pressing Ctrl+C again does not cut
/// this short, it only shows which tasks are still busy. If one of them takes too long, the log
/// contains its name, and the exit code is not 0.
///
/// - Ctrl+C also works while `setup` is still running. The tasks it has started so far clean up
///   right away, and `setup` itself has to return within the same time.
/// - After Ctrl+C during a restart, the application does not start again.
/// - After the window was closed, there are never more than four seconds, because Windows ends the
///   process one second later.
/// - When somebody logs off or shuts down the computer, Windows just ends the process. It only
///   tells programs that have a window or do without `user32.dll`, which libraries of this kit
///   need. So repair at every start what the last run may have left behind. To clean up in time,
///   an application needs a hidden window that answers `WM_QUERYENDSESSION`, calls
///   [`Host::request_stop`], and waits for the end of the process.
pub fn run<Setup>(config: HostConfig, setup: Setup) -> ExitCode
where
    Setup: AsyncFnOnce(Host) -> Result<Site, SetupError>,
{
    let log_config = LogConfig {
        redaction: Arc::new(config.redaction.clone()),
        ..LogConfig::new(&config.app.app_id, &config.log_filter)
    };
    let data_dir = match config.resolve_data_dir() {
        Ok(data_dir) => data_dir,
        Err(error) => {
            // Without a window for stderr, the file is the only place that says what is wrong.
            let _log = init_logging(&default_config_root(&config.app.dir_name), &log_config);
            tracing::error!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let log = init_logging(&data_dir.data_dir, &log_config);
    let program = ThisProgram::new(&config.app.env_prefix);
    let process = Process {
        data_dir,
        log_filter: log.filter(),
        is_restart: program.is_restart(),
        program: Arc::new(program),
        tasks: TaskGroup::new(),
    };
    let tasks = process.tasks.clone();
    let ending = Ending::new(&config.app.display_name, tasks, config.shutdown_time);
    if let Err(error) = ending.listen_for_signals() {
        tracing::warn!(%error, "cannot react to Ctrl+C");
    }
    let ended = match run_until_stopped(process, config, setup, &ending) {
        Ok(ended) => ended,
        Err(error) => {
            tracing::error!("{error}");
            return ExitCode::FAILURE;
        }
    };
    // Somebody who presses Ctrl+C during a restart does not want another start.
    if let Some(host) = ended.restart.filter(|_| !ending.was_asked()) {
        // The next step may replace this process, so everything has to be written by then.
        drop(log);
        if let Err(error) = start_again(&host) {
            let _ = writeln!(io::stderr(), "cannot restart: {error}");
            return ExitCode::FAILURE;
        }
    } else if !ended.is_clean {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// How an application ended.
struct Ended {
    /// The application if it should start again.
    restart: Option<Host>,
    /// Whether everything was cleaned up in time.
    is_clean: bool,
}

impl Ended {
    /// There was nothing to clean up.
    const AT_ONCE: Self = Self {
        restart: None,
        is_clean: true,
    };
}

/// Starts the application again, and the new version if there was an update.
fn start_again(host: &Host) -> Result<(), SetupError> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    #[cfg(feature = "updates")]
    if host.updater.relaunch(args.clone())? {
        return Ok(());
    }
    host.program.start(&host.program.path()?, &args)?;
    Ok(())
}

fn run_until_stopped<Setup>(
    process: Process,
    config: HostConfig,
    setup: Setup,
    ending: &Ending,
) -> Result<Ended, HostError>
where
    Setup: AsyncFnOnce(Host) -> Result<Site, SetupError>,
{
    let name = config.app.display_name.clone();
    let app_id = config.app.app_id.clone();
    // After a restart, the page is still open.
    let should_open = !config.options.no_open && !process.is_restart && desktop::is_interactive();
    let show = |url: &str, state: &str| {
        // Nobody may be there to read this.
        let _ = writeln!(io::stdout(), "{name} {state} {url}");
        if should_open {
            desktop::open_browser(url);
        }
    };

    let runtime = tokio::runtime::Runtime::new().map_err(HostError::Runtime)?;
    let result = runtime.block_on(async {
        let (running, entrance) = tokio::select! {
            opened = RunningHost::open(process, config) => opened?,
            () = ending.asked() => return Ok(Ended::AT_ONCE),
        };
        let started = tokio::select! {
            started = running.set_up(entrance, setup) => Some(started),
            () = ending.time_is_up() => None,
        };
        let mut reason = StopReason::Exit;
        if matches!(started, Some(Ok(()))) && !ending.was_asked() {
            let version = &running.host.info.build.version;
            tracing::info!(version, address = %running.host.address, "started");
            show(&running.host.url(), "is running at");
            reason = tokio::select! {
                reason = running.stop_requested() => reason,
                () = ending.asked() => StopReason::Exit,
            };
        }
        tracing::info!(?reason, "stopping");
        ending.stop_tasks().await;
        let host = running.host().clone();
        let stuck = running.shutdown(Duration::ZERO).await;
        let is_clean = started.is_some() && stuck.is_empty();
        match started {
            Some(Err(error)) if ending.was_asked() => {
                // Probably because its tasks had ended.
                tracing::warn!(%error, "the start was interrupted");
            }
            Some(Err(error)) => return Err(HostError::Setup(error)),
            Some(Ok(())) => {}
            None => tracing::warn!("the start did not end in time"),
        }
        Ok(Ended {
            restart: (reason == StopReason::Restart).then_some(host),
            is_clean,
        })
    });
    // A calculation that ignores its cancellation must not keep the process alive.
    runtime.shutdown_background();

    match result {
        Err(HostError::Bind { address, source })
            if source.kind() == io::ErrorKind::AddrInUse
                && is_running(from_this_computer(address), &app_id) =>
        {
            let url = format!("http://{}", from_this_computer(address));
            show(&url, "is already running at");
            Ok(Ended::AT_ONCE)
        }
        result => result,
    }
}

/// Returns whether an instance of `app_id` is already answering at `address`.
///
/// Desktop launchers can call this before requesting elevated permissions, so a second start
/// simply opens the existing page instead of prompting the user.
#[must_use]
pub fn is_already_running(address: SocketAddr, app_id: &str) -> bool {
    is_running(from_this_computer(address), app_id)
}

/// Asks whoever uses `address` whether it is the same application.
fn is_running(address: SocketAddr, app_id: &str) -> bool {
    let ask = || -> io::Result<Vec<u8>> {
        let wait = Duration::from_secs(1);
        let mut stream = TcpStream::connect_timeout(&address, wait)?;
        stream.set_read_timeout(Some(wait))?;
        stream.set_write_timeout(Some(wait))?;
        write!(
            stream,
            "GET /api/system/health HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )?;
        let mut answer = Vec::new();
        stream.take(64 * 1024).read_to_end(&mut answer)?;
        Ok(answer)
    };
    let Ok(answer) = ask() else {
        return false;
    };
    let answer = String::from_utf8_lossy(&answer);
    answer
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
        .is_some_and(|info| info["app_id"] == app_id)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use adjkit_core::DataDirSource;

    use super::*;

    fn config() -> HostConfig {
        let build = BuildInfo::from_parts("1.2.3", "unknown", "unknown", "debug", None);
        HostConfig::new(AppIdentity::new("sample-app", "Sample App"), build, 0)
    }

    #[tokio::test]
    async fn moved_data_includes_what_is_written_at_the_very_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        let state = Path::new("example-data").join("state.txt");
        let process = Process {
            data_dir: DataDirInfo {
                data_dir: old.clone(),
                portable: false,
                source: DataDirSource::DefaultOs,
                bootstrap_config_path: dir.path().join("bootstrap.json"),
            },
            log_filter: LogFilter::default(),
            program: Arc::new(ThisProgram::new("SAMPLE_APP")),
            is_restart: false,
            tasks: TaskGroup::new(),
        };
        let mut config = config();
        config.data_folders = vec!["example-data".to_owned()];
        let file = old.join(&state);
        let (running, entrance) = RunningHost::open(process, config).await.expect("open");
        let setup = async |host: Host| {
            create_private_dir(file.parent().expect("folder"))?;
            fs::write(&file, "first")?;
            let stop = host.tasks.token();
            host.tasks.spawn("writer", async move {
                stop.cancelled().await;
                fs::write(file, "last").expect("write");
            });
            Ok(Site::new())
        };
        running.set_up(entrance, setup).await.expect("started");

        let moved = running.host().move_data_dir(&new).expect("moved");
        assert_eq!(moved.data_dir, new);
        assert_eq!(fs::read_to_string(new.join(&state)).expect("read"), "first");
        running.shutdown(SHUTDOWN_TIME).await;
        assert_eq!(fs::read_to_string(new.join(&state)).expect("read"), "last");
    }

    #[tokio::test]
    async fn a_restarted_application_waits_for_its_port() {
        let first = listen(([127, 0, 0, 1], 0).into(), false).await;
        let first = first.expect("free port");
        let address = first.local_addr().expect("address");
        let error = listen(address, false).await.expect_err("in use");
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        let second = tokio::spawn(listen(address, true));
        sleep(Duration::from_millis(200)).await;
        assert!(!second.is_finished());
        drop(first);
        second.await.expect("no panic").expect("port is free now");
    }

    #[test]
    fn addresses_work_in_a_browser() {
        for (address, expected) in [
            ("127.0.0.1:80", "127.0.0.1:80"),
            ("0.0.0.0:80", "127.0.0.1:80"),
            ("[::]:80", "[::1]:80"),
            ("192.0.2.7:80", "192.0.2.7:80"),
        ] {
            let address = from_this_computer(address.parse().expect("address"));
            assert_eq!(address.to_string(), expected);
        }
    }

    #[cfg(feature = "cli")]
    #[test]
    fn options_come_from_the_command_line() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            host: HostOptions,
        }

        let cli: Cli = clap::Parser::parse_from([
            "sample-app",
            "--port=9000",
            "--bind=0.0.0.0",
            "--no-open",
            "--dev-origin=http://localhost:5173",
        ]);
        let mut config = config();
        assert_eq!(config.address().to_string(), "127.0.0.1:0");
        config.options = cli.host;
        assert_eq!(config.address().to_string(), "0.0.0.0:9000");
        assert!(config.options.no_open && !config.options.no_telemetry);
        assert_eq!(config.options.dev_origin, ["http://localhost:5173"]);
    }
}
