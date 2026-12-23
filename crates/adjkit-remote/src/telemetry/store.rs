//! Keeps events on the disk, one file per day.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use adjkit_core::time::{utc_days_to_ymd, ymd_to_utc_days};
use adjkit_obs::TelemetryEvent;
use serde::{Deserialize, Serialize};

/// Events that are recognized when they arrive again. Applications repeat events right after an
/// interrupted upload, so a short memory is enough.
const RECENT_EVENTS: usize = 65_536;
/// Different names that are counted per day. The versions come from the sender, who could make
/// up any number of them.
const MAX_NAMES: usize = 50;
const OTHER_NAMES: &str = "other";

/// The events of one application. All methods block.
///
/// The files contain one event per line, exactly as they were checked. They are named by the day
/// on which the events arrived, so that nobody can write to other days.
#[derive(Debug)]
pub(super) struct EventStore {
    dir: PathBuf,
    max_total_bytes: u64,
    keep_days: u32,
    days: BTreeMap<i64, Day>,
    /// The day that is being written, with all of its runs.
    today: i64,
    runs_today: HashSet<u128>,
    recent: RecentEvents,
}

/// What is known about the events of one day.
#[derive(Debug, Clone, Default)]
struct Day {
    file_bytes: u64,
    stats: DayStats,
}

/// Numbers about one day.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct DayStats {
    events: u64,
    /// Starts of the application that sent something.
    runs: u64,
    by_kind: BTreeMap<String, u64>,
    by_app_version: BTreeMap<String, u64>,
    by_plugin: BTreeMap<String, u64>,
}

/// Numbers about all days.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Stats {
    events: u64,
    file_bytes: u64,
    days: BTreeMap<String, DayStats>,
}

