//! Looks for releases and installs them.
//!
//! An [`Updater`] checks the release server every hour. Newer data packs are installed right
//! away. A newer application is only announced; the person decides when to install it.
//!
//! ```no_run
//! use std::path::Path;
//! use adjkit_release::PackStore;
//! use adjkit_release::client::{EnabledPlugin, Updater, UpdaterConfig};
//! use adjkit_sched::{Scheduler, TaskGroup};
//!
//! # async fn example(data_dir: &Path, public_key: &str) -> Result<(), Box<dyn std::error::Error>> {
//! let tasks = TaskGroup::new();
//! let scheduler = Scheduler::new(&tasks);
//!
//! let config = UpdaterConfig::new("sample-app", "1.2.0", data_dir)
//!     .with_server("https://releases.example.com", [public_key.parse()?]);
//! let updater = Updater::new(config, PackStore::open(data_dir.join("packs")))?;
//! let plugin = EnabledPlugin::new("example-plugin".parse()?, "0.3.0").with_region("default");
//! updater.set_plugins([plugin]);
//! updater.start(&scheduler)?;
//!
//! // When someone presses the button:
//! updater.install_update(&tasks.token(), |_| {}).await?;
//!
//! // Then the application ends as usual. The last thing it does:
//! tasks.shutdown(std::time::Duration::from_secs(5)).await;
//! updater.relaunch(std::env::args_os().skip(1))?;
//! # Ok(())
//! # }
//! ```

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use std::{ffi::OsString, fs};

use adjkit_core::data_dir::write_bytes_atomic;
use adjkit_core::identity::{PluginId, is_slug, random_id};
use adjkit_core::time::{format_rfc3339, parse_rfc3339_epoch_secs, utc_now_rfc3339};
use adjkit_core::{BackoffPolicy, is_secure_url};
use adjkit_sched::{
    Job, JobError, JobHandle, JobProgress, Lane, Schedule, ScheduleError, Scheduler, SubmitError,
    TaskHandle,
};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    Artifact, Checksum, DataPackRelease, DataPackStatus, InstalledPack, LocalData, LocalPlugin,
    LocalVersions, PackStore, Program, PublicKey, RefusedPack, ReleaseError, ReleaseManifest,
    ReleaseStatus, ReplacedExecutable, RunningProgram, SignedManifest, current_platform,
    data_pack_status, is_version, remove_leftovers, staging_path,
};
use http::Http;

mod http;
#[cfg(test)]
mod tests;

/// Name of the background task in [`Scheduler::status`].
///
/// A button in the UI can use it with [`Scheduler::trigger`] to look for releases right away.
pub const UPDATE_TASK: &str = "update-check";

