//! Events that wait for their upload.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use adjkit_core::data_dir::{create_private_dir, write_private_bytes_atomic};
use adjkit_core::redact::RedactionPolicy;

use super::{TelemetryEvent, TelemetrySchema};
use crate::lock;

/// How much may wait for an upload before the oldest events are dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpoolLimits {
    /// Most events.
    pub max_events: usize,
    /// Largest size of the file.
    pub max_bytes: usize,
}

impl Default for SpoolLimits {
    /// 5,000 events or 2 MiB.
    fn default() -> Self {
        Self {
            max_events: 5_000,
            max_bytes: 2 * 1024 * 1024,
        }
    }
}

/// Keeps events in a file until they are uploaded, so that they survive a restart.
///
/// When a limit is reached, the oldest events are dropped. Clones share the same events.
#[derive(Debug, Clone)]
pub struct TelemetrySpool {
    path: Arc<Path>,
    limits: SpoolLimits,
    waiting: Arc<Mutex<Waiting>>,
}

/// Mirrors the file, so that reading does not touch the disk.
#[derive(Debug, Default)]
struct Waiting {
    /// Id and JSON line of each event, oldest first.
    events: VecDeque<(String, String)>,
    bytes: usize,
}

impl TelemetrySpool {
    /// Opens the file, or starts empty if there is none.
    ///
    /// Skips damaged lines, and events that do not pass [`TelemetryEvent::check`]. An older
    /// version may have written them, with other rules about what is private.
    #[must_use]
    pub fn open(
        path: impl Into<PathBuf>,
        limits: SpoolLimits,
        schema: &TelemetrySchema,
        policy: &RedactionPolicy,
    ) -> Self {
        let path: PathBuf = path.into();
        let mut waiting = Waiting::default();
        let content = fs::read(&path).unwrap_or_default();
        for line in String::from_utf8_lossy(&content).lines() {
            if let Ok(event) = serde_json::from_str::<TelemetryEvent>(line)
                && let Ok(line) = event.check(schema, policy)
            {
                waiting.push(event.event_id, line);
            }
        }
        waiting.drop_oldest(limits);
        Self {
            path: path.into(),
            limits,
            waiting: Arc::new(Mutex::new(waiting)),
        }
    }

    /// Adds an event that passed [`TelemetryEvent::check`]. `line` is what the check returned.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written. The event is kept in memory even then.
    pub fn push(&self, event: &TelemetryEvent, line: String) -> io::Result<()> {
        let mut waiting = lock(&self.waiting);
        let mut appended = line.clone().into_bytes();
        appended.push(b'\n');
        waiting.push(event.event_id.clone(), line);
        if waiting.is_over(self.limits) {
            // Makes some room, so that a full file is not rewritten for every event.
            waiting.drop_oldest(SpoolLimits {
                max_events: self.limits.max_events / 10 * 9,
                max_bytes: self.limits.max_bytes / 10 * 9,
            });
            return self.rewrite(&waiting);
        }
        if let Some(dir) = self.path.parent() {
            create_private_dir(dir)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(&appended)
    }

    /// Returns up to `max` events, oldest first, without removing them.
    #[must_use]
    pub fn peek(&self, max: usize) -> Vec<TelemetryEvent> {
        lock(&self.waiting)
            .events
            .iter()
            .take(max)
            .filter_map(|(_, line)| serde_json::from_str(line).ok())
            .collect()
    }

    /// Removes events that were uploaded.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written.
    pub fn remove(&self, events: &[TelemetryEvent]) -> io::Result<()> {
        let mut waiting = lock(&self.waiting);
        waiting
            .events
            .retain(|(id, _)| !events.iter().any(|event| event.event_id == *id));
        waiting.bytes = waiting.events.iter().map(|(_, line)| line.len() + 1).sum();
        self.rewrite(&waiting)
    }

    /// Returns how many events wait.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.waiting).events.len()
    }

    /// Returns whether no event waits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops all events.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be deleted.
    pub fn clear(&self) -> io::Result<()> {
        let mut waiting = lock(&self.waiting);
        *waiting = Waiting::default();
        self.rewrite(&waiting)
    }

    fn rewrite(&self, waiting: &Waiting) -> io::Result<()> {
        if waiting.events.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let mut content = String::with_capacity(waiting.bytes);
        for (_, line) in &waiting.events {
            content.push_str(line);
            content.push('\n');
        }
        write_private_bytes_atomic(&self.path, content.as_bytes())
    }
}

impl Waiting {
    fn push(&mut self, id: String, line: String) {
        self.bytes += line.len() + 1;
        self.events.push_back((id, line));
    }

