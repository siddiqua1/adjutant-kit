//! Releases of one application.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use adjkit_core::data_dir::{rename_with_retry, write_bytes_atomic};
use adjkit_core::identity::random_id;
use adjkit_core::time::{format_rfc3339, now_epoch_secs};
use adjkit_release::{
    Advisory, Artifact, Checksum, PublicKey, ReleaseError, ReleaseManifest, SignedManifest,
    SigningKey, is_file_name,
};
use axum::body::Bytes;

use crate::config::{RemoteConfig, setting};
use crate::error::ApiError;
use crate::{RemoteError, lock};
use change::ReleaseChange;

mod change;
mod routes;

pub(crate) use routes::{AdminToken, routes};

const RELEASE_FILE: &str = "release.json";
const FILES_FOLDER: &str = "files";
const UPLOAD_PREFIX: &str = ".upload-";

/// Keeps the current release and the files that people can download.
///
/// Everything about a release is in one signed file, which is replaced as a whole. So there is
/// always a complete release, whenever the server stops. All methods that change something block.
pub(crate) struct ReleaseStore {
    app_id: String,
    dir: PathBuf,
    key: Option<SigningKey>,
    current: Mutex<Option<Arc<Release>>>,
    /// Held during every change, so that a file cannot change while it is being published.
    changing: Mutex<()>,
}

/// A release, ready to be sent.
#[derive(Debug)]
pub(crate) struct Release {
    pub(crate) manifest: ReleaseManifest,
    /// The [`SignedManifest`] as JSON.
    pub(crate) signed: Bytes,
}

impl ReleaseStore {
    /// Opens the folder of an application and removes what a crash left behind.
    pub(crate) fn open(
        app_id: &str,
        dir: &Path,
        key: Option<SigningKey>,
    ) -> Result<Self, RemoteError> {
        let files = dir.join(FILES_FOLDER);
        fs::create_dir_all(&files).map_err(RemoteError::io(&files))?;
        for folder in [dir, &files] {
            remove_leftovers(folder).map_err(RemoteError::io(folder))?;
        }
        let store = Self {
            app_id: app_id.to_owned(),
            dir: dir.to_path_buf(),
            key,
            current: Mutex::default(),
            changing: Mutex::default(),
        };
        if let Some((manifest, signed)) = store.load()? {
            for artifact in manifest.artifacts() {
                if artifact.url.is_none() && !store.file(&artifact.file_name).is_file() {
                    tracing::warn!(
                        app_id,
                        file = artifact.file_name,
                        "a published file is missing"
                    );
                }
            }
            *lock(&store.current) = Some(Arc::new(Release { manifest, signed }));
        }
        Ok(store)
    }

    fn load(&self) -> Result<Option<(ReleaseManifest, Bytes)>, RemoteError> {
        let Some((signed, content)) = read_release(&self.dir)? else {
            return Ok(None);
        };
        let manifest = match &self.key {
            // Otherwise anyone who can write to the folder could get something signed: the
            // next change of the release would sign it together with the rest.
            Some(key) => match signed.verify(&self.app_id, &[key.public_key()]) {
                Err(ReleaseError::InvalidSignature) => {
                    return Err(RemoteError::OtherKey(self.app_id.clone()));
                }
                result => result?,
            },
            // Applications check the signature themselves.
            None => ReleaseManifest::from_json(&signed.manifest_json)?,
        };
        Ok(Some((manifest, content.into())))
    }

    pub(crate) fn current(&self) -> Option<Arc<Release>> {
        lock(&self.current).clone()
    }

    pub(crate) fn public_key(&self) -> Option<PublicKey> {
        self.key.as_ref().map(SigningKey::public_key)
    }

    /// Returns where a file is. The name has to pass [`is_file_name`].
    pub(crate) fn file(&self, name: &str) -> PathBuf {
        debug_assert!(is_file_name(name));
        self.dir.join(FILES_FOLDER).join(name)
    }

    /// Returns a new path for a file that is not complete yet.
    pub(crate) fn upload_path(&self) -> PathBuf {
        let name = format!("{UPLOAD_PREFIX}{}", random_id());
        self.dir.join(FILES_FOLDER).join(name)
    }

    /// Makes a complete upload available under its name.
    ///
    /// A file never changes after that, because caches may keep it for as long as they like.
    pub(crate) fn accept_upload(&self, upload: &Path, artifact: &Artifact) -> Result<(), ApiError> {
        let _changing = lock(&self.changing);
        let name = &artifact.file_name;
        let path = self.file(name);
        let current = self.current();
        let published = current
            .iter()
            .flat_map(|release| release.manifest.artifacts())
            .filter(|other| other.file_name == *name && other.url.is_none());
        // This also counts if the file itself is gone, because the manifest names its checksum.
        let mut others: Vec<String> = published.map(|other| other.sha256.clone()).collect();
        let exists = path.exists();
        if exists {
            others.push(Checksum::of_file(&path).map_err(ApiError::internal)?.sha256);
        }
        if others
            .iter()
            .any(|other| !other.eq_ignore_ascii_case(&artifact.sha256))
        {
            return Err(ApiError::conflict(format!(
                "there already is another file called `{name}`; use a new name"
            )));
        }
        if exists {
            return Ok(());
        }
        rename_with_retry(upload, &path).map_err(ApiError::internal)?;
        tracing::info!(
            app_id = self.app_id,
            file = name,
            size_bytes = artifact.size_bytes,
            "received a file"
        );
        Ok(())
    }