const CHECK_INTERVAL: Duration = Duration::from_hours(1);
/// Leaves the start of the application alone, and a previous version time to end.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(5);
/// The last delay repeats. It is long because a failed download may be large.
const RETRY_SECS: [u64; 5] = [30, 60, 120, 600, 3_600];
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// An update did not work.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    /// A setting makes no sense. Contains its name.
    #[error("the updater has no valid `{0}`")]
    InvalidConfig(&'static str),
    /// Updates are turned off, or there is no server.
    #[error("updates are turned off")]
    Disabled,
    /// There is no connection to the server.
    #[error("cannot reach the release server: {0}")]
    Network(String),
    /// The server did not answer with what it was asked for.
    #[error("the release server said {0}")]
    Server(StatusCode),
    /// The answer of the server is larger than any manifest.
    #[error("the answer of the release server is too large")]
    AnswerTooLarge,
    /// The server offers something older than before. This could be an attempt to bring back a
    /// version with a known hole.
    #[error("the release server offers older versions than before")]
    WentBack,
    /// There is nothing to install.
    #[error("this is already the newest version")]
    UpToDate,
    /// There is a newer version, but not for this platform. Contains the platform.
    #[error("the newest version is not available for {0}")]
    NoDownload(String),
    /// The new version is installed and only needs a restart. Contains the version.
    #[error("version {0} is already installed and needs a restart")]
    RestartNeeded(String),
    /// The new version was installed but does not start.
    #[error("the new version does not start, so the previous one is back: {0}")]
    DoesNotStart(io::Error),
    /// Someone asked to stop.
    #[error("cancelled")]
    Cancelled,
    /// Something is wrong with the release or a file.
    #[error(transparent)]
    Release(#[from] ReleaseError),
}

/// Settings for [`Updater::new`].
#[derive(Debug, Clone)]
pub struct UpdaterConfig {
    /// Application to update, see [`is_slug`].
    pub app_id: String,
    /// Version of the running application.
    pub core_version: String,
    /// Folder for unfinished downloads and what the updater needs to remember.
    pub dir: PathBuf,
    /// Address of the release server, see [`is_secure_url`]. Without one, the updater does
    /// nothing.
    pub server: Option<String>,
    /// Keys that may sign releases. During a change of keys, both the old and the new one.
    pub trusted_keys: Vec<PublicKey>,
    /// Whether the person wants updates. If not, the updater does nothing.
    pub enabled: bool,
    /// The executable to replace. Only tests need to change it.
    pub program: Arc<dyn Program>,
}

impl UpdaterConfig {
    /// Creates a configuration without a server, which keeps its files in `<data_dir>/updates`.
    #[must_use]
    pub fn new(
        app_id: impl Into<String>,
        core_version: impl Into<String>,
        data_dir: &Path,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            core_version: core_version.into(),
            dir: data_dir.join("updates"),
            server: None,
            trusted_keys: Vec::new(),
            enabled: true,
            program: Arc::new(RunningProgram),
        }
    }

    /// Sets the address of the release server, without the `/v1/…` part, and its public keys.
    ///
    /// The address has to start with `https://`. The signature proves who made a release, but
    /// without encryption, others could keep newer ones away from this computer.
    #[must_use]
    pub fn with_server(
        mut self,
        server: impl Into<String>,
        trusted_keys: impl IntoIterator<Item = PublicKey>,
    ) -> Self {
        self.server = Some(server.into());
        self.trusted_keys = trusted_keys.into_iter().collect();
        self
    }
}

/// A plugin that takes part in updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnabledPlugin {
    /// Identifies the plugin.
    pub id: PluginId,
    /// Version of the plugin in the running application.
    pub version: String,
    /// Regions that the plugin needs data for.
    pub regions: Vec<String>,
}

impl EnabledPlugin {
    /// Describes a plugin that needs no data.
    #[must_use]
    pub fn new(id: PluginId, version: impl Into<String>) -> Self {
        Self {
            id,
            version: version.into(),
            regions: Vec::new(),
        }
    }

    /// Adds a region that the plugin needs data for.
    #[must_use]
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.regions.push(region.into());
        self
    }
}

/// How much of a file has arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DownloadProgress {
    /// Bytes that have arrived.
    pub done_bytes: u64,
    /// Size of the file.
    pub total_bytes: u64,
}

impl DownloadProgress {
    /// Returns the progress in whole percent.
    #[must_use]
    pub fn percent(&self) -> u8 {
        let percent = u128::from(self.done_bytes) * 100 / u128::from(self.total_bytes.max(1));
        u8::try_from(percent).unwrap_or(100).min(100)
    }
}

/// What the updater is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Activity {
    /// Nothing.
    #[default]
    Idle,
    /// Asking the server for releases.
    Checking,
    /// Downloading a file.
    Downloading {
        /// Name of the file.
        file_name: String,
        /// How much of it has arrived. Changes in steps of one percent.
        progress: DownloadProgress,
    },
    /// Putting a downloaded file in its place.
    Installing {
        /// Name of the file.
        file_name: String,
    },
}

/// What a settings page needs to show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateStatus {
    /// Whether the updater does anything at all.
    pub enabled: bool,
    /// Whether there is a server to ask.
    pub has_server: bool,
    /// Version of the running application.
    pub core_version: String,
    /// What the updater is doing right now.
    pub activity: Activity,
    /// When the last check ended, in RFC 3339.
    pub last_checked: Option<String>,
    /// Why the last check or installation failed.
    pub last_error: Option<String>,
    /// What the server offers. `None` until the first check succeeds.
    pub release: Option<ReleaseStatus>,
    /// Data of the enabled plugins.
    pub data_packs: Vec<DataPackStatus>,
    /// Where people can download the newest version by hand. They can compare the file with the
    /// checksum in [`ReleaseStatus::download`].
    pub download_url: Option<String>,
    /// Version that is installed and starts after a restart.
    pub restart_needed: Option<String>,
}

