//! Keeps open pages up to date.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adjkit_core::PluginId;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse as _, Response};
use futures_util::{Stream, StreamExt as _, stream};
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::lock;

/// Changes in quick succession are sent together.
const PAUSE: Duration = Duration::from_millis(50);
/// Browsers come back after this time when the application restarts.
const RECONNECT: Duration = Duration::from_secs(1);

/// The newest value of every topic, such as `jobs`. Clones share the same values.
///
/// A page that connects gets all of them, and after that whatever changes. If changes come faster
/// than a page can read them, it only gets the newest value. So a page can always show a value as
/// it is, and a slow one neither fills the memory nor misses how something ended.
#[derive(Clone)]
pub struct LiveState {
    shared: Arc<Shared>,
    prefix: String,
}

struct Shared {
    topics: Mutex<BTreeMap<String, Topic>>,
    /// Number of the newest change.
    changed: watch::Sender<u64>,
}

struct Topic {
    change: u64,
    json: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Update {
    change: u64,
    topic: String,
    json: Arc<str>,
}

impl Shared {
    /// Returns the oldest change that a page has not seen, as it looks now.
    fn next_after(&self, seen: u64, wanted: Option<&[String]>) -> Option<Update> {
        lock(&self.topics)
            .iter()
            .filter(|(_, topic)| topic.change > seen)
            .filter(|(name, _)| wanted.is_none_or(|wanted| wanted.contains(name)))
            .min_by_key(|(_, topic)| topic.change)
            .map(|(name, topic)| Update {
                change: topic.change,
                topic: name.clone(),
                json: Arc::clone(&topic.json),
            })
    }
}

impl Default for LiveState {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveState {
    /// Creates a state without topics.
    #[must_use]
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                topics: Mutex::default(),
                changed: watch::Sender::new(0),
            }),
            prefix: String::new(),
        }
    }

    /// Returns a handle whose topics belong to a plugin: `snapshot` becomes
    /// `example-plugin/snapshot`.
    #[must_use]
    pub fn for_plugin(&self, plugin_id: &PluginId) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            prefix: format!("{plugin_id}/"),
        }
    }

    /// Replaces the value of a topic. Pages only hear about it if it is different.
    ///
    /// # Panics
    ///
    /// Panics if `topic` contains a line break.
    pub fn publish(&self, topic: &str, value: &(impl Serialize + ?Sized)) {
        assert!(!topic.contains(['\n', '\r']), "invalid topic {topic:?}");
        let json = match serde_json::to_string(value) {
            Ok(json) => json,
            Err(error) => {
                tracing::error!(topic, %error, "a value cannot be written as JSON");
                return;
            }
        };
        let topic = format!("{}{topic}", self.prefix);
        let mut topics = lock(&self.shared.topics);
        if topics.get(&topic).is_some_and(|old| *old.json == *json) {
            return;
        }
        let change = *self.shared.changed.borrow() + 1;
        let json = json.into();
        topics.insert(topic, Topic { change, json });
        self.shared.changed.send_replace(change);
    }

    /// Returns the newest value of a topic as JSON.
    #[must_use]
    pub fn get(&self, topic: &str) -> Option<Arc<str>> {
        lock(&self.shared.topics)
            .get(&format!("{}{topic}", self.prefix))
            .map(|topic| Arc::clone(&topic.json))
    }

    fn updates(
        &self,
        wanted: Option<Vec<String>>,
        stop: CancellationToken,
    ) -> impl Stream<Item = Update> + use<> {
        struct Reader {
            shared: Arc<Shared>,
            changed: watch::Receiver<u64>,
            seen: u64,
            pause_until: Instant,
        }
        let reader = Reader {
            shared: Arc::clone(&self.shared),
            changed: self.shared.changed.subscribe(),
            seen: 0,
            pause_until: Instant::now(),
        };
        let wanted = wanted.map(Arc::<[String]>::from);
        stream::unfold(reader, move |mut reader| {
            let wanted = wanted.clone();
            async move {
                loop {
                    // Later changes count as news again, so none is lost between here and below.
                    reader.changed.mark_unchanged();
                    if let Some(update) = reader.shared.next_after(reader.seen, wanted.as_deref()) {
                        reader.seen = update.change;
                        return Some((update, reader));
                    }
                    reader.changed.changed().await.ok()?;
                    sleep_until(reader.pause_until).await;
                    reader.pause_until = Instant::now() + PAUSE;
                }
            }
        })
        .take_until(stop.cancelled_owned())
    }

    /// Answers a request with an event stream. Each event has the name of its topic and the value
    /// as JSON.
    ///
    /// Without `wanted` it covers all topics. It ends when `stop` is cancelled, because a server
    /// waits for open streams before it stops.
    pub fn events(&self, wanted: Option<Vec<String>>, stop: CancellationToken) -> Response {
        let first = Event::default().retry(RECONNECT).comment("connected");
        let updates = self
            .updates(wanted, stop)
            .map(|update| Event::default().event(update.topic).data(&*update.json));
        let events = stream::once(async { first })
            .chain(updates)
            .map(Ok::<_, Infallible>);
        Sse::new(events)
            .keep_alive(KeepAlive::default())
            .into_response()
    }
}