    /// Changes the release. Files have to be uploaded before.
    pub(crate) fn publish(&self, change: ReleaseChange) -> Result<Arc<Release>, ApiError> {
        let _changing = lock(&self.changing);
        for artifact in change.files() {
            self.check_file(artifact)?;
        }
        let current = self.current();
        let current = current.as_ref().map(|release| &release.manifest);
        self.replace(change.apply(&self.app_id, current)?)
    }

    pub(crate) fn set_advisories(
        &self,
        advisories: Vec<Advisory>,
    ) -> Result<Arc<Release>, ApiError> {
        let _changing = lock(&self.changing);
        let current = self.current();
        let current = current.ok_or_else(|| ApiError::conflict("publish a release first"))?;
        self.replace(ReleaseManifest {
            advisories,
            ..current.manifest.clone()
        })
    }

    /// Compares a file on this server with what the request says about it.
    fn check_file(&self, artifact: &Artifact) -> Result<(), ApiError> {
        let name = &artifact.file_name;
        if artifact.url.is_some() {
            return Ok(());
        }
        if !is_file_name(name) {
            return Err(ApiError::unusable(format!("{name:?} is not a file name")));
        }
        let path = self.file(name);
        if !path.is_file() {
            return Err(ApiError::unusable(format!("`{name}` was not uploaded yet")));
        }
        let checksum = Checksum::of_file(&path).map_err(ApiError::internal)?;
        let result = artifact.verify(&checksum);
        result.map_err(|error| ApiError::unusable(format!("`{name}`: {error}")))
    }

    fn replace(&self, mut manifest: ReleaseManifest) -> Result<Arc<Release>, ApiError> {
        let previous = self.current();
        let previous = previous.and_then(|release| release.manifest.generated_epoch_secs());
        let previous = previous.and_then(|secs| u64::try_from(secs).ok());
        // Applications ignore releases that are older than the last one they saw. A clock that
        // was set back must not lock them out.
        let earliest = previous.map_or(0, |secs| secs + 1);
        manifest.generated_at = format_rfc3339(now_epoch_secs().max(earliest));

        let Some(key) = &self.key else {
            return Err(ApiError::internal("there is no key to sign releases with"));
        };
        let signed = key
            .sign(&manifest)
            .map_err(|error| ApiError::unusable(error.to_string()))?;
        let content = write_release(&self.dir, &signed).map_err(ApiError::internal)?;
        let release = Arc::new(Release {
            manifest,
            signed: content.into(),
        });
        *lock(&self.current) = Some(Arc::clone(&release));
        tracing::info!(
            app_id = self.app_id,
            core_version = release.manifest.core_version,
            generated_at = release.manifest.generated_at,
            "published a release"
        );
        Ok(release)
    }
}

/// Signs the release of an application again after its key changed, and returns it.
///
/// Run this while the server is not running. It only signs what `previous_key` signed before, so
/// it cannot be used to sign something that was put into the folder by someone else.
///
/// # Errors
///
/// Returns an error if the configuration does not have the application and its new key, if there
/// is no release, or if it was not signed with `previous_key`.
pub fn sign_again(
    config: &RemoteConfig,
    app_id: &str,
    previous_key: &PublicKey,
) -> Result<ReleaseManifest, RemoteError> {
    config.validate()?;
    let app = config.apps.get(app_id);
    let key = app.map(|app| app.read_signing_key(app_id)).transpose()?;
    let no_key = || RemoteError::InvalidSetting(setting(app_id, "signing_key"));
    let key = key.flatten().ok_or_else(no_key)?;

    let dir = config.data_dir.join(app_id);
    let release = read_release(&dir)?;
    let (signed, _) = release.ok_or_else(|| RemoteError::NoRelease(app_id.to_owned()))?;
    // Running this twice does no harm.
    let manifest = signed.verify(app_id, &[*previous_key, key.public_key()])?;
    let path = dir.join(RELEASE_FILE);
    write_release(&dir, &key.sign(&manifest)?).map_err(RemoteError::io(path))?;
    Ok(manifest)
}

fn read_release(dir: &Path) -> Result<Option<(SignedManifest, Vec<u8>)>, RemoteError> {
    let path = dir.join(RELEASE_FILE);
    let content = match fs::read(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(RemoteError::io(path)(error)),
    };
    let signed = serde_json::from_slice(&content).map_err(ReleaseError::Malformed)?;
    Ok(Some((signed, content)))
}

fn write_release(dir: &Path, signed: &SignedManifest) -> io::Result<Vec<u8>> {
    let content = serde_json::to_vec(signed)?;
    write_bytes_atomic(&dir.join(RELEASE_FILE), &content)?;
    Ok(content)
}

/// Deletes files that were not complete when the server stopped.
fn remove_leftovers(folder: &Path) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Precise, because people keep copies such as `release.json.old`.
        let is_release = name.starts_with(RELEASE_FILE) && name.strip_suffix(".tmp").is_some();
        if is_release || name.starts_with(UPLOAD_PREFIX) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}
