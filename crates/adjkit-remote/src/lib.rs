//! Hosted server for releases and telemetry of several applications.
//!
//! One server serves several applications, which know nothing about each other. Below
//! `/v1/apps/{app_id}`, each of them has:
//!
//! | Route | Purpose |
//! |---|---|
//! | `GET /manifest.json` | Signed release, for `adjkit_release::client::Updater` |
//! | `GET /status` | The same release, easy to read |
//! | `GET /packs/{file}` | A file of a release |
//! | `GET /download/{platform}` | The newest application, for people |
//! | `GET /download/latest` | The same for the system of the browser |
//! | `POST /events` | Telemetry, from `adjkit_obs::telemetry` |
//! | `GET /stats` | Numbers about the telemetry |
//! | `PUT /admin/files/{file}` | Uploads a file |
//! | `POST /admin/publish` | Publishes a release with uploaded files |
//! | `PUT /admin/advisories` | Replaces the known problems |
//!
//! `GET /health` tells whether the server runs. The admin routes need a token, and do not exist
//! for applications without one.
//!
//! The program `adjkit-remote` runs all of this with a configuration file. The guide in
//! `docs/remote-server.md` explains how to deploy it. The program needs the feature `binary`,
//! which is on by default. A server with more routes can use [`router`] as a part of its own:
//!
//! ```no_run
//! use std::path::Path;
//! use adjkit_remote::{RemoteConfig, router, serve};
//! use axum::{Router, routing::get};
//! use tokio_util::sync::CancellationToken;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = RemoteConfig::load(Path::new("config.json"))?;
//! let more = Router::new().route("/hello", get(async || "hello"));
//! let listener = tokio::net::TcpListener::bind(config.listen).await?;
//! let stop = CancellationToken::new();
//! serve(listener, router(&config)?.merge(more), stop).await?;
//! # Ok(())
//! # }
//! ```

use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

mod config;
mod error;
mod limit;
mod releases;
mod telemetry;

pub use config::{AppConfig, IngestConfig, RemoteConfig, SecretSource};
pub use error::RemoteError;
pub use releases::sign_again;

use releases::{AdminToken, ReleaseStore};

#[cfg(test)]
const EXAMPLE_CONFIG: &str = include_str!("../example-config.json");

/// How long requests may take to end after the server was asked to stop.
const SHUTDOWN_TIME: Duration = Duration::from_secs(10);

/// Creates the routes for all configured applications.
///
/// This reads the secrets and the data folder, so it blocks for a moment. The routes find out
/// who sends events if they are served with
/// [`into_make_service_with_connect_info`](Router::into_make_service_with_connect_info), which
/// [`serve`] does.
///
/// # Errors
///
/// Returns an error if a setting makes no sense, a secret is missing, or the data folder cannot be
/// used.
pub fn router(config: &RemoteConfig) -> Result<Router, RemoteError> {
    config.validate()?;
    let mut router = Router::new().route("/health", get(health));
    for (app_id, app) in &config.apps {
        let dir = config.data_dir.join(app_id);
        let store = ReleaseStore::open(app_id, &dir, app.read_signing_key(app_id)?)?;
        let token = app.read_admin_token(app_id)?;
        let token = token.map(|token| AdminToken::new(app_id, &token));
        let mut app_router = releases::routes(store, token);
        if let Some(ingest) = &app.telemetry {
            let telemetry = telemetry::routes(app_id, ingest, &dir, config.trusted_proxies)?;
            app_router = app_router.merge(telemetry);
        }
        router = router.nest(&format!("/v1/apps/{app_id}"), app_router);
    }
    Ok(router)
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

/// Answers requests until `stop` is cancelled, and then waits for the ones that are not done.
///
/// Requests that take longer than ten seconds to end do not hold up the shutdown. They end
/// together with the runtime.
///
/// # Errors
///
/// Returns an error if the server cannot accept connections any more.
pub async fn serve(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
) -> io::Result<()> {
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    let server =
        axum::serve(listener, service).with_graceful_shutdown(stop.clone().cancelled_owned());
    let mut server = pin!(server.into_future());
    if let Some(result) = stop.run_until_cancelled(&mut server).await {
        return result;
    }
    let result = timeout(SHUTDOWN_TIME, server).await;
    result.unwrap_or_else(|_| {
        tracing::warn!("some requests did not end in time");
        Ok(())
    })
}

/// Locks `mutex` even if another thread panicked while holding it.
///
/// The locks in this crate only guard small updates that cannot be left half done.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
