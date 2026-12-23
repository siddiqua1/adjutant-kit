//! Daily log files with a size limit.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use adjkit_core::data_dir::{create_private_dir, rename_with_retry};
use adjkit_core::time::{format_rfc3339, parse_rfc3339_epoch_secs, today_utc_days};

const SECS_PER_DAY: i64 = 86_400;
/// One file may use this part of the total size, so that old files can make room for new ones.
const FILES_PER_TOTAL: u64 = 5;

/// Writes to `<prefix>.YYYY-MM-DD` and starts a new file every day.
///
/// A file that gets too large is set aside as `<prefix>.YYYY-MM-DD.1`, then `.2`, and so on.
/// Old files are deleted whenever a new one starts, so the logs stay within their limits even if
/// the application runs for months or something logs without end.
#[derive(Debug)]
pub(super) struct DailyFile {
    pub(super) dir: PathBuf,
    pub(super) prefix: String,
    pub(super) retention_days: u32,
    pub(super) max_total_bytes: u64,
    current: Option<Current>,
}

#[derive(Debug)]
struct Current {
    file: File,
    day: i64,
    bytes: u64,
}

impl DailyFile {
    /// Opens the file for today, so that a folder without write access is noticed at once.
    pub(super) fn open(
        dir: PathBuf,
        prefix: String,
        retention_days: u32,
        max_total_bytes: u64,
    ) -> io::Result<Self> {
        create_private_dir(&dir)?;
        let mut daily = Self {
            dir,
            prefix,
            retention_days,
            max_total_bytes,
            current: None,
        };
        daily.file_for(today_utc_days())?;
        Ok(daily)
    }

    fn max_file_bytes(&self) -> u64 {
        self.max_total_bytes / FILES_PER_TOTAL
    }

    /// Returns the file to write to, after starting a new one if it is time for that.
    fn file_for(&mut self, day: i64) -> io::Result<&mut Current> {
        let current = match self.current.take() {
            Some(current) if current.day != day => self.start_file(day)?,
            Some(current) if current.bytes >= self.max_file_bytes() => {
                // Windows does not rename a file that is open.
                drop(current);
                let is_free = self.set_aside(day).is_ok();
                let mut next = self.start_file(day)?;
                if !is_free {
                    // Another program holds the full file, so it is used a while longer.
                    next.bytes = 0;
                }
                next
            }
            Some(current) => current,
            None => self.start_file(day)?,
        };
        Ok(self.current.insert(current))
    }

    fn start_file(&self, day: i64) -> io::Result<Current> {
        self.sweep(day);
        let path = self.dir.join(format!("{}.{}", self.prefix, day_name(day)));
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let bytes = file.metadata()?.len();
        Ok(Current { file, day, bytes })
    }

    fn set_aside(&self, day: i64) -> io::Result<()> {
        let last = log_files(&self.dir, &self.prefix)
            .into_iter()
            .filter(|log| log.day == day)
            .filter_map(|log| log.number)
            .max();
        let name = format!("{}.{}", self.prefix, day_name(day));
        let number = last.unwrap_or(0) + 1;
        rename_with_retry(
            &self.dir.join(&name),
            &self.dir.join(format!("{name}.{number}")),
        )
    }

    /// Deletes files that are too old, then the oldest ones until the rest leaves enough room.
    fn sweep(&self, today: i64) {
        let limit = self.max_total_bytes - self.max_file_bytes();
        let mut logs = log_files(&self.dir, &self.prefix);
        let mut total: u64 = logs.iter().map(|log| log.bytes).sum();
        logs.retain(|log| log.day != today || log.number.is_some());
        for log in logs {
            let is_old = today - log.day > i64::from(self.retention_days);
            if (is_old || total > limit) && fs::remove_file(&log.path).is_ok() {
                total -= log.bytes;
            }
        }
    }
}

impl Write for DailyFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let current = self.file_for(today_utc_days())?;
        current.file.write_all(bytes)?;
        current.bytes += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.current
            .as_mut()
            .map_or(Ok(()), |current| current.file.flush())
    }
}

/// A file that belongs to the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogFile {
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) bytes: u64,
    /// Days since the Unix epoch.
    day: i64,
    /// Set if the file was full before the day was over.
    number: Option<u32>,
}

impl LogFile {
    /// Says whether everything in this file is older than a time in seconds since the epoch.
    pub(crate) const fn ends_before(&self, time: i64) -> bool {
        (self.day + 1) * SECS_PER_DAY <= time
    }
}

/// Lists the files that a log with this prefix created, oldest first.
pub(crate) fn log_files(dir: &Path, prefix: &str) -> Vec<LogFile> {
    let mut logs: Vec<LogFile> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let (day, number) = parse_name(&name, prefix)?;
            let metadata = entry.metadata().ok().filter(fs::Metadata::is_file)?;
            Some(LogFile {
                path: entry.path(),
                name,
                bytes: metadata.len(),
                day,
                number,
            })
        })
        .collect();
    logs.sort_by_key(|log| (log.day, log.number.unwrap_or(u32::MAX)));
    logs
}