/// Keeps an application and its data up to date. Clones share everything.
#[derive(Debug, Clone)]
pub struct Updater {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    config: UpdaterConfig,
    /// Start of all addresses on the server. `None` if the updater does nothing.
    base_url: Option<String>,
    packs: PackStore,
    http: Http,
    /// Held while something is checked or installed, so that these do not get mixed up.
    turn: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    status: watch::Sender<UpdateStatus>,
    task: OnceLock<TaskHandle>,
}

#[derive(Debug)]
struct State {
    local: LocalVersions,
    manifest: Option<ReleaseManifest>,
    memory: Memory,
    activity: Activity,
    last_checked: Option<String>,
    last_error: Option<String>,
    installed: Option<InstalledUpdate>,
}

/// An application that was installed and waits for a restart.
#[derive(Debug, Clone)]
struct InstalledUpdate {
    version: String,
    replaced: ReplacedExecutable,
}

impl Updater {
    /// Creates an updater. Nothing happens before [`Self::start`] or [`Self::check`].
    ///
    /// Deletes what the previous update left behind.
    ///
    /// # Errors
    ///
    /// Returns [`UpdateError::InvalidConfig`] if a setting is malformed, or there is a server
    /// without a key.
    pub fn new(config: UpdaterConfig, packs: PackStore) -> Result<Self, UpdateError> {
        if !is_slug(&config.app_id) {
            return Err(UpdateError::InvalidConfig("app_id"));
        }
        if !is_version(&config.core_version) {
            return Err(UpdateError::InvalidConfig("core_version"));
        }
        let base_url = match &config.server {
            Some(server) if config.enabled => {
                let server = server.trim().trim_end_matches('/');
                if !is_secure_url(server) || Url::parse(server).is_err() {
                    return Err(UpdateError::InvalidConfig("server"));
                }
                if config.trusted_keys.is_empty() {
                    return Err(UpdateError::InvalidConfig("trusted_keys"));
                }
                Some(format!("{server}/v1/apps/{}", config.app_id))
            }
            _ => None,
        };
        let http = Http::new(&format!("{}/{}", config.app_id, config.core_version))?;
        let state = State {
            local: LocalVersions {
                core_version: config.core_version.clone(),
                platform: current_platform(),
                ..LocalVersions::default()
            },
            manifest: None,
            memory: Memory::load(&config.dir),
            activity: Activity::Idle,
            last_checked: None,
            last_error: None,
            installed: None,
        };
        let _ = fs::remove_dir_all(downloads_dir(&config));
        clean_up(&*config.program);
        let status = status(&config, base_url.as_deref(), &state);
        Ok(Self {
            shared: Arc::new(Shared {
                config,
                base_url,
                packs,
                http,
                turn: tokio::sync::Mutex::default(),
                state: Mutex::new(state),
                status: watch::Sender::new(status),
                task: OnceLock::new(),
            }),
        })
    }

    /// Sets which plugins are enabled. Call this at the start and after every change.
    ///
    /// Updates of other plugins are not announced, and their data is left alone.
    pub fn set_plugins(&self, plugins: impl IntoIterator<Item = EnabledPlugin>) {
        let plugins = plugins.into_iter().map(|plugin| {
            let regions = plugin.regions.into_iter().map(|region| {
                let data = self.local_data(&plugin.id, &region);
                (region, data)
            });
            let local = LocalPlugin {
                version: plugin.version,
                data: regions.collect(),
            };
            (plugin.id, local)
        });
        let plugins = plugins.collect();
        self.change(|state| {
            let before = std::mem::replace(&mut state.local.plugins, plugins);
            for (plugin_id, plugin) in &mut state.local.plugins {
                for (region, data) in &mut plugin.data {
                    let before = before.get(plugin_id);
                    if let Some(before) = before.and_then(|plugin| plugin.data.get(region)) {
                        data.wanted.clone_from(&before.wanted);
                        data.refused.clone_from(&before.refused);
                    }
                }
            }
        });
        self.wake();
    }

