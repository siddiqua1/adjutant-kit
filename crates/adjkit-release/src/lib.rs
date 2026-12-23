//! Signed releases, data packs, and self-update.
//!
//! | Need | Use |
//! |---|---|
//! | Describe a release and sign it | [`ReleaseManifest`], [`SigningKey`] |
//! | Turn a folder into a data pack | [`pack_folder`] |
//! | Keep the data packs of an application | [`PackStore`] |
//! | Look for releases and install them | `client::Updater`, with the feature `client` |
//!
//! A server lists the newest versions in one [`ReleaseManifest`] per application. The core of the
//! application, each plugin, and each data pack have versions of their own, so data can change
//! without a new application.
//!
//! Nothing is trusted because of where it came from. The manifest needs a signature from a key
//! that the application knows, and names the size and checksum of every file. The parts here
//! refuse to install anything else.
//!
//! ```
//! use adjkit_release::{ReleaseManifest, SigningKey};
//!
//! # fn main() -> Result<(), adjkit_release::ReleaseError> {
//! // On the release server:
//! let key = SigningKey::from_base64(&SigningKey::generate()?)?;
//! let manifest = ReleaseManifest::new("sample-app", "1.2.0", "2026-01-31T12:00:00Z");
//! let signed = key.sign(&manifest)?;
//!
//! // In the application, which only knows the public key:
//! let trusted = [key.public_key()];
//! assert_eq!(signed.verify("sample-app", &trusted)?.core_version, "1.2.0");
//! assert!(signed.verify("other-app", &trusted).is_err());
//! # Ok(())
//! # }
//! ```

mod archive;
mod checksum;
#[cfg(feature = "client")]
pub mod client;
mod error;
mod executable;
mod manifest;
mod names;
mod packs;
mod signing;
mod status;
mod version;

pub use archive::{pack_folder, unpack};
pub use checksum::{Checksum, Hasher};
pub use error::ReleaseError;
pub use executable::{Program, ReplacedExecutable, RunningProgram, remove_leftovers, staging_path};
pub use manifest::{
    Advisory, Affected, Artifact, DataPackRelease, MANIFEST_SCHEMA_VERSION, PluginRelease,
    ReleaseManifest, Severity, current_platform,
};
pub use names::{is_file_name, is_version};
pub use packs::{InstalledPack, PackCheck, PackStore};
pub use signing::{PublicKey, SignedManifest, SigningKey};
pub use status::{
    DataPackState, DataPackStatus, LocalData, LocalPlugin, LocalVersions, RefusedPack,
    ReleaseStatus, data_pack_status,
};
pub use version::{compare_versions, is_newer};