impl fmt::Debug for LiveState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let topics: Vec<String> = lock(&self.shared.topics).keys().cloned().collect();
        formatter
            .debug_struct("LiveState")
            .field("topics", &topics)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use axum::body::to_bytes;

    use super::*;

    async fn next(updates: &mut (impl Stream<Item = Update> + Unpin)) -> (String, String) {
        let update = updates.next().await.expect("an update");
        (update.topic, update.json.to_string())
    }

    fn pair(topic: &str, json: &str) -> (String, String) {
        (topic.to_owned(), json.to_owned())
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_gets_everything_once_and_then_what_changes() {
        let live = LiveState::new();
        let plugin = live.for_plugin(&PluginId::new("example-plugin").expect("valid id"));
        plugin.publish("snapshot", &1);
        live.publish("jobs", "none");
        let mut updates = pin!(live.updates(None, CancellationToken::new()));
        assert_eq!(
            next(&mut updates).await,
            pair("example-plugin/snapshot", "1")
        );
        assert_eq!(next(&mut updates).await, pair("jobs", "\"none\""));

        plugin.publish("snapshot", &1);
        live.publish("jobs", "one");
        assert_eq!(
            next(&mut updates).await,
            pair("jobs", "\"one\""),
            "1 is no news"
        );
        assert_eq!(plugin.get("snapshot").as_deref(), Some("1"));
        assert_eq!(live.get("snapshot"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_page_skips_to_the_newest_value() {
        let live = LiveState::new();
        let mut updates = pin!(live.updates(None, CancellationToken::new()));
        for progress in 0..100_000 {
            live.publish("jobs", &progress);
        }
        live.publish("other", &0);
        live.publish("jobs", "finished");
        assert_eq!(next(&mut updates).await, pair("other", "0"));
        assert_eq!(next(&mut updates).await, pair("jobs", "\"finished\""));
    }

    #[tokio::test(start_paused = true)]
    async fn quick_changes_are_sent_together() {
        let live = LiveState::new();
        let stop = CancellationToken::new();
        let count = tokio::spawn(live.updates(None, stop.clone()).count());
        for number in 0..1000 {
            live.publish("clock", &number);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        stop.cancel();
        let count = count.await.expect("counted");
        assert!((15..=25).contains(&count), "{count} updates in one second");
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_stream_has_names_and_ends_with_the_application() {
        let live = LiveState::new();
        live.publish("jobs", &[1, 2]);
        live.publish("activity", &0);
        let stop = CancellationToken::new();
        let response = live.events(Some(vec!["jobs".to_owned()]), stop.clone());
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let body = tokio::spawn(to_bytes(response.into_body(), usize::MAX));
        tokio::time::sleep(Duration::from_secs(1)).await;
        live.publish("jobs", &[3]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!body.is_finished());
        stop.cancel();
        let body = body.await.expect("ended").expect("complete");
        let body = std::str::from_utf8(&body).expect("text");
        let events: Vec<&str> = body
            .split("\n\n")
            .filter(|event| !event.is_empty())
            .collect();
        assert_eq!(
            events[1..],
            ["event: jobs\ndata: [1,2]", "event: jobs\ndata: [3]"],
            "{body:?}"
        );
        assert!(events[0].contains("retry: 1000"), "{body:?}");
    }
}