    /// Tells which version of its data a plugin needs, if no other one will do. Until this is
    /// called, the newest version is the best one.
    ///
    /// Only this version is installed from now on. If the current one is different, this starts
    /// a check. Anything that is not a version, and plugins that are not enabled, are ignored.
    pub fn set_wanted_version(&self, plugin_id: &PluginId, region: &str, version: &str) {
        let version = version.trim();
        if !is_slug(region) || !is_version(version) {
            tracing::debug!(%plugin_id, "ignored a malformed version of a data pack");
            return;
        }
        // This may be called very often, so the usual case has to be cheap.
        let is_known = {
            let state = self.lock();
            let plugin = state.local.plugins.get(plugin_id);
            let data = plugin.and_then(|plugin| plugin.data.get(region));
            data.is_some_and(|data| data.wanted.as_deref() == Some(version))
        };
        if is_known {
            return;
        }
        let installed = self.local_data(plugin_id, region);
        let is_different = self.change(|state| {
            let Some(plugin) = state.local.plugins.get_mut(plugin_id) else {
                return false;
            };
            let data = plugin.data.entry(region.to_owned()).or_insert(installed);
            data.wanted = Some(version.to_owned());
            data.installed != data.wanted
        });
        if is_different {
            self.wake();
        }
    }

    /// Returns what the updater knows.
    #[must_use]
    pub fn status(&self) -> UpdateStatus {
        self.shared.status.borrow().clone()
    }

