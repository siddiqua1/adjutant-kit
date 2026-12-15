//! Fail-closed diagnostics bundle assembly with in-memory ZIP output.

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use adjkit_core::redact::{PrivacyViolation, RedactionPolicy};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// A completed diagnostics archive ready for export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsBundle {
    /// Suggested archive filename.
    pub filename: String,
    /// Raw ZIP archive bytes.
    pub bytes: Vec<u8>,
}

/// Errors produced while staging or building a diagnostics bundle.
#[derive(Debug, thiserror::Error)]
pub enum DiagnosticsError {
    /// An entry violated the active redaction policy.
    #[error("privacy violation: {0}")]
    PrivacyViolation(#[from] PrivacyViolation),
    /// The bundle could not be assembled from the provided entries.
    #[error("diagnostics build failed: {0}")]
    Build(String),
}

impl From<zip::result::ZipError> for DiagnosticsError {
    fn from(err: zip::result::ZipError) -> Self {
        Self::Build(err.to_string())
    }
}

impl From<serde_json::Error> for DiagnosticsError {
    fn from(err: serde_json::Error) -> Self {
        Self::Build(err.to_string())
    }
}

/// Collects diagnostics entries and builds a privacy-scanned ZIP archive.
#[derive(Debug, Clone)]
pub struct DiagnosticsBuilder {
    filename: String,
    entries: Vec<(String, Vec<u8>)>,
}

impl DiagnosticsBuilder {
    /// Creates an empty builder that will produce the given archive filename.
    #[must_use]
    pub fn new(filename: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            entries: Vec::new(),
        }
    }

    /// Adds raw bytes under a safe relative archive path.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticsError::Build`] when the entry name is empty,
    /// unsafe, or duplicates an existing entry.
    pub fn add_bytes(
        &mut self,
        name: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<&mut Self, DiagnosticsError> {
        let name = name.into();
        validate_entry_name(&name)?;
        if self.entries.iter().any(|(existing, _)| existing == &name) {
            return Err(DiagnosticsError::Build(format!(
                "duplicate diagnostics entry `{name}`"
            )));
        }
        self.entries.push((name, bytes.into()));
        Ok(self)
    }

    /// Adds UTF-8 text under a safe relative archive path.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticsError::Build`] when the entry name is empty,
    /// unsafe, or duplicates an existing entry.
    pub fn add_text(
        &mut self,
        name: impl Into<String>,
        text: impl AsRef<str>,
    ) -> Result<&mut Self, DiagnosticsError> {
        self.add_bytes(name, text.as_ref().as_bytes().to_vec())
    }

    /// Serializes a value as pretty JSON and adds it under a safe archive path.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticsError::Build`] when serialization fails, the entry
    /// name is empty, unsafe, or duplicates an existing entry.
    pub fn add_json<T: serde::Serialize + ?Sized>(
        &mut self,
        name: impl Into<String>,
        value: &T,
    ) -> Result<&mut Self, DiagnosticsError> {
        let bytes = serde_json::to_vec_pretty(value)?;
        self.add_bytes(name, bytes)
    }

    /// Collects recent log files from `log_dir`, redacts their tails, and adds
    /// them under `logs/<filename>`.
    ///
    /// Files must be named `<prefix>.*`. The newest files by modification time
    /// (then descending filename) are selected, up to `max_files`. Each file's
    /// tail is limited to `max_bytes_per_file` bytes before redaction.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be read, an entry name is
    /// rejected, or a redacted entry cannot be staged.
    pub fn add_redacted_recent_logs(
        &mut self,
        log_dir: &Path,
        prefix: &str,
        max_files: usize,
        max_bytes_per_file: usize,
        policy: &RedactionPolicy,
    ) -> Result<usize, DiagnosticsError> {
        if !log_dir.is_dir() {
            return Ok(0);
        }

        let match_prefix = format!("{prefix}.");
        let mut candidates: Vec<(SystemTime, String, PathBuf)> = Vec::new();
        let read_dir =
            std::fs::read_dir(log_dir).map_err(|err| DiagnosticsError::Build(err.to_string()))?;
        for entry in read_dir {
            let entry = entry.map_err(|err| DiagnosticsError::Build(err.to_string()))?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !name.starts_with(&match_prefix) {
                continue;
            }
            let metadata = entry
                .metadata()
                .map_err(|err| DiagnosticsError::Build(err.to_string()))?;
            if !metadata.is_file() {
                continue;
            }
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            candidates.push((modified, name.to_owned(), entry.path()));
        }

        candidates.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));