/// What happened to a batch of events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Stored {
    pub(super) new: usize,
    pub(super) duplicates: usize,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum StoreError {
    #[error("there is no space for more events")]
    Full,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The part of a stored event that matters for the numbers.
#[derive(Debug, Deserialize)]
struct Counted {
    event_id: String,
    run_id: String,
    app_version: String,
    #[serde(default)]
    plugin_id: Option<String>,
    event_kind: String,
}

impl EventStore {
    /// Reads all events and deletes the ones that are too old.
    pub(super) fn open(
        dir: PathBuf,
        max_total_bytes: u64,
        keep_days: u32,
        today: i64,
    ) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let mut days = Vec::new();
        for entry in fs::read_dir(&dir)? {
            days.extend(day_of(&entry?.path()));
        }
        days.sort_unstable();
        let mut store = Self {
            dir,
            max_total_bytes,
            keep_days,
            days: BTreeMap::new(),
            today: i64::MIN,
            runs_today: HashSet::new(),
            recent: RecentEvents::default(),
        };
        for day in days {
            store.days.insert(day, Day::default());
        }
        store.start_day(today)?;
        store.load()?;
        Ok(store)
    }

    fn load(&mut self) -> io::Result<()> {
        let days: Vec<i64> = self.days.keys().copied().collect();
        for day in days {
            let mut runs = HashSet::new();
            let mut damaged = 0;
            let path = self.path(day);
            let mut reader = BufReader::new(File::open(&path)?);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line)? > 0 {
                match serde_json::from_slice::<Counted>(&line) {
                    Ok(event) => self.count(day, &event, &mut runs),
                    Err(_) => damaged += 1,
                }
                line.clear();
            }
            if damaged > 0 {
                tracing::warn!(damaged, path = %path.display(), "skipped damaged events");
            }
            self.note_size(day)?;
            if day == self.today {
                self.runs_today = runs;
            }
        }
        Ok(())
    }

    /// Stores checked events with their lines. Events that are already there only get counted as
    /// duplicates.
    pub(super) fn add(
        &mut self,
        events: &[(TelemetryEvent, String)],
        today: i64,
    ) -> Result<Stored, StoreError> {
        self.start_day(today)?;
        let today = self.today;
        let mut lines = Vec::new();
        let mut ids = HashSet::new();
        let mut new = Vec::new();
        for (event, line) in events {
            let id = parse_id(&event.event_id);
            if self.recent.contains(id) || !ids.insert(id) {
                continue;
            }
            lines.extend_from_slice(line.as_bytes());
            lines.push(b'\n');
            new.push(event);
        }
        let stored = Stored {
            new: new.len(),
            duplicates: events.len() - new.len(),
        };
        if new.is_empty() {
            return Ok(stored);
        }
        let new_bytes = lines.len() as u64;
        if self.file_bytes() + new_bytes > self.max_total_bytes {
            self.forget_deleted_files();
            if self.file_bytes() + new_bytes > self.max_total_bytes {
                return Err(StoreError::Full);
            }
        }

        let written = append(&self.path(today), &lines);
        // Even a failed attempt may have written something.
        self.note_size(today)?;
        written?;
        let mut runs = std::mem::take(&mut self.runs_today);
        for event in new {
            let event = Counted {
                event_id: event.event_id.clone(),
                run_id: event.run_id.clone(),
                app_version: event.app_version.clone(),
                plugin_id: event.plugin_id.as_ref().map(ToString::to_string),
                event_kind: event.event_kind.clone(),
            };
            self.count(today, &event, &mut runs);
        }
        self.runs_today = runs;
        Ok(stored)
    }

    pub(super) fn stats(&mut self, today: i64) -> io::Result<Stats> {
        self.start_day(today)?;
        let days = self.days.iter();
        Ok(Stats {
            events: self.days.values().map(|day| day.stats.events).sum(),
            file_bytes: self.file_bytes(),
            days: days
                .map(|(day, content)| (format_day(*day), content.stats.clone()))
                .collect(),
        })
    }

    /// Deletes days that are too old when a new day begins. A clock that is set back changes
    /// nothing.
    fn start_day(&mut self, today: i64) -> io::Result<()> {
        if today <= self.today {
            return Ok(());
        }
        let first = today - i64::from(self.keep_days);
        let kept = self.days.split_off(&first);
        for day in std::mem::replace(&mut self.days, kept).into_keys() {
            fs::remove_file(self.path(day))?;
            tracing::info!(day = format_day(day), "deleted old events");
        }
        self.today = today;
        self.runs_today.clear();
        Ok(())
    }

    /// Notices that somebody made space by hand.
    fn forget_deleted_files(&mut self) {
        let days = std::mem::take(&mut self.days).into_iter();
        self.days = days.filter(|(day, _)| self.path(*day).exists()).collect();
        if !self.days.contains_key(&self.today) {
            self.runs_today.clear();
        }
    }

    /// Counts an event that is in the file of `day`.
    fn count(&mut self, day: i64, event: &Counted, runs: &mut HashSet<u128>) {
        if !self.recent.insert(parse_id(&event.event_id)) {
            // The sender repeats events after an attempt that stored only some of them.
            return;
        }
        let stats = &mut self.days.entry(day).or_default().stats;
        stats.events += 1;
        stats.runs += u64::from(runs.insert(parse_id(&event.run_id)));
        count_name(&mut stats.by_kind, &event.event_kind);
        count_name(&mut stats.by_app_version, &event.app_version);
        if let Some(plugin_id) = &event.plugin_id {
            count_name(&mut stats.by_plugin, plugin_id);
        }
    }

    fn note_size(&mut self, day: i64) -> io::Result<()> {
        let file_bytes = match fs::metadata(self.path(day)) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        self.days.entry(day).or_default().file_bytes = file_bytes;
        Ok(())
    }

    fn file_bytes(&self) -> u64 {
        self.days.values().map(|day| day.file_bytes).sum()
    }

    fn path(&self, day: i64) -> PathBuf {
        self.dir.join(format!("events-{}.jsonl", format_day(day)))
    }
}

/// Adds complete lines to a file.
fn append(path: &Path, lines: &[u8]) -> io::Result<()> {
    let mut options = File::options();
    let mut file = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    if file.seek(SeekFrom::End(0))? > 0 {
        // The last attempt may have stopped in the middle of a line, which must not damage the
        // next one as well.
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            file.write_all(b"\n")?;
        }
    }
    file.write_all(lines)
}

fn count_name(counts: &mut BTreeMap<String, u64>, name: &str) {
    let is_known = counts.contains_key(name) || counts.len() < MAX_NAMES;
    let name = if is_known { name } else { OTHER_NAMES };
    *counts.entry(name.to_owned()).or_default() += 1;
}

fn day_of(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    parse_day(name.strip_prefix("events-")?.strip_suffix(".jsonl")?)
}

/// Reads a day such as `2026-01-31` as days since the Unix epoch.
pub(super) fn parse_day(text: &str) -> Option<i64> {
    let mut parts = text.split('-');
    let day = ymd_to_utc_days(
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    )?;
    (format_day(day) == text).then_some(day)
}

