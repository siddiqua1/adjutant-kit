//! Feature-gated umbrella facade re-exporting enabled `adjkit-*` crates.
//!
//! ## Implemented (Wave 1)
//!
//! - `core` (`feature = "core"`): identity primitives, build metadata, scoped
//!   settings registry, cross-platform `data_dir` bootstrap and atomic I/O,
//!   account registry, and privacy redaction (`adjkit-core`).
//! - `obs` (`feature = "obs"`): redacting `tracing` logging setup, fail-closed
//!   ZIP diagnostics bundler, and opt-out telemetry primitives (`adjkit-obs`).
//!
//! ## Planned (Waves 2–4)
//!
//! - `adjkit-net`: capture bus, MITM proxy, CA/PAC/OS guards, and device attach.
//! - `adjkit-server` / `adjkit-remote`: local companion host, split-version
//!   updater, and hosted multi-app collector/compute server.
//! - `adjkit-compute` / `adjkit-control`: CPU/GPU scheduling, remote offload RPC,
//!   unified job streaming, and autonomous control-plane primitives.

#[cfg(feature = "core")]
pub use adjkit_core as core;

#[cfg(feature = "obs")]
pub use adjkit_obs as obs;

#[cfg(all(test, feature = "obs"))]
mod tests {
    use crate::core::{PluginId, RedactionPolicy};
    use crate::obs::DiagnosticsBuilder;

    #[test]
    fn core_and_obs_interoperate() {
        let plugin = PluginId::new("example-plugin").expect("valid plugin id");
        let policy = RedactionPolicy::standard();
        let mut builder = DiagnosticsBuilder::new("smoke-bundle.zip");
        builder
            .add_text("summary.txt", format!("plugin={plugin}\nstatus=ok\n"))
            .expect("add summary");

        let bundle = builder.build(&policy).expect("build bundle");
        assert_eq!(bundle.filename, "smoke-bundle.zip");
        assert_ne!(bundle.bytes, Vec::<u8>::new());
    }
}
