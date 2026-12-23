//! All parts of the kit behind one dependency.
//!
//! Every part is a crate of its own and has a feature with the same name here. Only `core` and
//! `obs` are on by default.
//!
//! | Feature | Contents |
//! | --- | --- |
//! | `core` | Names, versions, data folder, settings, accounts, and redaction of private data |
//! | `obs` | Logs, diagnostics, activity feed, and telemetry |
//! | `sched` | Regular tasks, jobs with progress, and an orderly end |
//! | `compute` | Threads and graphics cards for calculations |
//! | `server` | The local web server of an application, from start to restart |
//! | `net` | Stream of captured traffic, recordings, and proxy rules |
//! | `proxy` | The intercepting proxy, and the proxy settings of the system |
//! | `android` | Connects devices and emulators to the proxy |
//! | `release` | Signed releases, data packs, and the updater |
//! | `remote` | The server for releases and telemetry |
//! | `full` | All of the above |
//!
//! Workspaces with several crates can also depend on the parts directly, for example on
//! `adjkit-core`. The build script helper `adjkit-build` is only available that way.

#[cfg(feature = "android")]
pub use adjkit_android as android;
#[cfg(feature = "compute")]
pub use adjkit_compute as compute;
#[cfg(feature = "core")]
pub use adjkit_core as core;
#[cfg(feature = "net")]
pub use adjkit_net as net;
#[cfg(feature = "obs")]
pub use adjkit_obs as obs;
#[cfg(feature = "release")]
pub use adjkit_release as release;
#[cfg(feature = "remote")]
pub use adjkit_remote as remote;
#[cfg(feature = "sched")]
pub use adjkit_sched as sched;
#[cfg(feature = "server")]
pub use adjkit_server as server;

/// Compiles the code in the guide.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/adoption.md")]
struct AdoptionGuide;

#[cfg(all(test, feature = "obs"))]
mod tests {
    use std::sync::Arc;

    use crate::core::{PluginId, RedactionPolicy};
    use crate::obs::DiagnosticsBuilder;

    #[test]
    fn parts_work_together() {
        let plugin = PluginId::new("example-plugin").expect("valid plugin id");
        let policy = Arc::new(RedactionPolicy::standard());
        let mut builder = DiagnosticsBuilder::new("sample-app", policy);
        builder
            .add_text("summary.txt", format!("plugin={plugin}\nstatus=ok\n"))
            .expect("add summary");

        let bundle = builder.build().expect("build bundle");
        assert!(bundle.filename.starts_with("sample-app-diagnostics-"));
        assert!(bundle.bytes.starts_with(b"PK"), "a ZIP archive");
    }
}
