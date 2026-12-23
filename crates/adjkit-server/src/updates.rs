//! Installs new versions of the application and of its data.

use std::error::Error;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use adjkit_release::client::{UpdateError, UpdateStatus, Updater, UpdaterConfig};
use adjkit_release::{InstalledPack, PackCheck, PackStore, PublicKey};
use adjkit_sched::{JobId, JobOutcome, Lane, LaneConfig, WhenBusy};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};

use crate::program::ThisProgram;
use crate::{ApiError, Host, HostConfig, StopReason};

/// Where new versions of an application and its data come from.
#[derive(Clone)]
pub struct UpdateSource {
    url: String,
    trusted_keys: Vec<PublicKey>,
    pack_check: Option<Arc<PackCheck>>,
}

impl UpdateSource {
    /// Uses the release server at `url`, without the `/v1/…` part of the address. It has to start
    /// with `https://`.
    ///
    /// Only releases that one of the `trusted_keys` signed are installed. During a change of
    /// keys, these are both the old and the new one.
    #[must_use]
    pub fn new(url: impl Into<String>, trusted_keys: impl IntoIterator<Item = PublicKey>) -> Self {
        Self {
            url: url.into(),
            trusted_keys: trusted_keys.into_iter().collect(),
            pack_check: None,
        }
    }

    /// Lets the application refuse data packs that it cannot use, see [`PackCheck`].
    #[must_use]
    pub fn check_packs(
        mut self,
        check: impl Fn(&InstalledPack) -> Result<(), Box<dyn Error + Send + Sync>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.pack_check = Some(Arc::new(check));
        self
    }
}

impl fmt::Debug for UpdateSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpdateSource")
            .field("url", &self.url)
            .field("trusted_keys", &self.trusted_keys)
            .finish_non_exhaustive()
    }
}

/// Creates the updater of an application. Without a source, it does nothing.
pub(crate) fn open(
    config: &HostConfig,
    data_dir: &Path,
    program: Arc<ThisProgram>,
) -> Result<(PackStore, Updater), UpdateError> {
    let mut packs = PackStore::open(data_dir.join("packs"));
    let mut updater = UpdaterConfig::new(&config.app.app_id, &config.build.version, data_dir);
    updater.enabled = !config.options.no_updates;
    updater.program = program;
    if let Some(source) = &config.updates {
        updater = updater.with_server(&source.url, source.trusted_keys.iter().copied());
        if let Some(check) = source.pack_check.clone() {
            packs = packs.with_check(move |pack| check(pack));
        }
    }
    let updater = Updater::new(updater, packs.clone())?;
    Ok((packs, updater))
}

#[derive(Clone)]
struct Updates {
    host: Host,
    lane: Lane,
}

/// Routes below `/api/system/update`.
pub(crate) fn routes(host: &Host) -> Router {
    Router::new()
        .route("/update", get(status))
        .route("/update/install", post(install))
        .with_state(Updates {
            host: host.clone(),
            lane: host
                .jobs
                .lane("update", LaneConfig::single(WhenBusy::Reject)),
        })
}

async fn status(State(Updates { host, .. }): State<Updates>) -> Json<UpdateStatus> {
    Json(host.updater.status())
}

/// Installs the newest version as a job. The application restarts after it.
async fn install(
    State(Updates { host, lane }): State<Updates>,
) -> Result<(StatusCode, Json<JobId>), ApiError> {
    if !host.updater.status().enabled {
        return Err(ApiError::conflict(UpdateError::Disabled.to_string()));
    }
    let job = host.updater.submit_update(&lane)?;
    let id = job.id().clone();
    let updated = host.clone();
    host.tasks.spawn("restart-after-update", async move {
        if let JobOutcome::Finished(_) = job.outcome().await {
            updated.request_stop(StopReason::Restart);
        }
    });
    Ok((StatusCode::ACCEPTED, Json(id)))
}
