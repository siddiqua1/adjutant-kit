//! A short history of what the application did, for people who look at its user interface.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex};

use adjkit_core::redact::RedactionPolicy;
use adjkit_core::time::now_epoch_millis;
use serde::{Deserialize, Serialize};

use crate::lock;

/// Longer texts are cut. A feed is sent to every open page, and errors can quote whole responses.
const MAX_DETAIL_CHARS: usize = 1000;

/// How important an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityLevel {
    /// Something happened.
    Info,
    /// Something worked.
    Ok,
    /// Something works, but not as well as it should.
    Warn,
    /// Something failed.
    Error,
}

impl ActivityLevel {
    /// Returns the name that is also used in JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// Something that happened, before it is part of a feed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "it only shows up once it is recorded"]
pub struct Activity {
    level: ActivityLevel,
    kind: String,
    subject: String,
    status: String,
    detail: String,
}

impl Activity {
    /// Describes something with a level.
    ///
    /// `kind` names the part of the application, such as `downloads`, and `subject` the thing it
    /// worked on. `detail` is a sentence for people.
    pub fn new(
        level: ActivityLevel,
        kind: impl Into<String>,
        subject: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            level,
            kind: kind.into(),
            subject: subject.into(),
            status: level.as_str().to_owned(),
            detail: detail.into(),
        }
    }

    /// Describes something that happened. See [`Self::new`].
    pub fn info(
        kind: impl Into<String>,
        subject: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(ActivityLevel::Info, kind, subject, detail)
    }

    /// Describes something that worked. See [`Self::new`].
    pub fn ok(
        kind: impl Into<String>,
        subject: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(ActivityLevel::Ok, kind, subject, detail)
    }

    /// Describes something that needs attention. See [`Self::new`].
    pub fn warn(
        kind: impl Into<String>,
        subject: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(ActivityLevel::Warn, kind, subject, detail)
    }

    /// Describes something that failed. See [`Self::new`].
    pub fn error(
        kind: impl Into<String>,
        subject: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(ActivityLevel::Error, kind, subject, detail)
    }

    /// Sets a word that programs can check, such as `waiting`. It is the name of the level
    /// otherwise.
    pub fn with_status(mut self, status: impl Into<String>) -> Self {
        self.status = status.into();
        self
    }
}

/// One entry of an [`ActivityFeed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEntry {
    /// Counts up from 1, without gaps.
    pub cursor: u64,
    /// Milliseconds since the Unix epoch.
    pub timestamp_ms: u64,
    /// How important this is.
    pub level: ActivityLevel,
    /// Part of the application, such as `downloads`.
    pub kind: String,
    /// What it is about.
    pub subject: String,
    /// A word that programs can check.
    pub status: String,
    /// A sentence for people.
    pub detail: String,
}

type Listener = Box<dyn Fn(&ActivityFeed) + Send + Sync>;

struct Shared {
    capacity: usize,
    policy: Arc<RedactionPolicy>,
    history: Mutex<History>,
    /// Held while an entry is recorded, so that a listener sees the entries in order.
    listener: Mutex<Option<Listener>>,
}

#[derive(Default)]
struct History {
    last_cursor: u64,
    entries: VecDeque<ActivityEntry>,
}

/// Keeps the newest entries in memory. Clones share the same feed.
///
/// Entries are redacted, because they end up in the user interface, in the log, and in
/// diagnostics.
#[derive(Clone)]
pub struct ActivityFeed {
    shared: Arc<Shared>,
}

impl ActivityFeed {
    /// Creates a feed that remembers up to `capacity` entries.
    #[must_use]
    pub fn new(capacity: usize, policy: Arc<RedactionPolicy>) -> Self {
        Self {
            shared: Arc::new(Shared {
                capacity,
                policy,
                history: Mutex::default(),
                listener: Mutex::default(),
            }),
        }
    }

    /// Adds an entry and writes it to the log with the target `activity`.
    pub fn record(&self, activity: Activity) {
        let shared = &*self.shared;
        let listener = lock(&shared.listener);
        let entry = {
            let mut history = lock(&shared.history);
            history.last_cursor += 1;
            let entry = ActivityEntry {
                cursor: history.last_cursor,
                timestamp_ms: now_epoch_millis(),
                level: activity.level,
                kind: activity.kind,
                subject: self.clean(&activity.subject),
                status: activity.status,
                detail: self.clean(&activity.detail),
            };
            history.entries.push_back(entry.clone());
            while history.entries.len() > shared.capacity {
                history.entries.pop_front();
            }
            entry
        };
        log(&entry);
        if let Some(listener) = &*listener {
            listener(self);
        }
    }