/// Reads the day and number from `<prefix>.YYYY-MM-DD` and `<prefix>.YYYY-MM-DD.<number>`.
fn parse_name(name: &str, prefix: &str) -> Option<(i64, Option<u32>)> {
    let rest = name.strip_prefix(prefix)?.strip_prefix('.')?;
    let (day, number) = match rest.split_once('.') {
        Some((day, number)) => (day, Some(number.parse().ok()?)),
        None => (rest, None),
    };
    if day.len() != "YYYY-MM-DD".len() {
        return None;
    }
    let seconds = parse_rfc3339_epoch_secs(&format!("{day}T00:00:00Z"))?;
    Some((seconds.div_euclid(SECS_PER_DAY), number))
}

fn day_name(day: i64) -> String {
    let seconds = u64::try_from(day * SECS_PER_DAY).unwrap_or(0);
    let mut name = format_rfc3339(seconds);
    name.truncate("YYYY-MM-DD".len());
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: i64 = 20_000;

    fn daily(dir: &Path, max_total_bytes: u64) -> DailyFile {
        DailyFile {
            dir: dir.to_owned(),
            prefix: "sample.log".to_owned(),
            retention_days: 7,
            max_total_bytes,
            current: None,
        }
    }

    fn write_on(daily: &mut DailyFile, day: i64, text: &str) {
        let current = daily.file_for(day).expect("file");
        current.file.write_all(text.as_bytes()).expect("write");
        current.bytes += text.len() as u64;
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("text")
            })
            .collect();
        names.sort();
        names
    }

    fn name(day: i64) -> String {
        format!("sample.log.{}", day_name(day))
    }

    #[test]
    fn names_are_recognized_exactly() {
        assert_eq!(day_name(TODAY), "2024-10-04");
        for (file, expected) in [
            ("sample.log.2024-10-04", Some((TODAY, None))),
            ("sample.log.2024-10-04.12", Some((TODAY, Some(12)))),
            ("sample.log.2024-10-04.txt", None),
            ("sample.log.2024-02-30", None),
            ("sample.log.old", None),
            ("sample.log", None),
            ("other.log.2024-10-04", None),
        ] {
            assert_eq!(parse_name(file, "sample.log"), expected, "{file}");
        }
    }

    #[test]
    fn every_day_gets_a_file_and_old_ones_disappear_while_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        for other in ["sample.log.old", "notes.txt"] {
            fs::write(dir.path().join(other), "keep").expect("write");
        }
        let mut log = daily(dir.path(), 1_000_000);
        for day in 0..10 {
            write_on(&mut log, TODAY + day, "first\n");
            write_on(&mut log, TODAY + day, "second\n");
        }
        // Today and the seven days before.
        let mut expected: Vec<String> = (2..10).map(|day| name(TODAY + day)).collect();
        expected.extend(["notes.txt".to_owned(), "sample.log.old".to_owned()]);
        expected.sort();
        assert_eq!(names(dir.path()), expected);
        let content = fs::read_to_string(dir.path().join(name(TODAY + 9))).expect("read");
        assert_eq!(content, "first\nsecond\n");
    }

    #[test]
    fn endless_logging_stays_within_the_limit_and_keeps_the_newest_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(name(TODAY - 1)), "x".repeat(400)).expect("write");
        let mut log = daily(dir.path(), 1_000);
        for number in 0..500 {
            write_on(&mut log, TODAY, &format!("line {number:04}\n"));
            let total: u64 = log_files(dir.path(), "sample.log")
                .iter()
                .map(|log| log.bytes)
                .sum();
            assert!(total <= 1_010, "{total} bytes after line {number}");
        }
        let logs = log_files(dir.path(), "sample.log");
        let text: String = logs
            .iter()
            .map(|log| fs::read_to_string(&log.path).expect("read"))
            .collect();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() >= 60, "{} lines are left", lines.len());
        assert_eq!(lines.last(), Some(&"line 0499"));
        assert!(
            lines.is_sorted(),
            "files are listed in the order of writing"
        );
    }

    #[test]
    fn a_restart_continues_the_file_of_the_day() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_on(&mut daily(dir.path(), 1_000), TODAY, &"a".repeat(150));
        let mut log = daily(dir.path(), 1_000);
        write_on(&mut log, TODAY, &"b".repeat(100));
        assert_eq!(names(dir.path()), [name(TODAY)]);
        // The size from before the restart counts, so the file is full now.
        write_on(&mut log, TODAY, "c");
        assert_eq!(
            names(dir.path()),
            [name(TODAY), format!("{}.1", name(TODAY))]
        );
    }
}
