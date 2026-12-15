//! Feature-gated umbrella facade re-exporting enabled `adjkit-*` crates.

#[cfg(feature = "core")]
pub use adjkit_core as core;

#[cfg(feature = "obs")]
pub use adjkit_obs as obs;