        let mut added = 0_usize;
        for (_, name, path) in candidates.into_iter().take(max_files) {
            let tail = read_tail(&path, max_bytes_per_file)?;
            let tail_text = String::from_utf8_lossy(&tail);
            let redacted = policy.redact_text(&tail_text);
            self.add_bytes(format!("logs/{name}"), redacted.into_bytes())?;
            added += 1;
        }
        Ok(added)
    }

    /// Scans every entry against the policy and assembles a deflate-compressed
    /// ZIP archive entirely in memory.
    ///
    /// # Errors
    ///
    /// Returns [`DiagnosticsError::PrivacyViolation`] if any entry contains
    /// prohibited material. In that case no archive is produced.
    pub fn build(&self, policy: &RedactionPolicy) -> Result<DiagnosticsBundle, DiagnosticsError> {
        for (name, bytes) in &self.entries {
            policy.scan_for_violations(name, bytes)?;
        }

        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o644);
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in &self.entries {
            writer.start_file(name.as_str(), options)?;
            writer
                .write_all(bytes)
                .map_err(|err| DiagnosticsError::Build(err.to_string()))?;
        }
        let cursor = writer.finish()?;

        Ok(DiagnosticsBundle {
            filename: self.filename.clone(),
            bytes: cursor.into_inner(),
        })
    }
}

fn validate_entry_name(name: &str) -> Result<(), DiagnosticsError> {
    if name.is_empty() {
        return Err(DiagnosticsError::Build(
            "diagnostics entry name must not be empty".to_owned(),
        ));
    }
    if name.starts_with('/') || name.contains('\\') || name.contains('\0') {
        return Err(DiagnosticsError::Build(format!(
            "unsafe diagnostics entry path `{name}`"
        )));
    }
    for segment in name.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(DiagnosticsError::Build(format!(
                "unsafe diagnostics entry path `{name}`"
            )));
        }
    }
    Ok(())
}