    /// Returns a receiver that sees every change of the status.
    ///
    /// Applications also use this to load new data: the version in
    /// [`UpdateStatus::data_packs`] changes once a pack is ready.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<UpdateStatus> {
        self.shared.status.subscribe()
    }

    /// Checks for releases every hour until the task group of `scheduler` stops.
    ///
    /// Does nothing if updates are turned off.
    ///
    /// # Errors
    ///
    /// Returns an error if this was already called.
    ///
    /// # Panics
    ///
    /// Panics outside of a Tokio runtime.
    pub fn start(&self, scheduler: &Scheduler) -> Result<(), ScheduleError> {
        let retry = BackoffPolicy::schedule(RETRY_SECS.map(Duration::from_secs));
        let schedule = Schedule::every(CHECK_INTERVAL)
            .first_after(FIRST_CHECK_AFTER)
            .retry(retry);
        self.start_with(scheduler, schedule)
    }

    fn start_with(&self, scheduler: &Scheduler, schedule: Schedule) -> Result<(), ScheduleError> {
        if self.shared.base_url.is_none() {
            return Ok(());
        }
        let updater = self.clone();
        let task = scheduler.add(UPDATE_TASK, schedule, move |stop| {
            let updater = updater.clone();
            async move {
                match updater.check(&stop).await {
                    Err(UpdateError::Cancelled) => Ok(()),
                    result => result,
                }
            }
        })?;
        let _ = self.shared.task.set(task);
        Ok(())
    }

    /// Checks for releases now and installs the data packs that are needed.
    ///
    /// # Errors
    ///
    /// Returns an error if updates are turned off, the server has no valid manifest, or a data
    /// pack cannot be installed. A bad data pack does not stop the others.
    pub async fn check(&self, stop: &CancellationToken) -> Result<(), UpdateError> {
        let base_url = self.base_url()?;
        let _turn = self.turn(stop).await?;
        let result = {
            let _busy = self.busy(Activity::Checking);
            self.check_and_install_packs(base_url, stop).await
        };
        if !matches!(result, Err(UpdateError::Cancelled)) {
            self.change(|state| state.last_checked = Some(utc_now_rfc3339()));
        }
        self.note_result(result)
    }

    /// Downloads the newest application and puts it in the place of this one.
    ///
    /// The running application is not affected. End it as usual afterwards and call
    /// [`Self::relaunch`] as the last step. Returns the version that was installed.
    ///
    /// # Errors
    ///
    /// Returns an error if updates are turned off, there is no newer version for this platform,
    /// or anything is wrong with the download. The current application stays in place then.
    pub async fn install_update(
        &self,
        stop: &CancellationToken,
        on_progress: impl Fn(DownloadProgress) + Send + Sync,
    ) -> Result<String, UpdateError> {
        let base_url = self.base_url()?;
        let _turn = self.turn(stop).await?;
        let result = {
            let _busy = self.busy(Activity::Checking);
            self.install_newest(base_url, stop, on_progress).await
        };
        self.note_result(result)
    }

    /// Runs [`Self::install_update`] as a job, so that people can watch and cancel it.
    ///
    /// # Errors
    ///
    /// Returns a [`SubmitError`] if the lane does not accept the job, for example because an
    /// update is already being installed.
    ///
    /// # Panics
    ///
    /// Panics outside of a Tokio runtime.
    pub fn submit_update(&self, lane: &Lane) -> Result<JobHandle<String>, SubmitError> {
        let updater = self.clone();
        let job = Job::new("Install the newest version").unique(UPDATE_TASK);
        lane.submit(job, move |context| async move {
            let on_progress = |progress: DownloadProgress| {
                context.report_with(|| {
                    let summary = format!("{} % downloaded", progress.percent());
                    JobProgress::new("download", "Downloading the newest version", summary)
                        .with_count(progress.done_bytes, progress.total_bytes)
                });
            };
            let installing = updater.install_update(context.token(), on_progress);
            installing.await.map_err(|error| match error {
                UpdateError::Cancelled => JobError::Cancelled,
                error => JobError::failed(error),
            })
        })
    }

    /// Starts the new application if [`Self::install_update`] installed one.
    ///
    /// Call this at the very end, when ports and files are free again. Returns whether there was
    /// something to start.
    ///
    /// # Errors
    ///
    /// Returns [`UpdateError::DoesNotStart`] if the new version does not start. The previous one
    /// is put back and started instead.
    pub fn relaunch(&self, args: impl IntoIterator<Item = OsString>) -> Result<bool, UpdateError> {
        let Some(update) = self.lock().installed.clone() else {
            return Ok(false);
        };
        let program = &self.shared.config.program;
        let args: Vec<OsString> = args.into_iter().collect();
        let executable = update.replaced.executable();
        let started = program.start(executable, &args);
        if let Err(error) = &started {
            tracing::error!(version = update.version, %error, "the new version does not start");
            update.replaced.undo()?;
        }
        // Not any earlier, or a check could delete the previous version while it is needed.
        self.change(|state| state.installed = None);
        let Err(error) = started else {
            return Ok(true);
        };
        // Without this, the application would just be gone after the click on "update".
        program
            .start(executable, &args)
            .map_err(ReleaseError::io(executable))?;
        Err(UpdateError::DoesNotStart(error))
    }

    async fn check_and_install_packs(
        &self,
        base_url: &str,
        stop: &CancellationToken,
    ) -> Result<(), UpdateError> {
        let updater = self.clone();
        blocking(move || {
            // Until the restart, the previous version is the way back if the new one does not
            // start. Afterwards, it may have been running for too long to be deleted at once.
            if updater.lock().installed.is_none() {
                clean_up(&*updater.shared.config.program);
            }
            updater.look_at_packs();
        })
        .await?;
        self.fetch_manifest(base_url, stop).await?;

        let mut first_error = None;
        for (plugin_id, region, pack) in self.needed_packs() {
            let version = pack.version.clone();
            let installing = self.install_pack(base_url, plugin_id.clone(), region, pack, stop);
            match installing.await {
                Ok(()) => tracing::info!(%plugin_id, version, "installed a data pack"),
                Err(UpdateError::Cancelled) => return Err(UpdateError::Cancelled),
                Err(error) => {
                    tracing::warn!(%plugin_id, version, %error, "cannot install a data pack");
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Finds out which packs are installed. Goes back to an earlier one if that is wanted, which
    /// works even without a connection.
    fn look_at_packs(&self) {
        let regions: Vec<(PluginId, String, Option<String>)> = {
            let state = self.lock();
            let plugins = state.local.plugins.iter();
            plugins
                .flat_map(|(plugin_id, plugin)| {
                    let data = plugin.data.iter();
                    data.map(|(region, data)| {
                        (plugin_id.clone(), region.clone(), data.wanted.clone())
                    })
                })
                .collect()
        };
        let packs = &self.shared.packs;
        for (plugin_id, region, wanted) in regions {
            let mut pack = packs.current(&plugin_id, &region);
            if let Some(wanted) = wanted
                && pack.as_ref().is_none_or(|pack| pack.version != wanted)
            {
                match packs.switch_to(&plugin_id, &region, &wanted) {
                    Ok(Some(earlier)) => pack = Some(earlier),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%plugin_id, %error, "cannot go back to another data pack");
                    }
                }
            }
            self.change_data(&plugin_id, &region, |data| data.set_installed(pack));
        }
    }

    async fn fetch_manifest(
        &self,
        base_url: &str,
        stop: &CancellationToken,
    ) -> Result<(), UpdateError> {
        let url = format!("{base_url}/manifest.json");
        let http = &self.shared.http;
        let answer = http.fetch(&url, MAX_MANIFEST_BYTES, stop).await?;
        let signed: SignedManifest =
            serde_json::from_slice(&answer).map_err(ReleaseError::Malformed)?;
        let config = &self.shared.config;
        let manifest = signed.verify(&config.app_id, &config.trusted_keys)?;
        self.change(|state| {
            state.memory.accept(&manifest, &config.dir)?;
            state.manifest = Some(manifest);
            Ok(())
        })
    }

    fn needed_packs(&self) -> Vec<(PluginId, String, DataPackRelease)> {
        let state = self.lock();
        let Some(manifest) = &state.manifest else {
            return Vec::new();
        };
        let mut needed = Vec::new();
        for (plugin_id, plugin) in &state.local.plugins {
            for (region, data) in &plugin.data {
                if let Some(pack) = manifest.data_pack(plugin_id, region)
                    && data.needs(pack)
                {
                    needed.push((plugin_id.clone(), region.clone(), pack.clone()));
                }
            }
        }
        needed
    }

    async fn install_pack(
        &self,
        base_url: &str,
        plugin_id: PluginId,
        region: String,
        pack: DataPackRelease,
        stop: &CancellationToken,
    ) -> Result<(), UpdateError> {
        let dir = downloads_dir(&self.shared.config);
        fs::create_dir_all(&dir).map_err(ReleaseError::io(&dir))?;
        let download = TemporaryFile(dir.join(random_id()));
        self.download(base_url, &pack.artifact, &download.0, stop, |_| {})
            .await?;

        let (updater, stop) = (self.clone(), stop.clone());
        blocking(move || {
            let archive = StoppableReader {
                inner: File::open(&download.0).map_err(ReleaseError::io(&download.0))?,
                stop: &stop,
            };
            let packs = &updater.shared.packs;
            let result = packs.install(&plugin_id, &region, &pack, archive);
            if stop.is_cancelled() && result.is_err() {
                return Err(UpdateError::Cancelled);
            }
            updater.change_data(&plugin_id, &region, |data| match &result {
                Ok(pack) => data.set_installed(Some(pack.clone())),
                Err(
                    error @ (ReleaseError::PackRefused(_)
                    | ReleaseError::InvalidArchive(_)
                    | ReleaseError::UnsafePath(_)),
                ) => {
                    data.refused = Some(RefusedPack {
                        sha256: pack.artifact.sha256.clone(),
                        reason: error.to_string(),
                    });
                }
                Err(_) => {}
            });
            result?;
            Ok(())
        })
        .await?
    }

    async fn install_newest(
        &self,
        base_url: &str,
        stop: &CancellationToken,
        on_progress: impl Fn(DownloadProgress) + Send + Sync,
    ) -> Result<String, UpdateError> {
        if let Some(version) = self.status().restart_needed {
            return Err(UpdateError::RestartNeeded(version));
        }
        // The last check may be old, and its download may be gone.
        self.fetch_manifest(base_url, stop).await?;
        let release = self.status().release.ok_or(UpdateError::UpToDate)?;
        if !release.update_available {
            return Err(UpdateError::UpToDate);
        }
        let artifact = release
            .download
            .ok_or_else(|| UpdateError::NoDownload(current_platform()))?;
        let program = &self.shared.config.program;
        let executable = program
            .path()
            .map_err(ReleaseError::io("the running program"))?;
        let staged = TemporaryFile(staging_path(&executable));
        self.download(base_url, &artifact, &staged.0, stop, on_progress)
            .await?;

        let updater = self.clone();
        let version = release.core_version;
        blocking(move || {
            // What counts is the file on the disk, not what came over the network.
            artifact.verify(&Checksum::of_file(&staged.0)?)?;
            let replaced = ReplacedExecutable::replace(&executable, &staged.0)?;
            tracing::info!(version, "installed a new version of the application");
            updater.change(|state| {
                state.installed = Some(InstalledUpdate {
                    version: version.clone(),
                    replaced,
                });
            });
            Ok(version)
        })
        .await?
    }

    async fn download(
        &self,
        base_url: &str,
        artifact: &Artifact,
        path: &Path,
        stop: &CancellationToken,
        on_progress: impl Fn(DownloadProgress),
    ) -> Result<(), UpdateError> {
        let file_name = &artifact.file_name;
        let url = match &artifact.url {
            Some(url) => url.clone(),
            None => format!("{base_url}/packs/{file_name}"),
        };
        let mut shown = None;
        let mut show = |progress: DownloadProgress| {
            on_progress(progress);
            if shown.replace(progress.percent()) != Some(progress.percent()) {
                let file_name = file_name.clone();
                self.set_activity(Activity::Downloading {
                    file_name,
                    progress,
                });
            }
        };
        show(DownloadProgress {
            done_bytes: 0,
            total_bytes: artifact.size_bytes,
        });
        let http = &self.shared.http;
        http.download(&url, artifact, path, stop, show).await?;
        self.set_activity(Activity::Installing {
            file_name: file_name.clone(),
        });
        Ok(())
    }

    fn base_url(&self) -> Result<&str, UpdateError> {
        let base_url = self.shared.base_url.as_deref();
        base_url.ok_or(UpdateError::Disabled)
    }

    async fn turn(
        &self,
        stop: &CancellationToken,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, UpdateError> {
        let turn = stop.run_until_cancelled(self.shared.turn.lock()).await;
        turn.ok_or(UpdateError::Cancelled)
    }

    fn wake(&self) {
        if let Some(task) = self.shared.task.get() {
            task.trigger();
        }
    }

    fn local_data(&self, plugin_id: &PluginId, region: &str) -> LocalData {
        let mut data = LocalData::default();
        data.set_installed(self.shared.packs.current(plugin_id, region));
        data
    }

    fn busy(&self, activity: Activity) -> Busy<'_> {
        self.set_activity(activity);
        Busy(self)
    }

    fn set_activity(&self, activity: Activity) {
        self.change(|state| state.activity = activity);
    }

    fn note_result<T>(&self, result: Result<T, UpdateError>) -> Result<T, UpdateError> {
        self.change(|state| match &result {
            Ok(_) => state.last_error = None,
            // Whoever asked for these already knows, and nothing is wrong.
            Err(UpdateError::Cancelled | UpdateError::UpToDate) => {}
            Err(error) => state.last_error = Some(error.to_string()),
        });
        result
    }

    fn change_data(&self, plugin_id: &PluginId, region: &str, change: impl FnOnce(&mut LocalData)) {
        self.change(|state| {
            let plugin = state.local.plugins.get_mut(plugin_id);
            // The plugin may have been disabled in the meantime.
            if let Some(data) = plugin.and_then(|plugin| plugin.data.get_mut(region)) {
                change(data);
            }
        });
    }

    /// Changes the state and tells everyone who watches the status.
    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let shared = &self.shared;
        let mut state = self.lock();
        let result = change(&mut state);
        let status = status(&shared.config, shared.base_url.as_deref(), &state);
        shared.status.send_if_modified(|current| {
            let is_different = *current != status;
            *current = status;
            is_different
        });
        result
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        let state = self.shared.state.lock();
        state.unwrap_or_else(PoisonError::into_inner)
    }
}

