//! Runs a companion application: a server on the person's own computer with a user interface in
//! the browser.
//!
//! [`run`] does everything that such applications have in common, so an application only adds its
//! own routes. The [`Host`] it hands over contains the shared parts: background tasks, jobs,
//! settings, telemetry, and so on. Common routes below `/api/system/` show and control all of
//! this.
//!
//! ```no_run
//! use std::process::ExitCode;
//!
//! use adjkit_core::{AppIdentity, BuildInfo, PluginId};
//! use adjkit_server::{HostConfig, Site, run};
//! use axum::{Json, Router, routing::get};
//!
//! fn main() -> ExitCode {
//!     let app = AppIdentity::new("sample-app", "Sample App");
//!     let build = BuildInfo::from_parts("1.2.3", "unknown", "unknown", "release", None);
//!     run(HostConfig::new(app, build, 8790), async |host| {
//!         let plugin = PluginId::new("example-plugin")?;
//!         // Every open page sees this value and all later ones.
//!         host.live.for_plugin(&plugin).publish("snapshot", &["first"]);
//!         let api = Router::new().route("/numbers", get(async || Json([1, 2, 3])));
//!         Ok(Site::new().main_plugin(plugin, api))
//!     })
//! }
//! ```
//!
//! The parts also work on their own: [`OriginGuard`], [`LiveState`], [`Assets`], [`Settings`], and
//! [`ApiError`] fit into any `axum` server.

mod assets;
mod desktop;
mod ending;
mod error;
mod guard;
mod host;
mod live;
mod program;
mod settings;
mod site;
mod system;
#[cfg(feature = "updates")]
mod updates;

pub use assets::{Asset, Assets};
pub use error::{ApiError, ApiJson};
pub use guard::OriginGuard;
pub use host::{
    Host, HostConfig, HostError, HostInfo, HostOptions, RunningHost, SetupError, StopReason,
    is_already_running, run,
};
pub use live::LiveState;
pub use settings::Settings;
pub use site::Site;
#[cfg(feature = "updates")]
pub use updates::UpdateSource;

/// The JavaScript module that connects a page with its application.
///
/// Pages can load it from `/api/system/client.js`. Tools such as Vite need the file next to the
/// page's own ones, so an application that uses such a tool keeps a copy, and a test compares it
/// with this one:
///
/// ```
/// # let copy = adjkit_server::CLIENT_JS.replace("\r\n", "\n").replace('\n', "\r\n");
/// // let copy = include_str!("../ui/src/client.js");
/// let is_same = copy.lines().eq(adjkit_server::CLIENT_JS.lines());
/// assert!(is_same, "the kit has a new client.js");
/// ```
pub const CLIENT_JS: &str = include_str!("client.js");

/// Locks `mutex` even if another thread panicked while holding it.
///
/// The locks in this crate only guard small updates that cannot be left half done.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