fn format_day(day: i64) -> String {
    let (year, month, day) = utc_days_to_ymd(day);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Ids are 32 hexadecimal digits, which was checked before. As numbers, they need less space.
fn parse_id(id: &str) -> u128 {
    u128::from_str_radix(id, 16).unwrap_or_default()
}

/// Remembers the last [`RECENT_EVENTS`] ids.
#[derive(Debug, Default)]
struct RecentEvents {
    ids: HashSet<u128>,
    order: VecDeque<u128>,
}

impl RecentEvents {
    fn contains(&self, id: u128) -> bool {
        self.ids.contains(&id)
    }

    /// Returns whether the id is new.
    fn insert(&mut self, id: u128) -> bool {
        if !self.ids.insert(id) {
            return false;
        }
        if self.order.len() == RECENT_EVENTS
            && let Some(oldest) = self.order.pop_front()
        {
            self.ids.remove(&oldest);
        }
        self.order.push_back(id);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use adjkit_core::random_id;
    use serde_json::Map;

    use super::*;

    const TODAY: i64 = 20_000;
    const NO_LIMIT: u64 = u64::MAX;

    fn event(run_id: &str, app_version: &str) -> (TelemetryEvent, String) {
        let event = TelemetryEvent {
            schema_version: 1,
            event_id: random_id(),
            run_id: run_id.to_owned(),
            observed_day: format_day(TODAY),
            app_id: "sample-app".to_owned(),
            app_version: app_version.to_owned(),
            plugin_id: Some("example-plugin".parse().expect("valid id")),
            event_kind: "started".to_owned(),
            payload: Map::new(),
        };
        let line = serde_json::to_string(&event).expect("json");
        (event, line)
    }

    fn open(dir: &Path, today: i64) -> EventStore {
        EventStore::open(dir.to_path_buf(), NO_LIMIT, 10, today).expect("open")
    }

    /// Adds events that must all be new.
    fn add(store: &mut EventStore, events: &[(TelemetryEvent, String)], today: i64) {
        let stored = store.add(events, today).expect("add");
        assert_eq!((stored.new, stored.duplicates), (events.len(), 0));
    }

    fn files(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).expect("read").flatten();
        let names = entries.map(|entry| entry.file_name().to_string_lossy().into_owned());
        let mut names: Vec<String> = names.collect();
        names.sort();
        names
    }

    #[test]
    fn a_restart_changes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = open(dir.path(), TODAY);
        let (first_run, second_run) = (random_id(), random_id());
        let events = [event(&first_run, "1.0.0"), event(&first_run, "1.0.0")];
        add(&mut store, &events, TODAY);
        add(&mut store, &[event(&second_run, "1.1.0")], TODAY);
        // This run is still going on the next day.
        add(&mut store, &[event(&second_run, "1.1.0")], TODAY + 1);
        assert_eq!(
            files(dir.path()),
            ["events-2024-10-04.jsonl", "events-2024-10-05.jsonl"]
        );

        let stats = store.stats(TODAY + 1).expect("stats");
        assert_eq!(stats.events, 4);
        let first_day = &stats.days["2024-10-04"];
        assert_eq!((first_day.events, first_day.runs), (3, 2));
        assert_eq!(first_day.by_kind["started"], 3);
        assert_eq!(first_day.by_plugin["example-plugin"], 3);
        let versions = [("1.0.0".to_owned(), 2), ("1.1.0".to_owned(), 1)];
        assert_eq!(first_day.by_app_version, versions.into());
        assert_eq!(stats.days["2024-10-05"].runs, 1);

        let mut store = open(dir.path(), TODAY + 1);
        assert_eq!(store.stats(TODAY + 1).expect("stats"), stats);
        add(&mut store, &[event(&second_run, "1.1.0")], TODAY + 1);
        let stats = store.stats(TODAY + 1).expect("stats");
        assert_eq!(stats.days["2024-10-05"].runs, 1, "still the same run");
    }

    #[test]
    fn repeated_events_are_stored_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store = open(dir.path(), TODAY);
        let run = random_id();
        let (first, second) = (event(&run, "1.0.0"), event(&run, "1.0.0"));
        add(&mut store, std::slice::from_ref(&first), TODAY);
        let batch = [first.clone(), second.clone(), second.clone()];
        let expected = Stored {
            new: 1,
            duplicates: 2,
        };
        assert_eq!(store.add(&batch, TODAY).expect("add"), expected);

        let mut store = open(dir.path(), TODAY + 1);
        let expected = Stored {
            new: 0,
            duplicates: 3,
        };
        assert_eq!(store.add(&batch, TODAY + 1).expect("add"), expected);
        assert_eq!(files(dir.path()).len(), 1);
        let path = store.path(TODAY);
        let lines = fs::read_to_string(path).expect("read");
        assert_eq!(lines, format!("{}\n{}\n", first.1, second.1));
    }

    #[test]
    fn the_memory_for_repeated_events_is_limited() {
        let mut recent = RecentEvents::default();
        let count = RECENT_EVENTS as u128;
        for id in (0..=count).chain([count]) {
            recent.insert(id);
        }
        assert!(!recent.contains(0));
        assert!(recent.contains(1) && recent.contains(count));
        assert_eq!(
            (recent.ids.len(), recent.order.len()),
            (RECENT_EVENTS, RECENT_EVENTS)
        );
    }

    #[test]
    fn the_space_is_limited() {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = random_id();
        let events = [event(&run, "1.0.0"), event(&run, "1.0.0")];
        let size = events[0].1.len() as u64 + 1;
        let mut store = EventStore::open(dir.path().to_path_buf(), size, 10, TODAY).expect("open");
        assert!(matches!(store.add(&events, TODAY), Err(StoreError::Full)));
        add(&mut store, &events[..1], TODAY);
        // Other days count as well.
        assert!(matches!(
            store.add(&events[1..], TODAY + 1),
            Err(StoreError::Full)
        ));
        let repeated = store.add(&events[..1], TODAY + 1).expect("needs no space");
        assert_eq!(repeated.duplicates, 1);
        let stats = store.stats(TODAY + 1).expect("stats");
        assert_eq!((stats.events, stats.file_bytes), (1, size));
        // There is space again once the first day is too old.
        add(&mut store, &events[1..], TODAY + 11);
        // Or once somebody deletes a file.
        let more = [event(&run, "1.0.0")];
        let refused = store.add(&more, TODAY + 11);
        assert!(matches!(refused, Err(StoreError::Full)));
        fs::remove_file(store.path(TODAY + 11)).expect("delete");
        add(&mut store, &more, TODAY + 11);
        let stats = store.stats(TODAY + 11).expect("stats");
        assert_eq!((stats.events, stats.days.len()), (1, 1));
        let day = stats.days.values().next().expect("today");
        assert_eq!(day.runs, 1);
    }

    #[test]
    fn old_events_are_deleted() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["notes.txt", "events-2024-13-01.jsonl", "events-old.jsonl"] {
            fs::write(dir.path().join(name), "keep").expect("write");
        }
        let run = random_id();
        let mut store = open(dir.path(), TODAY);
        for day in [TODAY, TODAY + 1, TODAY + 10] {
            add(&mut store, &[event(&run, "1.0.0")], day);
        }
        assert_eq!(files(dir.path()).len(), 6);
        assert_eq!(store.stats(TODAY + 11).expect("stats").days.len(), 2);
        assert_eq!(files(dir.path()).len(), 5);
        // Setting the clock back does not bring the day back, and does not delete anything.
        add(&mut store, &[event(&run, "1.0.0")], TODAY);
        assert_eq!(store.stats(TODAY).expect("stats").days.len(), 3);

        assert_eq!(open(dir.path(), TODAY + 21).days.len(), 1);
        assert_eq!(files(dir.path()).len(), 4);
    }

    #[test]
    fn an_interrupted_attempt_can_be_repeated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = random_id();
        let events = [event(&run, "1.0.0"), event(&run, "1.0.0")];
        let mut store = open(dir.path(), TODAY);
        let path = store.path(TODAY);
        // The disk was full after one and a half events.
        let part = format!("{}\n{}", events[0].1, &events[1].1[..50]);
        fs::write(&path, part).expect("write");
        let restarted = open(dir.path(), TODAY).stats(TODAY);
        assert_eq!(restarted.expect("stats").events, 1);

        add(&mut store, &events, TODAY);
        let stats = store.stats(TODAY).expect("stats");
        let file_bytes = fs::metadata(&path).expect("size").len();
        assert_eq!((stats.events, stats.file_bytes), (2, file_bytes));
        let restarted = open(dir.path(), TODAY).stats(TODAY);
        assert_eq!(restarted.expect("stats"), stats);
    }

    #[test]
    fn made_up_names_do_not_fill_the_memory() {
        let mut counts = BTreeMap::new();
        let mut name = String::new();
        for id in 0..1_000 {
            name.clear();
            write!(name, "1.0.{id}").expect("write");
            count_name(&mut counts, &name);
        }
        count_name(&mut counts, "1.0.0");
        assert_eq!(counts.len(), MAX_NAMES + 1);
        assert_eq!(counts["1.0.0"], 2);
        assert_eq!(counts[OTHER_NAMES], 1_000 - MAX_NAMES as u64);
    }
}
