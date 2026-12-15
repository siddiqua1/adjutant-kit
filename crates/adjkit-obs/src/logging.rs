//! Privacy-first logging initialization, redacting writers, and log retention.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use adjkit_core::redact::RedactionPolicy;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::RollingFileAppender;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Selects how a process emits logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogMode {
    /// Long-running service mode with daily rolling files under `<data_dir>/logs`.
    Serve,
    /// CLI mode that optionally mirrors logs to an explicit file.
    Cli {
        /// Explicit log file path, or `None` to log to stderr only.
        log_file: Option<PathBuf>,
    },
}

/// Configuration for logging initialization and retention.
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// Application name used in diagnostics and logging metadata.
    pub app_name: String,
    /// Prefix for rolling log files.
    pub log_file_prefix: String,
    /// Default `EnvFilter` directive used when `RUST_LOG` is unset.
    pub default_filter: String,
    /// Number of days to retain dated log files.
    pub retention_days: u32,
    /// Maximum total size, in bytes, of retained log files.
    pub max_total_bytes: u64,
    /// Redaction policy applied to all log output.
    pub redaction: Arc<RedactionPolicy>,
    /// Logging mode for the process.
    pub mode: LogMode,
}

impl LogConfig {
    /// Creates a configuration with sensible defaults: 7-day retention,
    /// a 50 MiB total cap, standard redaction, and [`LogMode::Serve`].
    #[must_use]
    pub fn new(
        app_name: impl Into<String>,
        log_file_prefix: impl Into<String>,
        default_filter: impl Into<String>,
    ) -> Self {
        Self {
            app_name: app_name.into(),
            log_file_prefix: log_file_prefix.into(),
            default_filter: default_filter.into(),
            retention_days: 7,
            max_total_bytes: 50 * 1024 * 1024,
            redaction: Arc::new(RedactionPolicy::standard()),
            mode: LogMode::Serve,
        }
    }
}

/// Guard that keeps the non-blocking file appender worker alive.
#[derive(Debug, Default)]
#[must_use]
pub struct LogGuard {
    _file: Option<WorkerGuard>,
}

/// Line-buffered writer that redacts complete lines before forwarding them.
pub struct RedactingWriter<W: Write> {
    inner: W,
    policy: Arc<RedactionPolicy>,
    buffer: Vec<u8>,
}

impl<W: Write> RedactingWriter<W> {
    /// Creates a writer wrapping `inner` with the given redaction policy.
    #[must_use]
    pub fn new(inner: W, policy: Arc<RedactionPolicy>) -> Self {
        Self {
            inner,
            policy,
            buffer: Vec::new(),
        }
    }

    fn write_redacted(&mut self, line: &[u8]) -> io::Result<()> {
        let text = String::from_utf8_lossy(line);
        let redacted = self.policy.redact_text(text.as_ref());
        self.inner.write_all(redacted.as_bytes())
    }

    fn flush_partial(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.write_redacted(&line)?;
        }
        self.inner.flush()
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(buf);
        while let Some(newline) = self.buffer.iter().position(|&byte| byte == b'\n') {
            let mut line = self.buffer.drain(..=newline).collect::<Vec<_>>();
            line.pop();
            self.write_redacted(&line)?;
            self.inner.write_all(b"\n")?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_partial()
    }
}

impl<W: Write> Drop for RedactingWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush_partial();
    }
}

/// [`MakeWriter`] adapter that wraps each writer in a [`RedactingWriter`].
#[derive(Clone)]
pub struct RedactingMakeWriter<M> {
    inner: M,
    policy: Arc<RedactionPolicy>,
}

impl<M> RedactingMakeWriter<M> {
    /// Creates a make-writer using `inner` and the given redaction policy.
    #[must_use]
    pub fn new(inner: M, policy: Arc<RedactionPolicy>) -> Self {
        Self { inner, policy }
    }
}

