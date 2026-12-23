//! Notes on disk about changes to a device, so that they can be undone even after a crash.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use adjkit_core::write_private_bytes_atomic;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;

use crate::certificate::CaCertificate;

const PREFIX: &str = "attached-";
const SUFFIX: &str = ".json";

/// What was changed on one device and has not been undone yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    pub(crate) device_id: String,
    /// Tells the device from another one that uses the same serial later.
    pub(crate) fingerprint: Option<String>,
    /// What the user calls the device, for messages while it is not connected.
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) proxy: Option<ProxyChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) certificates: Vec<InstalledCertificate>,
}

/// A changed proxy setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProxyChange {
    /// Port on the device that leads to the local proxy.
    pub(crate) port: u16,
    /// Values before the change; settings without a value are left out.
    pub(crate) previous: BTreeMap<String, String>,
}

/// A certificate file that was added to the system store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstalledCertificate {
    pub(crate) file: String,
    /// The store was read-only, so a writable copy was mounted over it.
    pub(crate) overlay: bool,
}

impl Record {
    pub(crate) fn is_empty(&self) -> bool {
        self.proxy.is_none() && self.certificates.is_empty()
    }

    /// Reads a record. The names in it become part of commands that run as root on the device.
    fn from_json(bytes: &[u8]) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(bytes)?;
        let mut files = record.certificates.iter();
        if files.all(|certificate| CaCertificate::is_file_name(&certificate.file)) {
            Ok(record)
        } else {
            let problem = "it has a file name that is not the one of a certificate";
            Err(io::Error::new(io::ErrorKind::InvalidData, problem))
        }
    }
}

/// One file per device in the state folder of the application.
#[derive(Debug, Clone)]
pub(crate) struct Journal {
    dir: Arc<PathBuf>,
    /// Keeps file operations in order. One that was started goes on in the background even if
    /// nobody waits for it any more.
    order: Arc<Mutex<()>>,
}

impl Journal {
    pub(crate) fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: Arc::new(dir.into()),
            order: Arc::default(),
        }
    }

    /// Reads the record of a device, if there is a readable one.
    pub(crate) async fn load(&self, device_id: &str) -> Option<Record> {
        let path = self.path(device_id);
        self.blocking(move || Ok(read(&path))).await.ok().flatten()
    }

    /// Reads the records of all devices.
    pub(crate) async fn load_all(&self) -> Vec<Record> {
        let dir = Arc::clone(&self.dir);
        let records = self.blocking(move || {
            let mut paths: Vec<PathBuf> = fs::read_dir(&*dir)?
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| is_record(path))
                .collect();
            paths.sort();
            Ok(paths.iter().filter_map(|path| read(path)).collect())
        });
        records.await.unwrap_or_default()
    }

    /// Writes the record. This has to succeed before the change it describes is made.
    pub(crate) async fn save(&self, record: &Record) -> io::Result<()> {
        let path = self.path(&record.device_id);
        let bytes = serde_json::to_vec_pretty(record)?;
        self.blocking(move || write_private_bytes_atomic(&path, &bytes))
            .await
    }

    pub(crate) async fn remove(&self, device_id: &str) -> io::Result<()> {
        let path = self.path(device_id);
        self.blocking(move || match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        })
        .await
    }

    fn path(&self, device_id: &str) -> PathBuf {
        self.dir.join(format!("{PREFIX}{device_id}{SUFFIX}"))
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let order = Arc::clone(&self.order).lock_owned().await;
        spawn_blocking(move || {
            let _order = order;
            work()
        })
        .await
        .map_err(io::Error::other)?
    }
}

fn is_record(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(PREFIX) && name.ends_with(SUFFIX))
}

/// Returns `None` if there is no record or it is damaged.
fn read(path: &Path) -> Option<Record> {
    let record = match fs::read(path) {
        Ok(bytes) => Record::from_json(&bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => Err(error),
    };
    if let Err(error) = &record {
        tracing::warn!(%error, "a note about changes to a device could not be read");
    }
    record.ok()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    fn record(device_id: &str) -> Record {
        Record {
            device_id: device_id.to_owned(),
            fingerprint: Some("0123".to_owned()),
            name: "Sample".to_owned(),
            proxy: Some(ProxyChange {
                port: 4000,
                previous: BTreeMap::from([("http_proxy".to_owned(), "proxy.test:80".to_owned())]),
            }),
            certificates: vec![InstalledCertificate {
                file: "00000000.0".to_owned(),
                overlay: true,
            }],
        }
    }

    #[tokio::test]
    async fn records_survive_until_they_are_removed() {
        let root = tempfile::tempdir().expect("tempdir");
        let journal = Journal::new(root.path().join("state"));
        assert_eq!(journal.load("device-01").await, None);
        assert_eq!(journal.load_all().await, Vec::new());

        let (first, second) = (record("device-01"), record("device-02"));
        journal.save(&first).await.expect("save");
        journal.save(&second).await.expect("save");
        let journal = Journal::new(root.path().join("state"));
        assert_eq!(journal.load("device-01").await, Some(first.clone()));
        assert_eq!(journal.load_all().await, [first, second.clone()]);

        journal.remove("device-01").await.expect("remove");
        journal.remove("device-01").await.expect("remove again");
        assert_eq!(journal.load_all().await, [second]);
    }

    #[tokio::test]
    async fn damaged_records_and_other_files_are_skipped() {
        let root = tempfile::tempdir().expect("tempdir");
        let journal = Journal::new(root.path());
        fs::write(root.path().join("attached-device-01.json"), b"{cut").expect("write");
        fs::write(root.path().join("devices.json"), b"{}").expect("write");
        journal.save(&record("device-02")).await.expect("save");
        assert_eq!(journal.load("device-01").await, None);
        assert_eq!(journal.load_all().await, [record("device-02")]);
    }

    #[tokio::test]
    async fn names_that_could_be_commands_are_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let journal = Journal::new(root.path());
        for file in ["", "00000000", "0.0", "00000000.0; reboot", "../00000000.0"] {
            let mut record = record("device-01");
            record.certificates[0].file = file.to_owned();
            journal.save(&record).await.expect("save");
            assert_eq!(journal.load("device-01").await, None, "{file}");
        }
    }

    #[tokio::test]
    async fn an_abandoned_save_is_finished_before_the_next_load() {
        let root = tempfile::tempdir().expect("tempdir");
        let journal = Journal::new(root.path());
        let record = record("device-01");
        let (path, bytes) = (journal.path("device-01"), serde_json::to_vec(&record));
        let slow_save = journal.blocking(move || {
            std::thread::sleep(Duration::from_millis(100));
            fs::write(path, bytes?)
        });
        // Start it, then stop waiting for it.
        assert!(timeout(Duration::ZERO, slow_save).await.is_err());
        assert_eq!(journal.load("device-01").await, Some(record));
    }
}
