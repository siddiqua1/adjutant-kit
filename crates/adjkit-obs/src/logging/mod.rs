//! Logs that contain no secrets and never fill the disk.
//!
//! Call [`init_logging`] once at the start and keep the [`LogGuard`] until the end. Everything
//! that goes through [`tracing`] is then written to stderr for people and as one JSON object per
//! line to a file for programs. Panics are logged as well.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use adjkit_core::redact::RedactionPolicy;
use tracing::Subscriber;
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Registry, fmt, reload};

mod file;
mod writer;

use file::DailyFile;
pub(crate) use file::log_files;
use writer::ForPeople;
pub use writer::{RedactingMakeWriter, RedactingWriter};

/// Where a process writes its log, besides stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogMode {
    /// Daily files in [`log_dir`], for applications that keep running.
    Serve,
    /// One file, or none, for commands that end soon.
    Cli {
        /// File to append to.
        log_file: Option<PathBuf>,
    },
}

/// Settings for [`init_logging`].
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// First part of the file names, which continue with the date.
    pub file_prefix: String,
    /// What is logged unless the environment variable `RUST_LOG` says something else, such as
    /// `warn,sample_app=info`.
    pub default_filter: String,
    /// Files older than this many days are deleted.
    pub retention_days: u32,
    /// The oldest files are deleted so that all of them together stay below this size.
    pub max_total_bytes: u64,
    /// Removes secrets from every line.
    pub redaction: Arc<RedactionPolicy>,
    /// Where to write besides stderr.
    pub mode: LogMode,
}

impl LogConfig {
    /// Creates a configuration for [`LogMode::Serve`] that keeps a week or 50 MiB of logs in
    /// files called `<app_id>.log.YYYY-MM-DD`.
    #[must_use]
    pub fn new(app_id: &str, default_filter: impl Into<String>) -> Self {
        Self {
            file_prefix: log_prefix(app_id),
            default_filter: default_filter.into(),
            retention_days: 7,
            max_total_bytes: 50 * 1024 * 1024,
            redaction: Arc::new(RedactionPolicy::for_current_user()),
            mode: LogMode::Serve,
        }
    }
}

/// Returns the folder for log files inside the data folder of an application.
#[must_use]
pub fn log_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("logs")
}

/// Returns the first part of the names of an application's log files.
#[must_use]
pub fn log_prefix(app_id: &str) -> String {
    format!("{app_id}.log")
}

/// Writes out the last lines when it is dropped, so keep it until the process ends.
#[derive(Debug, Default)]
#[must_use = "the log file ends when this is dropped"]
pub struct LogGuard {
    _file: Option<WorkerGuard>,
    filter: LogFilter,
}

impl LogGuard {
    /// Returns a handle that changes what is logged.
    #[must_use]
    pub fn filter(&self) -> LogFilter {
        self.filter.clone()
    }
}

/// Changes what is logged while the process runs.
#[derive(Debug, Clone, Default)]
pub struct LogFilter(Option<reload::Handle<EnvFilter, Registry>>);

/// The log level could not be changed.
#[derive(Debug, thiserror::Error)]
pub enum LogFilterError {
    /// The text is not a valid filter.
    #[error("invalid log filter: {0}")]
    Invalid(#[from] tracing_subscriber::filter::ParseError),
    /// Something else in this process handles the logs.
    #[error("logging was not set up by this application")]
    NotInstalled,
}

impl LogFilter {
    /// Changes what is logged until the process ends, for example to `debug` while someone
    /// reproduces a problem. Takes the same text as `RUST_LOG`.
    ///
    /// # Errors
    ///
    /// Returns a [`LogFilterError`] if the text is invalid or logging was never set up.
    pub fn set(&self, filter: &str) -> Result<(), LogFilterError> {
        let filter = EnvFilter::try_new(filter)?;
        self.0
            .as_ref()
            .and_then(|handle| handle.reload(filter).ok())
            .ok_or(LogFilterError::NotInstalled)
    }
}

/// Sets up logging for the whole process.
///
/// If the file cannot be opened, the log goes to stderr only. If something else already handles
/// the logs, such as an earlier call, this does nothing.
pub fn init_logging(data_dir: &Path, config: &LogConfig) -> LogGuard {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(&config.default_filter));
    let (filter, handle) = reload::Layer::new(filter);
    let (file, problem) = match open_file(data_dir, config) {
        Ok(file) => (file, None),
        Err(error) => (None, Some(error)),
    };
    let (file, guard) = file.unzip();
    let subscriber = subscriber(filter, io::stderr, file, &config.redaction);
    if subscriber.try_init().is_err() {
        return LogGuard::default();
    }
    log_panics();
    if let Some(error) = problem {
        tracing::warn!(%error, "cannot write a log file, logging to stderr only");
    }
    LogGuard {
        _file: guard,
        filter: LogFilter(Some(handle)),
    }
}

