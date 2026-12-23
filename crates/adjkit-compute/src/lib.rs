//! Shares the processor and graphics cards between the calculations of an application.
//!
//! The lanes of `adjkit-sched` decide which calculation runs when. This crate is about what they
//! run on:
//!
//! - [`CpuPool`] runs parallel work on as many threads as the computer can spare.
//! - [`DevicePool`] lends graphics cards to one calculation at a time.
//! - [`AdaptiveSplit`] divides batches between both, so that they finish at the same time.

mod cpu;
mod device;
mod split;

pub use cpu::{CpuLimits, CpuPool};
pub use device::{DeviceError, DeviceLease, DevicePool, DeviceUser};
pub use split::{AdaptiveSplit, SplitConfig};

/// Locks `mutex` even if another thread panicked while holding it.
///
/// The locks in this crate only guard small updates that cannot be left half done.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
