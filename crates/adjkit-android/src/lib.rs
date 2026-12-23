//! Keeps Android devices and emulators attached to a local proxy.
//!
//! A [`DeviceWatcher`] finds devices through `adb`, lets the application open a proxy listener
//! for each of them, and makes the device use it. When the watcher stops, it puts every device
//! back to normal. The changes are noted on disk before they are made, so the next run also
//! cleans up after a crash.
//!
//! A device that is switched off or unplugged while it is attached keeps the proxy setting. Its
//! apps are offline then until a watcher or [`restore_leftovers`] finds it. Until that happens,
//! any app on the device can listen on the port that the setting names. Such an app can read and
//! change what others send without encryption, so do not unplug a device before it is detached.
//!
//! - [`Adb`] runs commands. [`Adb::system`] uses the real program, and [`AdbSearch`] says where
//!   to look for it.
//! - [`WatchConfig`] selects the devices, either all of them or a pinned one, and what they need:
//!   a [`CaCertificate`], or an app that has to be running first.
//! - [`DeviceHost`] is the part that the application provides. It opens and closes the listeners.
//! - [`WatchStatus`] tells a user interface what happens with each [`Device`], and why something
//!   does not work.
//! - [`restore_leftovers`] puts devices back to normal without starting a watcher.
//! - The `testing` module simulates devices, for tests of this crate and of applications. It
//!   needs the feature `test-util`.
//!
//! # Example
//!
//! ```no_run
//! use std::error::Error;
//!
//! use adjkit_android::{
//!     Adb, AdbSearch, CaCertificate, Device, DeviceHost, DeviceWatcher, WatchConfig,
//! };
//! use adjkit_core::SourceIdentity;
//! use tokio::net::TcpListener;
//! use tokio::task::JoinHandle;
//! use tokio_util::sync::CancellationToken;
//!
//! struct Proxies;
//!
//! struct Proxy {
//!     stop: CancellationToken,
//!     task: JoinHandle<()>,
//! }
//!
//! impl DeviceHost for Proxies {
//!     type Listener = Proxy;
//!
//!     async fn open(&self, device: &Device) -> Result<(u16, Proxy), Box<dyn Error + Send + Sync>> {
//!         let listener = TcpListener::bind("127.0.0.1:0").await?;
//!         let port = listener.local_addr()?.port();
//!         let stop = CancellationToken::new();
//!         // Whatever arrives here comes from this device.
//!         let source = device.source(format!("android-{port}"));
//!         let task = tokio::spawn(serve(listener, source, stop.clone()));
//!         Ok((port, Proxy { stop, task }))
//!     }
//!
//!     async fn close(&self, _: &Device, proxy: Proxy) {
//!         proxy.stop.cancel();
//!         let _ = proxy.task.await;
//!     }
//! }
//!
//! async fn serve(listener: TcpListener, source: SourceIdentity, stop: CancellationToken) {
//!     // Run a proxy here until `stop` is cancelled.
//!     # let _ = (listener, source, stop);
//! }
//!
//! async fn watch(ca_pem: &[u8], stop: CancellationToken) -> Result<(), Box<dyn Error>> {
//!     let config = WatchConfig::automatic("data/android")
//!         .with_app("com.example.app")
//!         .with_certificate(CaCertificate::from_pem(ca_pem)?);
//!     let watcher = DeviceWatcher::new(Adb::system(AdbSearch::from_env()), config, Proxies);
//!
//!     let mut status = watcher.status();
//!     let running = tokio::spawn(watcher.run(stop));
//!     while status.changed().await.is_ok() {
//!         for device in &status.borrow_and_update().devices {
//!             println!("{}: {:?}", device.name, device.state);
//!         }
//!     }
//!     // All devices are detached once this is done.
//!     running.await?;
//!     Ok(())
//! }
//! ```

mod adb;
mod certificate;
mod device;
mod emulator;
mod journal;
mod setup;
#[cfg(any(test, feature = "test-util"))]
pub mod testing;
mod watch;

pub use adb::{
    Adb, AdbCommand, AdbError, AdbOutput, AdbProgram, AdbRunner, AdbSearch, AdbSource, SystemAdb,
};
pub use certificate::{CaCertificate, CertificateError};
pub use device::Device;
pub use emulator::Emulator;
pub use setup::{AttachStep, SetupError};
pub use watch::{
    DeviceHost, DeviceState, DeviceStatus, DeviceWatcher, Leftover, WatchConfig, WatchPhase,
    WatchStatus, restore_leftovers,
};
