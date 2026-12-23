//! One ZIP file with everything that helps to understand a problem, and nothing private.
//!
//! Entries are either added as they are, which is meant for content that is known to be clean,
//! or redacted first. [`DiagnosticsBuilder::build`] checks all of them again. A single private
//! value stops the whole archive, because a person is about to send it to someone else.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use adjkit_core::is_portable_name;
use adjkit_core::redact::{PrivacyViolation, RedactionPolicy};
use adjkit_core::time::{now_epoch_secs, parse_rfc3339_epoch_secs, utc_now_compact};
use serde::{Deserialize, Serialize};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use crate::logging::log_files;

/// Most log text in one archive. The newest lines win.
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// A finished archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsBundle {
    /// Suggested file name, such as `sample-app-diagnostics-20261215-140405.zip`.
    pub filename: String,
    /// Content of the ZIP file.
    pub bytes: Vec<u8>,
}

/// Why there is no archive.
#[derive(Debug, thiserror::Error)]
pub enum DiagnosticsError {
    /// An entry contains something private.
    #[error("privacy violation: {0}")]
    PrivacyViolation(#[from] PrivacyViolation),
    /// The name is not a relative path that works on every system.
    #[error("`{0}` is not a valid name for a diagnostics entry")]
    InvalidName(String),
    /// The name is already taken. Upper and lower case count as the same, as on Windows.
    #[error("there are two diagnostics entries called `{0}`")]
    DuplicateName(String),
    /// An entry cannot be written as JSON.
    #[error("cannot write a diagnostics entry as JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// The archive cannot be created.
    #[error("cannot create the diagnostics archive: {0}")]
    Archive(#[from] zip::result::ZipError),
}

/// Collects the entries of a diagnostics archive.
#[derive(Debug, Clone)]
pub struct DiagnosticsBuilder {
    filename: String,
    policy: Arc<RedactionPolicy>,
    entries: Vec<Entry>,
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    bytes: Vec<u8>,
    /// Logs may keep the names of private fields, as long as the values are gone.
    is_log: bool,
}

impl DiagnosticsBuilder {
    /// Starts an archive that is named after the application and the current time.
    #[must_use]
    pub fn new(app_id: &str, policy: Arc<RedactionPolicy>) -> Self {
        Self {
            filename: format!("{app_id}-diagnostics-{}.zip", utc_now_compact()),
            policy,
            entries: Vec::new(),
        }
    }

    /// Adds content that is known to be clean.
    ///
    /// # Errors
    ///
    /// Returns an error if the name is not a simple relative path or already taken.
    pub fn add_bytes(
        &mut self,
        name: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, DiagnosticsError> {
        self.add(name.into(), bytes.into(), false)
    }

    /// Adds text that is known to be clean, such as a description of the archive.
    ///
    /// # Errors
    ///
    /// Same as [`Self::add_bytes`].
    pub fn add_text(
        &mut self,
        name: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<&mut Self, DiagnosticsError> {
        self.add_bytes(name, text.into())
    }

    /// Adds a value that is known to be clean as readable JSON.
    ///
    /// # Errors
    ///
    /// Same as [`Self::add_bytes`]. The value must also be serializable.
    pub fn add_json<T: Serialize + ?Sized>(
        &mut self,
        name: impl Into<String>,
        value: &T,
    ) -> Result<&mut Self, DiagnosticsError> {
        self.add_bytes(name, serde_json::to_vec_pretty(value)?)
    }

    /// Adds text after everything private was removed from it.
    ///
    /// # Errors
    ///
    /// Same as [`Self::add_bytes`].
    pub fn add_redacted_text(
        &mut self,
        name: impl Into<String>,
        text: &str,
    ) -> Result<&mut Self, DiagnosticsError> {
        // Text in UTF-16 has a zero between all letters, which would hide every name.
        let redacted = self.policy.redact_log(&text.replace('\0', ""));
        self.add(name.into(), redacted.into_bytes(), true)
    }

    /// Adds a value as readable JSON after everything private was removed from it.
    ///
    /// # Errors
    ///
    /// Same as [`Self::add_json`].
    pub fn add_redacted_json<T: Serialize + ?Sized>(
        &mut self,
        name: impl Into<String>,
        value: &T,
    ) -> Result<&mut Self, DiagnosticsError> {
        let mut value = serde_json::to_value(value)?;
        self.policy.redact_json_value(&mut value);
        self.add_json(name, &value)
    }

    /// Adds what [`init_logging`](crate::init_logging) wrote during the last `max_age`, as
    /// `logs/<file name>`.
    ///
    /// The files were redacted when they were written. This happens again here, because the
    /// policy may know more secrets by now. A file that cannot be read is left out.
    ///
    /// # Errors
    ///
    /// Same as [`Self::add_bytes`].
    pub fn add_recent_logs(
        &mut self,
        log_dir: &Path,
        prefix: &str,
        max_age: Duration,
    ) -> Result<&mut Self, DiagnosticsError> {
        let max_age = i64::try_from(max_age.as_secs()).unwrap_or(i64::MAX);
        let now = i64::try_from(now_epoch_secs()).unwrap_or(i64::MAX);
        let oldest = now.saturating_sub(max_age);
        for (name, text) in recent_logs(log_dir, prefix, oldest, MAX_LOG_BYTES) {
            self.add_redacted_text(format!("logs/{name}"), &text)?;
        }
        Ok(self)
    }

    fn add(
        &mut self,
        name: String,
        bytes: Vec<u8>,
        is_log: bool,
    ) -> Result<&mut Self, DiagnosticsError> {
        if !is_portable_path(&name) {
            return Err(DiagnosticsError::InvalidName(name));
        }
        let is_same = |entry: &Entry| entry.name.to_lowercase() == name.to_lowercase();
        if self.entries.iter().any(is_same) {
            return Err(DiagnosticsError::DuplicateName(name));
        }
        self.entries.push(Entry {
            name,
            bytes,
            is_log,
        });
        Ok(self)
    }

    /// Checks every entry and creates the archive in memory.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticsError::PrivacyViolation`] if any entry or its name contains something
    /// private. There is no partial archive.
    pub fn build(self) -> Result<DiagnosticsBundle, DiagnosticsError> {
        for entry in &self.entries {
            entry.check(&self.policy)?;
        }
        let options = SimpleFileOptions::default().unix_permissions(0o644);
        let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
        for entry in &self.entries {
            archive.start_file(entry.name.as_str(), options)?;
            archive
                .write_all(&entry.bytes)
                .map_err(zip::result::ZipError::from)?;
        }
        Ok(DiagnosticsBundle {
            filename: self.filename,
            bytes: archive.finish()?.into_inner(),
        })
    }
}

impl Entry {
    fn check(&self, policy: &RedactionPolicy) -> Result<(), PrivacyViolation> {
        // The errors below contain the name, so it is the first thing to check.
        policy.scan_for_violations("name of an entry", self.name.as_bytes())?;
        let scan = |bytes: &[u8]| {
            if self.is_log {
                policy.scan_log_for_violations(&self.name, bytes)
            } else {
                policy.scan_for_violations(&self.name, bytes)
            }
        };
        scan(&self.bytes)?;
        if self.bytes.contains(&0) {
            // This could be text in UTF-16, which has a zero between all letters.
            let mut letters = self.bytes.clone();
            letters.retain(|&byte| byte != 0);
            scan(&letters)?;
        }
        Ok(())
    }
}

/// Says whether every common system can unpack a file with this name, inside of its folder.
fn is_portable_path(name: &str) -> bool {
    name.split('/').all(is_portable_name)
}

/// Reads up to `max_bytes` of the newest log lines, oldest file first.
fn recent_logs(
    log_dir: &Path,
    prefix: &str,
    oldest: i64,
    mut max_bytes: u64,
) -> Vec<(String, String)> {
    let mut logs = Vec::new();
    for log in log_files(log_dir, prefix).into_iter().rev() {
        if max_bytes == 0 || log.ends_before(oldest) {
            break;
        }
        match read_tail(&log.path, max_bytes) {
            Ok(text) => {
                max_bytes = max_bytes.saturating_sub(log.bytes);
                let text = recent_lines(&text, oldest);
                if !text.is_empty() {
                    logs.push((log.name, text));
                }
            }
            Err(error) => {
                tracing::warn!(%error, name = log.name, "cannot read a log for diagnostics");
            }
        }
    }
    logs.reverse();
    logs
}

/// Reads complete lines from the end of a file.
fn read_tail(path: &Path, max_bytes: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if start > 0 {
        // Half a line could show a secret whose name was cut off.
        let first_line = text.find('\n').map_or(text.len(), |newline| newline + 1);
        text.drain(..first_line);
    }
    Ok(text)
}

/// Keeps the lines from `oldest` on. A line without a time belongs to the line before it.
fn recent_lines(text: &str, oldest: i64) -> String {
    let mut is_recent = false;
    text.split_inclusive('\n')
        .filter(|line| {
            if let Some(time) = line_time(line) {
                is_recent = time >= oldest;
            }
            is_recent
        })
        .collect()
}

fn line_time(line: &str) -> Option<i64> {
    #[derive(Deserialize)]
    struct Line<'a> {
        #[serde(borrow)]
        timestamp: Cow<'a, str>,
    }
    let line: Line<'_> = serde_json::from_str(line).ok()?;
    parse_rfc3339_epoch_secs(&line.timestamp)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use zip::ZipArchive;

    use super::*;

    fn builder() -> DiagnosticsBuilder {
        DiagnosticsBuilder::new("sample-app", Arc::new(RedactionPolicy::standard()))
    }

    fn unpack(bundle: DiagnosticsBundle) -> Vec<(String, String)> {
        let mut archive = ZipArchive::new(Cursor::new(bundle.bytes)).expect("valid archive");
        (0..archive.len())
            .map(|index| {
                let mut file = archive.by_index(index).expect("entry");
                let mut text = String::new();
                file.read_to_string(&mut text).expect("text");
                (file.name().expect("name").into_owned(), text)
            })
            .collect()
    }

    #[test]
    fn entries_end_up_in_the_archive() {
        let mut builder = builder();
        builder
            .add_text("README.txt", "ready\n")
            .and_then(|builder| builder.add_json("state/app.json", &json!({"count": 3})))
            .and_then(|builder| builder.add_bytes("raw.bin", *b"\0\x01"))
            .expect("valid entries");
        let bundle = builder.build().expect("clean entries");
        assert!(bundle.filename.starts_with("sample-app-diagnostics-2"));
        assert_eq!(
            Path::new(&bundle.filename).extension(),
            Some("zip".as_ref())
        );
        assert_eq!(
            unpack(bundle),
            [
                ("README.txt".to_owned(), "ready\n".to_owned()),
                (
                    "state/app.json".to_owned(),
                    "{\n  \"count\": 3\n}".to_owned()
                ),
                ("raw.bin".to_owned(), "\0\u{1}".to_owned()),
            ]
        );
    }

    #[test]
    fn names_cannot_leave_the_folder_or_repeat() {
        for name in [
            "",
            "/a.txt",
            "../a.txt",
            "a/../b.txt",
            "a//b.txt",
            "a/./b.txt",
            "a\\b.txt",
            "C:a.txt",
            "a\n.txt",
            "a./b.txt",
            "nul.txt",
        ] {
            let error = builder().add_text(name, "x").map(|_| ()).expect_err(name);
            assert!(matches!(error, DiagnosticsError::InvalidName(_)), "{error}");
        }
        let mut builder = builder();
        builder.add_text("a.txt", "x").expect("new name");
        for name in ["a.txt", "A.TXT"] {
            let error = builder.add_text(name, "y").map(|_| ());
            assert!(matches!(error, Err(DiagnosticsError::DuplicateName(_))));
        }
    }

    #[test]
    fn one_private_value_stops_the_whole_archive() {
        type Add = fn(&mut DiagnosticsBuilder) -> Result<&mut DiagnosticsBuilder, DiagnosticsError>;
        let cases: [Add; 5] = [
            |builder| builder.add_text("bad", "sent Authorization: Basic hunter2"),
            |builder| builder.add_bytes("bad", *b"x Set-Cookie: sid=hunter2"),
            |builder| builder.add_bytes("bad", utf16("token=hunter2")),
            |builder| builder.add_json("bad", &json!({"list": [{"token": "hunter2"}]})),
            // In a document, even the name of a private field shows that something is wrong.
            |builder| builder.add_json("bad", &json!({"token": "[REDACTED]"})),
        ];
        for add in cases {
            let mut builder = builder();
            builder.add_text("good", "clean").expect("valid name");
            add(&mut builder).expect("only checked at the end");
            match builder.build() {
                Err(DiagnosticsError::PrivacyViolation(violation)) => {
                    assert_eq!(violation.entry, "bad");
                    assert!(!violation.to_string().contains("hunter2"), "{violation}");
                }
                other => panic!("expected a privacy violation, got {other:?}"),
            }
        }
    }

    /// Writes text like many Windows programs do.
    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn names_are_checked_as_well() {
        let mut builder = builder();
        let name = "logs/token=hunter2.txt";
        builder.add_text(name, "clean").expect("valid name");
        let error = builder.build().expect_err("a secret").to_string();
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[test]
    fn text_in_utf16_is_redacted_too() {
        let output = utf16("user=ada token=hunter2 n=1");
        let mut builder = builder();
        builder
            .add_redacted_text("output.txt", &String::from_utf8_lossy(&output))
            .expect("valid name");
        assert_eq!(
            unpack(builder.build().expect("everything private is gone")),
            [(
                "output.txt".to_owned(),
                "user=ada token=[REDACTED] n=1".to_owned()
            )]
        );
    }

    #[test]
    fn redacted_entries_always_pass() {
        let mut builder = builder();
        builder
            .add_redacted_text("output.txt", "{\"token\":\"hunter2\"}\ntoken=hunter2 n=1")
            .and_then(|builder| {
                builder.add_redacted_json("state.json", &json!({"token": "hunter2", "n": 1}))
            })
            .expect("valid entries");
        assert_eq!(
            unpack(builder.build().expect("everything private is gone")),
            [
                (
                    "output.txt".to_owned(),
                    "{\"token\":\"[REDACTED]\"}\ntoken=[REDACTED] n=1".to_owned()
                ),
                ("state.json".to_owned(), "{\n  \"n\": 1\n}".to_owned()),
            ]
        );
    }

    /// Creates the log of 2026-12-14 and 2026-12-15, with one line every six hours.
    fn write_logs(dir: &Path) {
        for day in [14, 15] {
            let text: String = [0, 6, 12, 18]
                .map(|hour| {
                    format!("{{\"timestamp\":\"2026-12-{day}T{hour:02}:00:00.5Z\",\"n\":{hour}}}\n")
                })
                .concat();
            fs::write(dir.join(format!("sample.log.2026-12-{day}")), text).expect("write");
        }
        fs::write(dir.join("other.log.2026-12-15"), "other").expect("write");
    }

    fn hours(text: &str) -> Vec<u64> {
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|line| line["n"].as_u64())
            .collect()
    }

    #[test]
    fn logs_start_at_the_given_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_logs(dir.path());
        let logs = |oldest: &str| {
            let oldest = parse_rfc3339_epoch_secs(oldest).expect("valid time");
            recent_logs(dir.path(), "sample.log", oldest, MAX_LOG_BYTES)
                .into_iter()
                .map(|(name, text)| (name, hours(&text)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            logs("2026-12-14T11:00:00Z"),
            [
                ("sample.log.2026-12-14".to_owned(), vec![12, 18]),
                ("sample.log.2026-12-15".to_owned(), vec![0, 6, 12, 18]),
            ]
        );
        assert_eq!(
            logs("2026-12-15T07:00:00Z"),
            [("sample.log.2026-12-15".to_owned(), vec![12, 18])]
        );
        assert_eq!(logs("2026-12-16T00:00:00Z"), []);
    }

    #[test]
    fn long_logs_keep_their_newest_complete_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_logs(dir.path());
        let line = "{\"timestamp\":\"2026-12-15T18:00:00.5Z\",\"n\":18}\n".len() as u64;
        // The last file has four lines of about this length, so the cut is inside a line.
        for (max_bytes, expected) in [
            (0, vec![]),
            (line / 2, vec![]),
            (2 * line + 5, vec![vec![12, 18]]),
            (6 * line, vec![vec![12, 18], vec![0, 6, 12, 18]]),
        ] {
            let logs: Vec<Vec<u64>> = recent_logs(dir.path(), "sample.log", 0, max_bytes)
                .iter()
                .map(|(_, text)| hours(text))
                .collect();
            assert_eq!(logs, expected, "{max_bytes} bytes");
        }
    }

    #[test]
    fn lines_without_a_time_stay_with_the_line_before() {
        let text = concat!(
            "cut off\n",
            "{\"timestamp\":\"1970-01-01T00:00:01Z\"}\nold\n",
            "{\"timestamp\":\"1970-01-01T00:00:09Z\"}\nnew\n",
            "{\"no\":\"time\"}\n",
        );
        assert_eq!(
            recent_lines(text, 5),
            "{\"timestamp\":\"1970-01-01T00:00:09Z\"}\nnew\n{\"no\":\"time\"}\n"
        );
    }

    #[test]
    fn logs_are_redacted_again_with_what_is_known_now() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = adjkit_core::time::utc_now_rfc3339();
        let name = format!("sample.log.{}", adjkit_core::time::utc_today());
        let line = format!("{{\"timestamp\":\"{now}\",\"message\":\"used key-5521\"}}\n");
        fs::write(dir.path().join(&name), &line).expect("write");
        let policy = RedactionPolicy::standard().with_extra_secret_literal("key-5521");
        let mut builder = DiagnosticsBuilder::new("sample-app", Arc::new(policy));
        builder
            .add_recent_logs(dir.path(), "sample.log", Duration::from_hours(24))
            .and_then(|builder| {
                let missing = dir.path().join("missing");
                builder.add_recent_logs(&missing, "sample.log", Duration::from_hours(24))
            })
            .expect("valid entries");
        assert_eq!(
            unpack(builder.build().expect("clean")),
            [(
                format!("logs/{name}"),
                line.replace("key-5521", "[REDACTED]")
            )]
        );
    }
}