impl LocalData {
    fn set_installed(&mut self, pack: Option<InstalledPack>) {
        let (version, sha256) = pack.map(|pack| (pack.version, pack.sha256)).unzip();
        self.installed = version;
        self.sha256 = sha256.flatten();
    }
}

fn status(config: &UpdaterConfig, base_url: Option<&str>, state: &State) -> UpdateStatus {
    let manifest = state.manifest.as_ref();
    let release = manifest.map(|manifest| ReleaseStatus::new(manifest, &state.local));
    let download_url = release.as_ref().and_then(|release| {
        let url = release.download.as_ref()?.url.clone();
        url.or_else(|| Some(format!("{}/download/{}", base_url?, state.local.platform)))
    });
    UpdateStatus {
        enabled: base_url.is_some(),
        has_server: config.server.is_some(),
        core_version: config.core_version.clone(),
        activity: state.activity.clone(),
        last_checked: state.last_checked.clone(),
        last_error: state.last_error.clone(),
        release,
        data_packs: data_pack_status(manifest, &state.local),
        download_url,
        restart_needed: state
            .installed
            .as_ref()
            .map(|update| update.version.clone()),
    }
}

/// Shows that the updater is idle again, even if the work was dropped in the middle.
struct Busy<'a>(&'a Updater);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.set_activity(Activity::Idle);
    }
}

