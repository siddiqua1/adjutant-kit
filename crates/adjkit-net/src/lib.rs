//! Captures the traffic of applications on this computer and on connected devices.
//!
//! | Module | What it does |
//! |---|---|
//! | [`capture`] | Carries observed exchanges from any number of producers to one consumer. |
//! | [`pac`] | Knows which hosts are captured, and writes the PAC script for them. |
//! | `cert` | Creates the certificate authority (CA) that clients have to trust. |
//! | `proxy` | Decrypts and captures the registered hosts, and passes on everything else. |
//! | [`system_proxy`] | Points the system to the proxy, and restores the old settings later. |
//! | [`record`] | Writes what was captured to a file without private data, and reads it back. |
//!
//! `cert` and `proxy` need the feature `proxy`. The feature `system-proxy` adds access to the
//! real Windows settings.
//!
//! # Example
//!
//! An application that records the traffic of one plugin until it is told to stop:
//!
//! ```no_run
//! use std::path::Path;
//!
//! use adjkit_core::{PluginId, RedactionPolicy, SourceIdentity, SourceKind};
//! use adjkit_net::capture::{BusLimits, CaptureBus};
//! use adjkit_net::cert::{CaName, CertStore};
//! use adjkit_net::pac::{HostRule, PacHostRegistry};
//! use adjkit_net::proxy::{InterceptingProxy, PAC_PATH, ProxyOptions};
//! use adjkit_net::record::{RecordError, SessionRecorder};
//! use adjkit_net::system_proxy::{SystemProxyGuard, SystemProxyTarget, UserProxySettings};
//! use tokio::runtime::Handle;
//! use tokio::task::spawn_blocking;
//! use tokio_util::sync::CancellationToken;
//!
//! /// `private` is the folder for keys, see `DataDirInfo::private_dir`.
//! async fn run(
//!     data: &Path,
//!     private: &Path,
//!     cancel: CancellationToken,
//! ) -> Result<(), Box<dyn std::error::Error>> {
//!     let hosts = PacHostRegistry::new();
//!     hosts.add(&PluginId::new("example-plugin")?, HostRule::suffix("example.test")?);
//!
//!     let name = CaName { common_name: "Sample App CA", organization: "Sample App" };
//!     let ca = CertStore::open_or_create(&private.join("certs"), name)?;
//!     let (bus, mut events) = CaptureBus::new(BusLimits::default());
//!     let options = ProxyOptions::default();
//!     let proxy = InterceptingProxy::new(&ca, hosts.clone(), bus, options, &cancel)?;
//!     let identity = SourceIdentity {
//!         source_kind: SourceKind::DesktopProxy,
//!         listener_id: "desktop".to_owned(),
//!         plugin_id: None,
//!         device_id: None,
//!         account_key: None,
//!         fencing_generation: None,
//!         sequence: 0,
//!     };
//!     let listener = proxy.listen(([127, 0, 0, 1], 0).into(), identity).await?;
//!
//!     // On a thread of its own, because writing files blocks. Ends when the proxy is gone.
//!     let policy = RedactionPolicy::for_current_user();
//!     let mut recorder = SessionRecorder::open(data.join("session.jsonl"), policy)?;
//!     let runtime = Handle::current();
//!     let recording = spawn_blocking(move || {
//!         while let Some(event) = runtime.block_on(events.recv()) {
//!             recorder.record(&event)?;
//!         }
//!         Ok::<_, RecordError>(())
//!     });
//!
//!     // From here on, the programs of this user go through the proxy to reach the hosts.
//!     let settings = UserProxySettings::open(announce_to_windows)?;
//!     let state_file = private.join("system-proxy.json");
//!     let url = format!("http://{}{PAC_PATH}", listener.local_addr());
//!     let target = SystemProxyTarget::Pac { url };
//!     let system_proxy = SystemProxyGuard::enable(settings, state_file, &target)?;
//!
//!     let mut script = hosts.subscribe();
//!     while let Some(Ok(())) = cancel.run_until_cancelled(script.changed()).await {
//!         system_proxy.announce();
//!     }
//!
//!     // The system proxy goes first, so that no program is sent to a proxy that is gone.
//!     system_proxy.restore()?;
//!     proxy.shutdown().await;
//!     recording.await??;
//!     Ok(())
//! }
//!
//! fn announce_to_windows() {
//!     // Calls a Windows function that needs unsafe code, see `UserProxySettings::open`.
//! }
//! ```

pub mod capture;
#[cfg(feature = "proxy")]
pub mod cert;
pub mod pac;
#[cfg(feature = "proxy")]
pub mod proxy;
pub mod record;
pub mod system_proxy;