impl<'a, M> MakeWriter<'a> for RedactingMakeWriter<M>
where
    M: for<'b> MakeWriter<'b> + 'static,
{
    type Writer = RedactingWriter<<M as MakeWriter<'a>>::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter::new(self.inner.make_writer(), Arc::clone(&self.policy))
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RedactingWriter::new(self.inner.make_writer_for(meta), Arc::clone(&self.policy))
    }
}

/// Initializes global logging with redaction, stderr output, and optional file output.
pub fn init_logging(data_dir: &Path, config: &LogConfig) -> LogGuard {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(&config.default_filter));
    let stderr_layer =
        tracing_subscriber::fmt::layer()
            .compact()
            .with_writer(RedactingMakeWriter::new(
                std::io::stderr,
                Arc::clone(&config.redaction),
            ));

    let file_target = match &config.mode {
        LogMode::Serve => build_serve_file(data_dir, config),
        LogMode::Cli { log_file } => log_file.as_deref().and_then(build_cli_file),
    };

    if let Some(appender) = file_target {
        let (non_blocking, guard) = tracing_appender::non_blocking(appender);
        let file_layer = tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_span_list(true)
            .with_ansi(false)
            .with_writer(RedactingMakeWriter::new(
                non_blocking,
                Arc::clone(&config.redaction),
            ));
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(stderr_layer)
            .with(file_layer)
            .try_init();
        LogGuard { _file: Some(guard) }
    } else {
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(stderr_layer)
            .try_init();
        LogGuard::default()
    }
}

fn build_serve_file(data_dir: &Path, config: &LogConfig) -> Option<RollingFileAppender> {
    let log_dir = data_dir.join("logs");
    if let Err(err) = fs::create_dir_all(&log_dir) {
        eprintln!(
            "warning: failed to create log directory {}: {err}",
            log_dir.display()
        );
        return None;
    }
    let _ = sweep_logs(
        &log_dir,
        &config.log_file_prefix,
        today_utc_days(),
        config.retention_days,
        config.max_total_bytes,
    );
    Some(tracing_appender::rolling::daily(
        &log_dir,
        &config.log_file_prefix,
    ))
}

fn build_cli_file(path: &Path) -> Option<RollingFileAppender> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Err(err) = fs::create_dir_all(parent) {
        eprintln!(
            "warning: failed to create log directory {}: {err}",
            parent.display()
        );
        return None;
    }
    let Some(file_name) = path.file_name() else {
        eprintln!(
            "warning: invalid log file path {}; falling back to stderr only",
            path.display()
        );
        return None;
    };
    Some(tracing_appender::rolling::never(parent, file_name))
}

/// Returns the number of whole days since the Unix epoch in UTC.
#[must_use]
pub fn today_utc_days() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    i64::try_from(secs / 86_400).unwrap_or(0)
}

/// Converts days since the Unix epoch to a proleptic Gregorian `(year, month, day)`.
///
/// Uses Howard Hinnant's civil-from-days algorithm.
#[must_use]
pub fn utc_days_to_ymd(days: i64) -> (i32, u8, u8) {
    let z = days.saturating_add(719_468);
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(month <= 2);

    let year = i32::try_from(year).unwrap_or(if year < 0 { i32::MIN } else { i32::MAX });
    let month = u8::try_from(month).unwrap_or(1);
    let day = u8::try_from(day).unwrap_or(1);
    (year, month, day)
}

/// Converts a proleptic Gregorian UTC date to days since the Unix epoch.
///
/// Returns `None` for invalid months or days. Uses Howard Hinnant's
/// days-from-civil algorithm.
#[must_use]
pub fn ymd_to_utc_days(year: i32, month: u8, day: u8) -> Option<i64> {
    if !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(i64::from(year), month);
    if day == 0 || day > max_day {
        return None;
    }

    let y = i64::from(year);
    let m = i64::from(month);
    let d = i64::from(day);
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?.checked_add(doe - 719_468)
}