    fn is_over(&self, limits: SpoolLimits) -> bool {
        self.events.len() > limits.max_events || self.bytes > limits.max_bytes
    }

    fn drop_oldest(&mut self, limits: SpoolLimits) {
        while self.is_over(limits)
            && let Some((_, line)) = self.events.pop_front()
        {
            self.bytes -= line.len() + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use adjkit_core::redact::RedactionPolicy;
    use serde_json::json;

    use super::*;
    use crate::telemetry::event::tests::{event, schema};

    fn open(path: &Path, limits: SpoolLimits) -> TelemetrySpool {
        TelemetrySpool::open(path, limits, &schema(), &RedactionPolicy::standard())
    }

    fn push(spool: &TelemetrySpool, number: usize) -> TelemetryEvent {
        let event = event(json!({ "elapsed_ms": number }));
        let line = event
            .check(&schema(), &RedactionPolicy::standard())
            .expect("valid event");
        spool.push(&event, line).expect("push");
        event
    }

    fn numbers(spool: &TelemetrySpool) -> Vec<u64> {
        spool
            .peek(usize::MAX)
            .iter()
            .map(|event| event.payload["elapsed_ms"].as_u64().expect("number"))
            .collect()
    }

    #[test]
    fn events_survive_a_restart_until_they_are_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("telemetry").join("waiting.jsonl");
        let spool = open(&path, SpoolLimits::default());
        assert!(spool.is_empty() && !path.exists());
        let first = push(&spool, 1);
        push(&spool, 2);
        // A crash in the middle of a write leaves half a line.
        let mut file = OpenOptions::new().append(true).open(&path).expect("open");
        file.write_all(b"{\"schema_ver").expect("write");
        drop(file);

        let reopened = open(&path, SpoolLimits::default());
        assert_eq!(numbers(&reopened), [1, 2]);
        assert_eq!(reopened.peek(1), std::slice::from_ref(&first));
        assert_eq!(reopened.len(), 2, "looking does not remove");

        push(&reopened, 3);
        reopened.remove(&[first]).expect("remove");
        assert_eq!(numbers(&reopened), [2, 3]);
        let again = open(&path, SpoolLimits::default());
        assert_eq!(numbers(&again), [2, 3]);
        again.clear().expect("clear");
        again.clear().expect("nothing to clear is fine");
        assert!(again.is_empty() && !path.exists());
    }

    #[test]
    fn events_have_to_pass_the_rules_of_today() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("waiting.jsonl");
        let private = event(json!({ "note": "token=hunter2" }));
        let unknown = event(json!({ "user": "ada" }));
        let good = event(json!({ "elapsed_ms": 1 }));
        let lines = [private, unknown, good]
            .map(|event| serde_json::to_string(&event).expect("JSON") + "\n");
        fs::write(&path, lines.concat()).expect("write");
        assert_eq!(numbers(&open(&path, SpoolLimits::default())), [1]);
    }

    #[test]
    fn the_oldest_events_are_dropped_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("waiting.jsonl");
        let few = SpoolLimits {
            max_events: 10,
            ..SpoolLimits::default()
        };
        let spool = open(&path, few);
        for number in 0..25 {
            push(&spool, number);
        }
        let kept = numbers(&spool);
        assert!((9..=10).contains(&kept.len()), "{kept:?}");
        assert_eq!(kept.last(), Some(&24));
        assert_eq!(numbers(&open(&path, few)), kept);

        let small = SpoolLimits {
            max_bytes: 1_000,
            ..SpoolLimits::default()
        };
        let spool = open(&path, small);
        for number in 25..40 {
            push(&spool, number);
            let size = fs::metadata(&path).expect("file").len();
            assert!(size <= 1_000, "{size}");
        }
        assert_eq!(numbers(&spool).last(), Some(&39));
    }

    #[test]
    fn an_event_that_was_dropped_meanwhile_is_no_problem() {
        let dir = tempfile::tempdir().expect("tempdir");
        let limits = SpoolLimits {
            max_events: 10,
            ..SpoolLimits::default()
        };
        let spool = open(&dir.path().join("waiting.jsonl"), limits);
        for number in 0..5 {
            push(&spool, number);
        }
        let uploading = spool.peek(5);
        for number in 5..13 {
            push(&spool, number);
        }
        spool.remove(&uploading).expect("remove");
        let kept = numbers(&spool);
        assert!(kept.iter().all(|number| *number >= 5), "{kept:?}");
        assert_eq!(kept.last(), Some(&12));
    }
}