/// Writing happens on a thread of its own, so that a slow disk does not slow the application.
fn open_file(
    data_dir: &Path,
    config: &LogConfig,
) -> io::Result<Option<(NonBlocking, WorkerGuard)>> {
    match &config.mode {
        LogMode::Serve => {
            let file = DailyFile::open(
                log_dir(data_dir),
                config.file_prefix.clone(),
                config.retention_days,
                config.max_total_bytes,
            )?;
            Ok(Some(tracing_appender::non_blocking(file)))
        }
        LogMode::Cli {
            log_file: Some(path),
        } => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            Ok(Some(tracing_appender::non_blocking(file)))
        }
        LogMode::Cli { log_file: None } => Ok(None),
    }
}

fn subscriber<People>(
    filter: reload::Layer<EnvFilter, Registry>,
    people: People,
    file: Option<NonBlocking>,
    redaction: &Arc<RedactionPolicy>,
) -> impl Subscriber + Send + Sync + use<People>
where
    People: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    // Color codes would sit between names and values, where they hide secrets from redaction.
    let people = fmt::layer()
        .compact()
        .with_ansi(false)
        .with_writer(RedactingMakeWriter::new(
            ForPeople(people),
            Arc::clone(redaction),
        ));
    let file = file.map(|file| {
        fmt::layer()
            .json()
            .with_current_span(true)
            .with_span_list(true)
            .with_ansi(false)
            .with_writer(RedactingMakeWriter::new(file, Arc::clone(redaction)))
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(people)
        .with(file)
}

/// Sends panics through the log, where they are redacted and end up in the file.
fn log_panics() {
    std::panic::set_hook(Box::new(|panic| {
        let thread = std::thread::current();
        tracing::error!(
            target: "panic",
            thread = thread.name(),
            location = panic.location().map(ToString::to_string),
            "{}",
            panic.payload_as_str().unwrap_or("unknown reason"),
        );
    }));
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::lock;

    #[derive(Clone, Default)]
    struct Memory(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Memory {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Returns what people see while `work` runs.
    fn output_of(work: impl FnOnce(&LogFilter)) -> String {
        let memory = Memory::default();
        let people = memory.clone();
        let (filter, handle) = reload::Layer::new(EnvFilter::new("info"));
        let policy = Arc::new(RedactionPolicy::standard());
        let log_filter = LogFilter(Some(handle));
        tracing::subscriber::with_default(
            subscriber(filter, move || people.clone(), None, &policy),
            || work(&log_filter),
        );
        String::from_utf8(lock(&memory.0).clone()).expect("text")
    }

    #[test]
    fn an_event_cannot_look_like_several() {
        let output = output_of(|_| {
            tracing::info!("one\r\n2026-01-01T00:00:00Z ERROR two\u{1b}[1A");
            tracing::info!(password = "hunter2", "three");
        });
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 3, "{output}");
        assert!(lines[1].starts_with("    2026-01-01"), "{output}");
        assert!(lines[2].starts_with("20"), "{output}");
        assert!(!output.contains(['\u{1b}', '\r']), "{output:?}");
        assert!(!output.contains("hunter2"), "{output}");
    }

    #[test]
    fn secrets_in_fields_and_spans_never_reach_the_output() {
        let output = output_of(|log_filter| {
            let _span = tracing::info_span!("login", password = "hunter2").entered();
            tracing::info!(token = "hunter2", user = "acct-alpha", "signed in");
            tracing::debug!("hidden");
            log_filter.set("debug").expect("valid filter");
            tracing::debug!("visible");
        });
        assert!(output.contains("signed in"), "{output}");
        assert!(output.contains("acct-alpha"), "{output}");
        assert!(!output.contains("hunter2"), "{output}");
        assert!(!output.contains('\u{1b}'), "color codes: {output:?}");
        assert!(
            !output.contains("hidden") && output.contains("visible"),
            "{output}"
        );
    }

    #[test]
    fn filters_are_checked() {
        let (layer, handle) = reload::Layer::<_, Registry>::new(EnvFilter::new("info"));
        let filter = LogFilter(Some(handle));
        let error = filter.set("sample_app=loud").expect_err("no such level");
        assert!(matches!(error, LogFilterError::Invalid(_)), "{error}");
        drop(layer);
        for filter in [filter, LogFilter::default()] {
            let error = filter.set("debug").expect_err("nothing to change");
            assert!(matches!(error, LogFilterError::NotInstalled), "{error}");
        }
    }
}