fn days_in_month(year: i64, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Returns the current UTC time as a compact `YYYYMMDDTHHMMSSZ` string.
#[must_use]
pub fn utc_now_compact() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let remainder = secs % 86_400;
    let hour = remainder / 3_600;
    let minute = (remainder % 3_600) / 60;
    let second = remainder % 60;
    let (year, month, day) = utc_days_to_ymd(days);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Parses `<prefix>.YYYY-MM-DD` into days since the Unix epoch.
#[must_use]
pub fn parse_log_date_suffix(file_name: &str, prefix: &str) -> Option<i64> {
    let rest = file_name.strip_prefix(prefix)?.strip_prefix('.')?;
    if rest.len() != 10 {
        return None;
    }
    let bytes = rest.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year_part = rest.get(0..4)?;
    let month_part = rest.get(5..7)?;
    let day_part = rest.get(8..10)?;
    if !year_part.bytes().all(|byte| byte.is_ascii_digit())
        || !month_part.bytes().all(|byte| byte.is_ascii_digit())
        || !day_part.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let year = year_part.parse::<i32>().ok()?;
    let month = month_part.parse::<u8>().ok()?;
    let day = day_part.parse::<u8>().ok()?;
    ymd_to_utc_days(year, month, day)
}

struct LogFileEntry {
    path: PathBuf,
    name: String,
    date: Option<i64>,
    modified: u64,
    size: u64,
}

/// Evicts aged and oversized log files from `log_dir`.
///
/// Only files whose names start with `<prefix>.` are considered. Files whose
/// parsed date is older than `retention_days` (`today_days - file_days > retention_days`)
/// are removed first. Remaining files are then removed oldest-first until their
/// total size is at most `max_total_bytes`. Returns the number of removed files.
#[must_use]
pub fn sweep_logs(
    log_dir: &Path,
    prefix: &str,
    today_days: i64,
    retention_days: u32,
    max_total_bytes: u64,
) -> usize {
    let Ok(entries) = fs::read_dir(log_dir) else {
        return 0;
    };
    let name_prefix = format!("{prefix}.");
    let retention = i64::from(retention_days);
    let mut removed = 0_usize;
    let mut files = Vec::new();

    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(&name_prefix) {
            continue;
        }
        let date = parse_log_date_suffix(&name, prefix);
        if let Some(file_days) = date
            && today_days.saturating_sub(file_days) > retention
        {
            if fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
            continue;
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        files.push(LogFileEntry {
            path: entry.path(),
            name,
            date,
            modified,
            size: metadata.len(),
        });
    }

    files.sort_by(|a, b| {
        let a_key = (a.date.unwrap_or(i64::MAX), a.modified, a.name.as_str());
        let b_key = (b.date.unwrap_or(i64::MAX), b.modified, b.name.as_str());
        a_key.cmp(&b_key)
    });

    let mut total = files
        .iter()
        .fold(0_u64, |acc, file| acc.saturating_add(file.size));
    for file in &files {
        if total <= max_total_bytes {
            break;
        }
        if fs::remove_file(&file.path).is_ok() {
            total = total.saturating_sub(file.size);
            removed += 1;
        }
    }

    removed
}

#[cfg(test)]
mod tests {
    use super::{
        LogConfig, LogMode, RedactingWriter, parse_log_date_suffix, sweep_logs, today_utc_days,
        utc_days_to_ymd, utc_now_compact, ymd_to_utc_days,
    };
    use adjkit_core::redact::{REDACTED_PLACEHOLDER, RedactionPolicy};
    use std::fs;
    use std::io::Write as _;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn log_config_new_uses_documented_defaults() {
        let config = LogConfig::new("sample-app", "sample-app", "info");
        assert_eq!(config.app_name, "sample-app");
        assert_eq!(config.log_file_prefix, "sample-app");
        assert_eq!(config.default_filter, "info");
        assert_eq!(config.retention_days, 7);
        assert_eq!(config.max_total_bytes, 50 * 1024 * 1024);
        assert_eq!(config.mode, LogMode::Serve);
        assert_eq!(*config.redaction, RedactionPolicy::standard());
    }

    #[test]
    fn redacting_writer_redacts_text_lines_and_partial_flush() {
        let policy = Arc::new(RedactionPolicy::standard());
        let mut output = Vec::new();
        {
            let mut writer = RedactingWriter::new(&mut output, policy);
            writer
                .write_all(b"GET /?token=secret_token_123&user=acct_alpha\nAuthorization: Bearer topsecret\n")
                .expect("write succeeds");
            writer
                .write_all(b"tail Bearer partial-secret")
                .expect("partial write succeeds");
            writer.flush().expect("flush succeeds");
        }
        let text = String::from_utf8(output).expect("valid utf8");
        assert_eq!(
            text,
            "GET /?token=[REDACTED]&user=acct_alpha\n[REDACTED_HEADER]\ntail [REDACTED_BEARER]"
        );
        assert!(!text.contains("secret_token_123"));
        assert!(!text.contains("topsecret"));
        assert!(!text.contains("partial-secret"));
    }

    #[test]
    fn redacting_writer_redacts_json_lines() {
        let policy = Arc::new(RedactionPolicy::standard());
        let mut output = Vec::new();
        {
            let mut writer = RedactingWriter::new(&mut output, policy);
            let line = r#"{"user":"acct_alpha","path":"/home/acct-alpha/file","url":"https://example.test/x?token=secret_token_123&page=2"}"#;
            let block = format!("{line}\n{line}\n");
            writer.write_all(block.as_bytes()).expect("write succeeds");
        }
        let text = String::from_utf8(output).expect("valid utf8");
        let expected_line = r#"{"user":"acct_alpha","path":"<HOME>/file","url":"https://example.test/x?token=[REDACTED]&page=2"}"#;
        assert_eq!(text, format!("{expected_line}\n{expected_line}\n"));
        assert!(!text.contains("acct-alpha"));
        assert!(!text.contains("secret_token_123"));
    }

    #[test]
    fn utc_date_conversion_round_trips() {
        let samples = [
            (1970, 1, 1),
            (1969, 12, 31),
            (2000, 2, 29),
            (2024, 2, 29),
            (2026, 12, 15),
            (1900, 3, 1),
            (2100, 1, 1),
        ];
        for (year, month, day) in samples {
            let days = ymd_to_utc_days(year, month, day).expect("valid date");
            assert_eq!(utc_days_to_ymd(days), (year, month, day));
        }
        assert_eq!(ymd_to_utc_days(1970, 1, 1), Some(0));
        assert_eq!(utc_days_to_ymd(0), (1970, 1, 1));
        assert_eq!(ymd_to_utc_days(2000, 1, 1), Some(10_957));
    }

    #[test]
    fn utc_date_conversion_rejects_invalid_dates() {
        assert_eq!(ymd_to_utc_days(2026, 0, 1), None);
        assert_eq!(ymd_to_utc_days(2026, 13, 1), None);
        assert_eq!(ymd_to_utc_days(2026, 2, 29), None);
        assert_eq!(ymd_to_utc_days(2026, 4, 31), None);
        assert_eq!(ymd_to_utc_days(2026, 1, 0), None);
        assert_eq!(
            ymd_to_utc_days(2024, 2, 29),
            Some(ymd_to_utc_days(2024, 2, 28).unwrap() + 1)
        );
    }

    #[test]
    fn parse_log_date_suffix_handles_valid_and_invalid_names() {
        let expected = ymd_to_utc_days(2026, 12, 15).expect("valid date");
        assert_eq!(
            parse_log_date_suffix("sample-app.2026-12-15", "sample-app"),
            Some(expected)
        );
        assert_eq!(
            parse_log_date_suffix("sample-app.2026-02-30", "sample-app"),
            None
        );
        assert_eq!(
            parse_log_date_suffix("sample-app.2026-12-15.log", "sample-app"),
            None
        );
        assert_eq!(
            parse_log_date_suffix("other-app.2026-12-15", "sample-app"),
            None
        );
        assert_eq!(parse_log_date_suffix("sample-app.log", "sample-app"), None);
        assert_eq!(
            parse_log_date_suffix("sample-app.2026-1-5", "sample-app"),
            None
        );
    }

    #[test]
    fn utc_now_compact_has_expected_shape() {
        let stamp = utc_now_compact();
        assert_eq!(stamp.len(), 16);
        assert!(stamp.ends_with('Z'));
        assert_eq!(stamp.as_bytes().get(8), Some(&b'T'));
        let (year, month, day) = utc_days_to_ymd(today_utc_days());
        assert!(year >= 2024);
        assert!((1..=12).contains(&month));
        assert!((1..=31).contains(&day));
    }

    fn dated_name(days: i64) -> String {
        let (year, month, day) = utc_days_to_ymd(days);
        format!("sample-app.{year:04}-{month:02}-{day:02}")
    }

    #[test]
    fn sweep_logs_returns_zero_for_missing_directory() {
        let temp = TempDir::new().expect("tempdir");
        let missing = temp.path().join("missing");
        assert_eq!(sweep_logs(&missing, "sample-app", 20_000, 7, 1024), 0);
    }

    #[test]
    fn sweep_logs_evicts_aged_files_and_preserves_unrelated_files() {
        let temp = TempDir::new().expect("tempdir");
        let today = ymd_to_utc_days(2026, 12, 15).expect("valid date");
        let old_name = dated_name(today - 10);
        let boundary_name = dated_name(today - 7);
        let today_name = dated_name(today);
        let future_name = dated_name(today + 1);
        fs::write(temp.path().join(&old_name), b"old").expect("write old");
        fs::write(temp.path().join(&boundary_name), b"boundary").expect("write boundary");
        fs::write(temp.path().join(&today_name), b"today").expect("write today");
        fs::write(temp.path().join(&future_name), b"future").expect("write future");
        fs::write(temp.path().join("unrelated.2020-01-01"), b"keep").expect("write unrelated");
        fs::write(temp.path().join("notes.txt"), b"keep").expect("write notes");
        fs::write(temp.path().join("sample-app-other.2020-01-01"), b"keep")
            .expect("write similar prefix");

        let removed = sweep_logs(temp.path(), "sample-app", today, 7, u64::MAX);
        assert_eq!(removed, 1);
        assert!(!temp.path().join(&old_name).exists());
        assert!(temp.path().join(&boundary_name).exists());
        assert!(temp.path().join(&today_name).exists());
        assert!(temp.path().join(&future_name).exists());
        assert!(temp.path().join("unrelated.2020-01-01").exists());
        assert!(temp.path().join("notes.txt").exists());
        assert!(temp.path().join("sample-app-other.2020-01-01").exists());
    }

    #[test]
    fn sweep_logs_trims_oldest_files_to_size_cap() {
        let temp = TempDir::new().expect("tempdir");
        let today = ymd_to_utc_days(2026, 12, 15).expect("valid date");
        let oldest = dated_name(today - 2);
        let middle = dated_name(today - 1);
        let newest = dated_name(today);
        for name in [&oldest, &middle, &newest] {
            fs::write(temp.path().join(name), vec![b'x'; 100]).expect("write log");
        }

        let removed = sweep_logs(temp.path(), "sample-app", today, 7, 150);
        assert_eq!(removed, 2);
        assert!(!temp.path().join(&oldest).exists());
        assert!(!temp.path().join(&middle).exists());
        assert!(temp.path().join(&newest).exists());

        let removed = sweep_logs(temp.path(), "sample-app", today, 7, 50);
        assert_eq!(removed, 1);
        assert!(!temp.path().join(&newest).exists());
    }

    #[test]
    fn redaction_policy_still_matches_placeholder_constant() {
        let policy = RedactionPolicy::standard();
        assert_eq!(
            policy.redact_text("token=abc"),
            format!("token={REDACTED_PLACEHOLDER}")
        );
    }
}