/// What has to survive a restart.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Memory {
    /// When the newest manifest that was ever accepted was made.
    newest_manifest: Option<String>,
}

impl Memory {
    fn load(dir: &Path) -> Self {
        let content = match fs::read(memory_path(dir)) {
            Ok(content) => content,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(_) => Vec::new(),
        };
        serde_json::from_slice(&content).unwrap_or_else(|error| {
            tracing::warn!(%error, "the updater forgot which release it has seen last");
            Self::default()
        })
    }

    /// Refuses manifests that are older than one from before.
    ///
    /// Their signature is valid forever, so someone who controls the connection could otherwise
    /// bring back an old version.
    fn accept(&mut self, manifest: &ReleaseManifest, dir: &Path) -> Result<(), UpdateError> {
        let newest = self.newest_manifest.as_deref();
        let newest = newest.and_then(parse_rfc3339_epoch_secs);
        let made = manifest.generated_epoch_secs();
        if made < newest {
            return Err(UpdateError::WentBack);
        }
        if made == newest {
            return Ok(());
        }
        let made = made.and_then(|secs| u64::try_from(secs).ok());
        self.newest_manifest = made.map(format_rfc3339);
        let saved = serde_json::to_vec_pretty(self)
            .map_err(io::Error::from)
            .and_then(|content| write_bytes_atomic(&memory_path(dir), &content));
        if let Err(error) = saved {
            // It still counts until the application ends.
            tracing::warn!(%error, "cannot remember the newest release");
        }
        Ok(())
    }
}

fn memory_path(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

fn downloads_dir(config: &UpdaterConfig) -> PathBuf {
    config.dir.join("downloads")
}

fn clean_up(program: &dyn Program) {
    if let Ok(executable) = program.path() {
        remove_leftovers(&executable);
    }
}

/// A file that is deleted unless it was moved away in the meantime.
#[derive(Debug)]
struct TemporaryFile(PathBuf);

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Fails once someone asks to stop, because unpacking a large archive takes a while.
struct StoppableReader<'a> {
    inner: File,
    stop: &'a CancellationToken,
}

impl Read for StoppableReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.stop.is_cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        self.inner.read(buffer)
    }
}

/// Runs work that blocks on a thread for that. A crash there is a crash here.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, UpdateError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => Ok(result),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // The runtime is ending.
            Err(_) => Err(UpdateError::Cancelled),
        },
    }
}