fn read_tail(path: &Path, max_bytes: usize) -> Result<Vec<u8>, DiagnosticsError> {
    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut file = File::open(path).map_err(|err| DiagnosticsError::Build(err.to_string()))?;
    let length = file
        .metadata()
        .map_err(|err| DiagnosticsError::Build(err.to_string()))?
        .len();
    let start = length.saturating_sub(max_bytes_u64);
    file.seek(SeekFrom::Start(start))
        .map_err(|err| DiagnosticsError::Build(err.to_string()))?;
    let mut tail = Vec::new();
    file.take(max_bytes_u64)
        .read_to_end(&mut tail)
        .map_err(|err| DiagnosticsError::Build(err.to_string()))?;
    Ok(tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_zip_with_decompressible_entries() {
        let policy = RedactionPolicy::standard();
        let payload = serde_json::json!({
            "app_id": "sample-app",
            "count": 3,
            "items": ["alpha", "beta"],
        });
        let mut builder = DiagnosticsBuilder::new("bundle.zip");
        builder
            .add_text("notes/readme.txt", "diagnostics ready\n")
            .expect("text entry accepted")
            .add_json("reports/state.json", &payload)
            .expect("json entry accepted")
            .add_bytes("blobs/raw.bin", vec![0_u8, 1, 2, 255])
            .expect("bytes entry accepted");

        let bundle = builder.build(&policy).expect("archive builds");
        assert_eq!(bundle.filename, "bundle.zip");
        assert!(bundle.bytes.starts_with(b"PK"));

        let mut archive =
            zip::ZipArchive::new(Cursor::new(bundle.bytes)).expect("archive opens cleanly");
        assert_eq!(archive.len(), 3);

        let mut readme = String::new();
        archive
            .by_name("notes/readme.txt")
            .expect("readme entry exists")
            .read_to_string(&mut readme)
            .expect("readme decompresses");
        assert_eq!(readme, "diagnostics ready\n");

        let mut json_text = String::new();
        archive
            .by_name("reports/state.json")
            .expect("json entry exists")
            .read_to_string(&mut json_text)
            .expect("json decompresses");
        let expected_json = serde_json::to_string_pretty(&payload).expect("json serializes");
        assert_eq!(json_text, expected_json);

        let mut raw = Vec::new();
        archive
            .by_name("blobs/raw.bin")
            .expect("binary entry exists")
            .read_to_end(&mut raw)
            .expect("binary decompresses");
        assert_eq!(raw, vec![0_u8, 1, 2, 255]);
    }

    #[test]
    fn rejects_unsafe_and_duplicate_entry_names() {
        for bad_name in [
            "",
            "/absolute.txt",
            "../escape.txt",
            "nested/../../escape.txt",
            "nested//double.txt",
            "nested/./dot.txt",
            r"nested\..\windows.txt",
        ] {
            let mut builder = DiagnosticsBuilder::new("bundle.zip");
            let err = builder
                .add_text(bad_name, "value")
                .expect_err("unsafe entry name must fail");
            assert!(
                matches!(err, DiagnosticsError::Build(_)),
                "unexpected error for {bad_name:?}: {err:?}"
            );
        }

        let mut builder = DiagnosticsBuilder::new("bundle.zip");
        builder
            .add_text("dup.txt", "one")
            .expect("first entry accepted");
        let duplicate = builder
            .add_bytes("dup.txt", vec![2_u8])
            .expect_err("duplicate entry must fail");
        assert!(matches!(duplicate, DiagnosticsError::Build(_)));
    }

    #[test]
    fn collects_newest_logs_redacts_tails_and_ignores_unrelated_files() {
        let temp = tempfile::TempDir::new().expect("temp dir created");
        let logs_dir = temp.path().join("logs");
        std::fs::create_dir_all(&logs_dir).expect("logs dir created");

        std::fs::write(logs_dir.join("sample.log.2026-01-01"), "old line\n")
            .expect("old log written");
        std::fs::write(
            logs_dir.join("sample.log.2026-01-02"),
            "Bearer token-two\n/home/acct-alpha/config.json\nSECOND_END",
        )
        .expect("second log written");

        let head = "HEAD_MARKER_SHOULD_BE_TRUNCATED_".repeat(4);
        let newest = format!("{head}Bearer token-three\n/home/acct-alpha/app/file\nTAIL_END");
        std::fs::write(logs_dir.join("sample.log.2026-01-03"), newest).expect("newest log written");
        std::fs::write(logs_dir.join("other.log.2026-01-04"), "unrelated other\n")
            .expect("other log written");
        std::fs::write(logs_dir.join("sample.log"), "missing dot suffix\n")
            .expect("non-matching log written");
        std::fs::create_dir(logs_dir.join("sample.log.2026-01-05"))
            .expect("matching directory created");

        let policy = RedactionPolicy::standard();
        let mut builder = DiagnosticsBuilder::new("logs.zip");
        let added = builder
            .add_redacted_recent_logs(&logs_dir, "sample.log", 2, 64, &policy)
            .expect("logs collected");
        assert_eq!(added, 2);

        let bundle = builder.build(&policy).expect("archive builds");
        let mut archive =
            zip::ZipArchive::new(Cursor::new(bundle.bytes)).expect("archive opens cleanly");
        assert_eq!(archive.len(), 2);
        assert!(archive.by_name("logs/sample.log.2026-01-01").is_err());
        assert!(archive.by_name("logs/other.log.2026-01-04").is_err());
        assert!(archive.by_name("logs/sample.log").is_err());
        assert!(archive.by_name("logs/sample.log.2026-01-05").is_err());

        let mut newest_text = String::new();
        archive
            .by_name("logs/sample.log.2026-01-03")
            .expect("newest log entry exists")
            .read_to_string(&mut newest_text)
            .expect("newest log decompresses");
        assert!(!newest_text.contains("HEAD_MARKER"));
        assert!(newest_text.contains("TAIL_END"));
        assert!(newest_text.contains("[REDACTED_BEARER]"));
        assert!(newest_text.contains("<HOME>/app/file"));
        assert!(!newest_text.contains("Bearer "));
        assert!(!newest_text.contains("/home/acct-alpha"));

        let mut second_text = String::new();
        archive
            .by_name("logs/sample.log.2026-01-02")
            .expect("second log entry exists")
            .read_to_string(&mut second_text)
            .expect("second log decompresses");
        assert!(second_text.contains("[REDACTED_BEARER]"));
        assert!(second_text.contains("<HOME>/config.json"));
        assert!(!second_text.contains("token-two"));
        assert!(!second_text.contains("/home/acct-alpha"));
    }

    #[test]
    fn missing_log_directory_returns_zero() {
        let temp = tempfile::TempDir::new().expect("temp dir created");
        let policy = RedactionPolicy::standard();
        let mut builder = DiagnosticsBuilder::new("logs.zip");
        let added = builder
            .add_redacted_recent_logs(
                &temp.path().join("does-not-exist"),
                "sample.log",
                3,
                1024,
                &policy,
            )
            .expect("missing dir is not an error");
        assert_eq!(added, 0);
    }

    #[test]
    fn build_fails_closed_on_raw_secret_substring() {
        let policy = RedactionPolicy::standard();
        let mut builder = DiagnosticsBuilder::new("bundle.zip");
        builder
            .add_text(
                "notes/raw.txt",
                "request Authorization: Bearer secret-token-123",
            )
            .expect("raw entry staged");

        let err = builder
            .build(&policy)
            .expect_err("raw secret must fail build");
        match err {
            DiagnosticsError::PrivacyViolation(violation) => {
                assert_eq!(violation.entry, "notes/raw.txt");
                assert!(violation.reason.contains("denied substring"));
            }
            DiagnosticsError::Build(reason) => {
                panic!("unexpected build error: {reason}")
            }
        }
    }

    #[test]
    fn build_fails_closed_on_sensitive_json_keys_across_policy_modes() {
        let strict_policy = RedactionPolicy::standard();
        let payload = serde_json::json!({"token": "[REDACTED]"});
        let mut strict_builder = DiagnosticsBuilder::new("strict.zip");
        strict_builder
            .add_json("reports/state.json", &payload)
            .expect("json entry staged");
        let err = strict_builder
            .build(&strict_policy)
            .expect_err("strict json scan rejects sensitive key");
        match err {
            DiagnosticsError::PrivacyViolation(violation) => {
                assert_eq!(violation.entry, "reports/state.json");
                assert!(violation.reason.contains("sensitive JSON key"));
            }
            DiagnosticsError::Build(reason) => {
                panic!("unexpected build error: {reason}")
            }
        }

        let relaxed_policy = RedactionPolicy::standard().with_strict_json_keys(false);
        let mut redacted_builder = DiagnosticsBuilder::new("relaxed.zip");
        redacted_builder
            .add_json("reports/state.json", &payload)
            .expect("redacted json entry staged");
        redacted_builder
            .build(&relaxed_policy)
            .expect("relaxed policy allows redacted sensitive key");

        let mut plain_builder = DiagnosticsBuilder::new("plain.zip");
        plain_builder
            .add_json("reports/plain.json", &serde_json::json!({"token": "plain"}))
            .expect("plain json entry staged");
        let plain_err = plain_builder
            .build(&relaxed_policy)
            .expect_err("non-strict scan still rejects unredacted sensitive key");
        match plain_err {
            DiagnosticsError::PrivacyViolation(violation) => {
                assert_eq!(violation.entry, "reports/plain.json");
                assert!(violation.reason.contains("sensitive JSON key"));
            }
            DiagnosticsError::Build(reason) => {
                panic!("unexpected build error: {reason}")
            }
        }

        let mut raw_builder = DiagnosticsBuilder::new("raw.zip");
        raw_builder
            .add_bytes("logs/raw.bin", b"x Set-Cookie: sid=secret".to_vec())
            .expect("raw bytes staged");
        let raw_err = raw_builder
            .build(&relaxed_policy)
            .expect_err("non-json scan rejects denied substring");
        match raw_err {
            DiagnosticsError::PrivacyViolation(violation) => {
                assert_eq!(violation.entry, "logs/raw.bin");
                assert!(violation.reason.contains("denied substring"));
            }
            DiagnosticsError::Build(reason) => {
                panic!("unexpected build error: {reason}")
            }
        }
    }
}
