//! What can go wrong without a network.

use std::error::Error;
use std::io;
use std::path::PathBuf;

/// Something is wrong with a release, a data pack, or an executable.
#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    /// A file or folder could not be read or written.
    #[error("cannot use `{}`: {source}", .path.display())]
    Io {
        /// The file or folder.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
    /// The text is not a release manifest.
    #[error("malformed release manifest: {0}")]
    Malformed(#[from] serde_json::Error),
    /// The manifest uses a format that this version does not know. Contains its number.
    #[error("release manifests of format {0} are not supported")]
    UnsupportedFormat(u32),
    /// A field of the manifest breaks a rule. Contains its path.
    #[error("the release manifest has no valid `{0}`")]
    InvalidField(String),
    /// The manifest is for another application. Contains the id of that application.
    #[error("the release manifest is for the application `{0}`")]
    WrongApp(String),
    /// None of the trusted keys signed the manifest.
    #[error("the release manifest is not signed with a trusted key")]
    InvalidSignature,
    /// A text is not a key. Contains the kind of key.
    #[error("invalid {0} key")]
    InvalidKey(&'static str),
    /// A file has another size than the manifest says.
    #[error("the file has {actual} bytes instead of {expected}")]
    WrongSize {
        /// Size in the manifest.
        expected: u64,
        /// Size of the file.
        actual: u64,
    },
    /// A file has another content than the manifest says.
    #[error("the file does not match its checksum")]
    WrongChecksum,
    /// The archive cannot be read, or breaks a rule.
    #[error("invalid archive: {0}")]
    InvalidArchive(String),
    /// A name in an archive could end up outside of its folder, or does not work on every system.
    #[error("unsafe path in an archive: {0:?}")]
    UnsafePath(String),
    /// The application does not want the data pack. Contains its reason.
    #[error("the data pack does not work with this application: {0}")]
    PackRefused(Box<dyn Error + Send + Sync>),
}

impl ReleaseError {
    /// Adds the path to an I/O error.
    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}