    /// Returns the entries, oldest first.
    #[must_use]
    pub fn recent(&self) -> Vec<ActivityEntry> {
        lock(&self.shared.history).entries.iter().cloned().collect()
    }

    /// Calls `listener` after every new entry, in place of an earlier listener.
    ///
    /// The listener gets this feed and should not keep a clone of it, which would keep the feed in
    /// memory forever. It must be quick and must not record anything itself, because the next
    /// entry waits for it.
    pub fn set_listener(&self, listener: impl Fn(&Self) + Send + Sync + 'static) {
        *lock(&self.shared.listener) = Some(Box::new(listener));
    }

    fn clean(&self, text: &str) -> String {
        let mut text = self.shared.policy.redact_text(text);
        // Only cut the text after redaction. Half a secret would not be recognized.
        if let Some((end, _)) = text.char_indices().nth(MAX_DETAIL_CHARS) {
            text.truncate(end);
            text.push('…');
        }
        text
    }
}

impl fmt::Debug for ActivityFeed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ActivityFeed")
            .field("capacity", &self.shared.capacity)
            .finish_non_exhaustive()
    }
}

fn log(entry: &ActivityEntry) {
    let ActivityEntry {
        kind,
        subject,
        status,
        detail,
        ..
    } = entry;
    match entry.level {
        ActivityLevel::Info | ActivityLevel::Ok => {
            tracing::info!(target: "activity", kind, subject, status, "{detail}");
        }
        ActivityLevel::Warn => {
            tracing::warn!(target: "activity", kind, subject, status, "{detail}");
        }
        ActivityLevel::Error => {
            tracing::error!(target: "activity", kind, subject, status, "{detail}");
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn feed(capacity: usize) -> ActivityFeed {
        ActivityFeed::new(capacity, Arc::new(RedactionPolicy::standard()))
    }

    #[test]
    fn a_feed_keeps_the_newest_entries_in_order() {
        let feed = feed(3);
        for number in 1..=5 {
            feed.clone()
                .record(Activity::info("test", "a", format!("entry {number}")));
        }
        let recent = feed.recent();
        let summary: Vec<(u64, &str)> = recent
            .iter()
            .map(|entry| (entry.cursor, entry.detail.as_str()))
            .collect();
        assert_eq!(summary, [(3, "entry 3"), (4, "entry 4"), (5, "entry 5")]);
    }

    #[test]
    fn entries_are_private_and_short() {
        let feed = feed(1);
        let detail = format!("token=hunter2 {}", "é".repeat(5000));
        feed.record(Activity::error("test", "https://a:hunter2@b.test/", detail));
        let entry = &feed.recent()[0];
        assert!(!format!("{entry:?}").contains("hunter2"), "{entry:?}");
        assert_eq!(entry.detail.chars().count(), MAX_DETAIL_CHARS + 1);
        assert!(entry.detail.ends_with("é…"));
    }

    #[test]
    fn json_has_a_level_and_a_status() {
        let feed = feed(2);
        feed.record(Activity::ok("downloads", "data", "Done"));
        feed.record(Activity::warn("downloads", "data", "Later").with_status("waiting"));
        let mut recent = serde_json::to_value(feed.recent()).expect("serialize");
        for entry in recent.as_array_mut().expect("list") {
            entry
                .as_object_mut()
                .expect("object")
                .remove("timestamp_ms");
        }
        assert_eq!(
            recent,
            json!([
                {"cursor": 1, "level": "ok", "kind": "downloads", "subject": "data",
                 "status": "ok", "detail": "Done"},
                {"cursor": 2, "level": "warn", "kind": "downloads", "subject": "data",
                 "status": "waiting", "detail": "Later"},
            ])
        );
    }

    #[test]
    fn a_listener_sees_entries_of_all_threads_in_order() {
        let feed = feed(2);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let cursors = Arc::clone(&seen);
        feed.set_listener(move |feed| {
            let entries = feed.recent();
            lock(&cursors).push(entries.last().expect("the new entry").cursor);
        });
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..50 {
                        feed.record(Activity::info("test", "a", "b"));
                    }
                });
            }
        });
        assert_eq!(*lock(&seen), (1..=200).collect::<Vec<u64>>());
    }
}
