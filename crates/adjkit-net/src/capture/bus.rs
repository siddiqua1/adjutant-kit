use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use adjkit_core::SourceIdentity;
use adjkit_core::time::now_epoch_millis;
use serde::Serialize;
use tokio::sync::Notify;

use super::exchange::ObservedExchange;

/// How much may wait for the consumer before the bus drops the oldest exchanges.
///
/// The newest exchange is always kept, even when it alone is over a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusLimits {
    /// Most exchanges that may wait.
    pub max_exchanges: usize,
    /// Most memory that waiting exchanges may use, in bytes.
    pub max_bytes: usize,
}

impl Default for BusLimits {
    fn default() -> Self {
        Self {
            max_exchanges: 256,
            max_bytes: 64 * 1024 * 1024,
        }
    }
}

/// An exchange together with where it was seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureEnvelope {
    /// The producer that saw the exchange.
    ///
    /// Its `sequence` grows with every exchange on the bus and never repeats, so there are gaps
    /// between the numbers of one source. A gap does not mean a loss; see [`CaptureLoss`].
    pub source: SourceIdentity,
    /// What was seen.
    pub exchange: ObservedExchange,
}

/// Exchanges of one source that were dropped because the consumer was too slow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureLoss {
    /// The producer that saw the exchanges. Its `sequence` is the last number that was lost.
    pub source: SourceIdentity,
    /// How many exchanges are missing.
    pub count: u64,
}

/// What the consumer receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    /// The next exchange.
    Exchange(Box<CaptureEnvelope>),
    /// Exchanges are missing here. They are older than any that follow.
    Lost(CaptureLoss),
}

/// Counts what went through the bus. `received` is always the sum of the next three.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FlowCounters {
    /// Exchanges that were published.
    pub received: u64,
    /// Exchanges that the consumer took.
    pub delivered: u64,
    /// Exchanges that were dropped.
    pub dropped: u64,
    /// Exchanges that wait for the consumer now.
    pub waiting: u64,
    /// When the last exchange was published, in milliseconds since the Unix epoch.
    pub last_seen_ms: Option<u64>,
}

/// Counters of one source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceHealth {
    /// The source. Its `sequence` is the last number it got, or 0.
    pub source: SourceIdentity,
    /// Counters since the source was registered.
    pub counters: FlowCounters,
}

/// Counters of the whole bus and of each source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusHealth {
    /// All sources since the bus was created, including those that are gone.
    pub total: FlowCounters,
    /// Sources that can still publish or have exchanges waiting.
    pub sources: Vec<SourceHealth>,
}

/// Carries exchanges from any number of producers to one consumer.
///
/// Publishing never waits. When the consumer falls behind, the oldest exchanges are dropped,
/// counted, and reported to the consumer as [`CaptureEvent::Lost`].
pub struct CaptureBus {
    shared: Arc<Shared>,
}

impl CaptureBus {
    /// Creates a bus and its only receiver.
    #[must_use]
    pub fn new(limits: BusLimits) -> (Self, CaptureReceiver) {
        let shared = Arc::new(Shared {
            limits,
            state: Mutex::new(State {
                publishers: 1,
                ..State::default()
            }),
            changed: Notify::new(),
        });
        let receiver = CaptureReceiver {
            shared: Arc::clone(&shared),
        };
        (Self { shared }, receiver)
    }

    /// Registers a producer. The `sequence` in `identity` is ignored, because the bus counts.
    ///
    /// Producers with the same identity share their counters.
    #[must_use]
    pub fn source(&self, mut identity: SourceIdentity) -> CaptureSource {
        identity.sequence = 0;
        let mut state = self.shared.lock();
        state.publishers += 1;
        let known = state
            .sources
            .iter()
            .find(|(_, source)| source.identity == identity)
            .map(|(id, _)| *id);
        let id = known.unwrap_or_else(|| {
            state.last_source += 1;
            state.last_source
        });
        state
            .sources
            .entry(id)
            .or_insert_with(|| Source::new(identity))
            .producers += 1;
        CaptureSource {
            shared: Arc::clone(&self.shared),
            id,
        }
    }

    /// Returns the current counters.
    #[must_use]
    pub fn health(&self) -> BusHealth {
        let state = self.shared.lock();
        BusHealth {
            total: state.total,
            sources: state
                .sources
                .values()
                .map(|source| SourceHealth {
                    source: source.identity_with(source.last_sequence),
                    counters: source.counters,
                })
                .collect(),
        }
    }

    /// Ends the stream: the consumer still gets what is waiting, and then `None`.
    ///
    /// Call this after the producers have stopped. Anything published later is dropped.
    pub fn close(&self) {
        self.shared.lock().closed = true;
        self.shared.changed.notify_one();
    }
}

impl Clone for CaptureBus {
    fn clone(&self) -> Self {
        self.shared.lock().publishers += 1;
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for CaptureBus {
    fn drop(&mut self) {
        self.shared.lock().publishers -= 1;
        self.shared.changed.notify_one();
    }
}

impl fmt::Debug for CaptureBus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CaptureBus")
            .field("limits", &self.shared.limits)
            .field("total", &self.shared.lock().total)
            .finish()
    }
}

/// Publishes exchanges under one identity.
pub struct CaptureSource {
    shared: Arc<Shared>,
    id: u64,
}

impl CaptureSource {
    /// Hands an exchange to the consumer. Never waits.
    pub fn publish(&self, exchange: ObservedExchange) {
        // Freed after the lock is released, because this can be many megabytes.
        let _dropped = self
            .shared
            .lock()
            .publish(self.id, exchange, self.shared.limits);
        self.shared.changed.notify_one();
    }
}

impl Clone for CaptureSource {
    fn clone(&self) -> Self {
        let mut state = self.shared.lock();
        state.publishers += 1;
        if let Some(source) = state.sources.get_mut(&self.id) {
            source.producers += 1;
        }
        Self {
            shared: Arc::clone(&self.shared),
            id: self.id,
        }
    }
}

impl Drop for CaptureSource {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.publishers -= 1;
        if let Some(source) = state.sources.get_mut(&self.id) {
            source.producers -= 1;
        }
        state.forget_if_done(self.id);
        drop(state);
        self.shared.changed.notify_one();
    }
}

impl fmt::Debug for CaptureSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.shared.lock();
        let source = state.sources.get(&self.id);
        formatter
            .debug_struct("CaptureSource")
            .field("identity", &source.map(|source| &source.identity))
            .finish()
    }
}

/// Takes exchanges from the bus.
///
/// When this is dropped, everything that is published later is dropped too.
pub struct CaptureReceiver {
    shared: Arc<Shared>,
}

impl CaptureReceiver {
    /// Waits for the next event.
    ///
    /// Returns `None` once nothing more can come: after [`CaptureBus::close`], or when all bus
    /// handles and producers are gone. Nothing is lost when the returned future is dropped
    /// early, so this is safe to use in `tokio::select!`.
    pub async fn recv(&mut self) -> Option<CaptureEvent> {
        loop {
            // `Notify` remembers one change, so a change between the check and the wait still
            // ends the wait.
            match self.shared.lock().take_next() {
                Next::Event(event) => return Some(event),
                Next::End => return None,
                Next::Nothing => {}
            }
            self.shared.changed.notified().await;
        }
    }
}

impl Drop for CaptureReceiver {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.closed = true;
        let _dropped = state.drop_all();
        drop(state);
    }
}

impl fmt::Debug for CaptureReceiver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CaptureReceiver")
            .field("total", &self.shared.lock().total)
            .finish()
    }
}

struct Shared {
    limits: BusLimits,
    state: Mutex<State>,
    changed: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Waiting>,
    waiting_bytes: usize,
    sources: BTreeMap<u64, Source>,
    last_source: u64,
    /// One sequence for all sources. A source that comes back after it was forgotten can thus
    /// never repeat a number.
    last_sequence: u64,
    total: FlowCounters,
    /// Bus handles and producers that still exist.
    publishers: usize,
    closed: bool,
}

struct Waiting {
    source: u64,
    sequence: u64,
    bytes: usize,
    exchange: ObservedExchange,
}

struct Source {
    identity: SourceIdentity,
    producers: usize,
    last_sequence: u64,
    counters: FlowCounters,
    /// Losses that the consumer has not been told about yet.
    lost: u64,
    last_lost_sequence: u64,
}

impl Source {
    fn new(identity: SourceIdentity) -> Self {
        Self {
            identity,
            producers: 0,
            last_sequence: 0,
            counters: FlowCounters::default(),
            lost: 0,
            last_lost_sequence: 0,
        }
    }

    fn identity_with(&self, sequence: u64) -> SourceIdentity {
        SourceIdentity {
            sequence,
            ..self.identity.clone()
        }
    }
}

enum Next {
    Event(CaptureEvent),
    Nothing,
    End,
}

impl State {
    /// Queues an exchange and returns what had to go for it.
    fn publish(
        &mut self,
        id: u64,
        exchange: ObservedExchange,
        limits: BusLimits,
    ) -> Vec<ObservedExchange> {
        let now = Some(now_epoch_millis());
        self.last_sequence += 1;
        let sequence = self.last_sequence;
        self.count(id, |counters| {
            counters.received += 1;
            counters.waiting += 1;
            counters.last_seen_ms = now;
        });
        if let Some(source) = self.sources.get_mut(&id) {
            source.last_sequence = sequence;
        }

        let bytes = exchange.size();
        self.waiting_bytes += bytes;
        self.waiting.push_back(Waiting {
            source: id,
            sequence,
            bytes,
            exchange,
        });
        if self.closed {
            return self.drop_all();
        }
        let mut dropped = Vec::new();
        while self.waiting.len() > 1
            && (self.waiting.len() > limits.max_exchanges || self.waiting_bytes > limits.max_bytes)
        {
            dropped.extend(self.drop_oldest());
        }
        dropped
    }

    fn drop_oldest(&mut self) -> Option<ObservedExchange> {
        let oldest = self.waiting.pop_front()?;
        self.waiting_bytes -= oldest.bytes;
        self.count(oldest.source, |counters| {
            counters.waiting -= 1;
            counters.dropped += 1;
        });
        if let Some(source) = self.sources.get_mut(&oldest.source) {
            source.lost += 1;
            source.last_lost_sequence = oldest.sequence;
        }
        Some(oldest.exchange)
    }

    /// Drops everything. Only for a closed bus, where nobody is left to tell about it.
    fn drop_all(&mut self) -> Vec<ObservedExchange> {
        let dropped = std::iter::from_fn(|| self.drop_oldest()).collect();
        for source in self.sources.values_mut() {
            source.lost = 0;
        }
        self.sources.retain(|_, source| source.producers > 0);
        dropped
    }

    fn take_next(&mut self) -> Next {
        // Dropped exchanges are older than everything that still waits, so losses come first.
        let lossy = self.sources.iter_mut().find(|(_, source)| source.lost > 0);
        if let Some((&id, source)) = lossy {
            let loss = CaptureLoss {
                source: source.identity_with(source.last_lost_sequence),
                count: std::mem::take(&mut source.lost),
            };
            self.forget_if_done(id);
            return Next::Event(CaptureEvent::Lost(loss));
        }
        if let Some(next) = self.waiting.pop_front() {
            self.waiting_bytes -= next.bytes;
            self.count(next.source, |counters| {
                counters.waiting -= 1;
                counters.delivered += 1;
            });
            if let Some(source) = self.sources.get(&next.source) {
                let envelope = CaptureEnvelope {
                    source: source.identity_with(next.sequence),
                    exchange: next.exchange,
                };
                self.forget_if_done(next.source);
                return Next::Event(CaptureEvent::Exchange(Box::new(envelope)));
            }
        }
        if self.closed || self.publishers == 0 {
            Next::End
        } else {
            Next::Nothing
        }
    }

    fn count(&mut self, id: u64, change: impl Fn(&mut FlowCounters)) {
        change(&mut self.total);
        if let Some(source) = self.sources.get_mut(&id) {
            change(&mut source.counters);
        }
    }

    /// Forgets a source without producers once the consumer knows everything about it. Otherwise
    /// a device that reconnects again and again would fill the list.
    fn forget_if_done(&mut self, id: u64) {
        let is_done = |source: &Source| {
            source.producers == 0 && source.counters.waiting == 0 && source.lost == 0
        };
        if self.sources.get(&id).is_some_and(is_done) {
            self.sources.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::thread;
    use std::time::Duration;

    use adjkit_core::SourceKind;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use super::*;
    use crate::capture::{CapturedBody, ObservedRequest, ObservedResponse};

    fn identity(listener: &str, device: Option<&str>) -> SourceIdentity {
        SourceIdentity {
            source_kind: SourceKind::DesktopProxy,
            listener_id: listener.to_owned(),
            plugin_id: None,
            device_id: device.map(str::to_owned),
            account_key: None,
            fencing_generation: None,
            sequence: 99,
        }
    }

    fn exchange(path: &str) -> ObservedExchange {
        ObservedExchange::new(
            ObservedRequest::new("GET", "api.example.test", path),
            Ok(ObservedResponse::new(200, CapturedBody::default())),
        )
    }

    fn limits(max_exchanges: usize) -> BusLimits {
        BusLimits {
            max_exchanges,
            ..BusLimits::default()
        }
    }

    /// Receives the next event. Fails instead of blocking all tests if nothing comes.
    async fn next(receiver: &mut CaptureReceiver) -> Option<CaptureEvent> {
        timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("neither an event nor the end")
    }

    /// Returns `listener path` for an exchange and `listener lost n` for a loss.
    fn describe(event: Option<CaptureEvent>) -> String {
        match event {
            Some(CaptureEvent::Exchange(envelope)) => format!(
                "{} {}",
                envelope.source.listener_id, envelope.exchange.request.path
            ),
            Some(CaptureEvent::Lost(loss)) => {
                format!("{} lost {}", loss.source.listener_id, loss.count)
            }
            None => "end".to_owned(),
        }
    }

    fn assert_counters(counters: FlowCounters, expected: [u64; 4]) {
        let FlowCounters {
            received,
            delivered,
            dropped,
            waiting,
            ..
        } = counters;
        assert_eq!([received, delivered, dropped, waiting], expected);
        assert_eq!(received, delivered + dropped + waiting);
    }

    #[tokio::test]
    async fn concurrent_producers_keep_their_identity_and_order() {
        const PRODUCERS: usize = 4;
        const EXCHANGES: usize = 200;
        let (bus, mut receiver) = CaptureBus::new(limits(PRODUCERS * EXCHANGES));
        let threads: Vec<_> = (0..PRODUCERS)
            .map(|producer| {
                let device = format!("device-{producer:02}");
                let source = bus.source(identity("shared", Some(&device)));
                thread::spawn(move || {
                    for number in 0..EXCHANGES {
                        source.publish(exchange(&format!("/{device}/{number}")));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        bus.close();

        let mut last_sequence = 0;
        let mut next_number = HashMap::new();
        while let Some(event) = next(&mut receiver).await {
            let CaptureEvent::Exchange(envelope) = event else {
                panic!("nothing should be lost: {event:?}");
            };
            assert!(envelope.source.sequence > last_sequence);
            last_sequence = envelope.source.sequence;
            let device = envelope.source.device_id.unwrap();
            let number = next_number.entry(device.clone()).or_insert(0);
            assert_eq!(
                envelope.exchange.request.path,
                format!("/{device}/{number}")
            );
            *number += 1;
        }
        assert_eq!(next_number.len(), PRODUCERS);
        assert!(next_number.values().all(|&count| count == EXCHANGES));
    }

    #[tokio::test]
    async fn a_full_bus_drops_the_oldest_and_says_whose() {
        let (bus, mut receiver) = CaptureBus::new(limits(2));
        let first = bus.source(identity("first", None));
        let second = bus.source(identity("second", None));
        first.publish(exchange("/1"));
        second.publish(exchange("/2"));
        first.publish(exchange("/3"));
        first.publish(exchange("/4"));
        first.publish(exchange("/5"));

        let health = bus.health();
        assert_counters(health.total, [5, 0, 3, 2]);
        assert_counters(health.sources[0].counters, [4, 0, 2, 2]);
        assert_counters(health.sources[1].counters, [1, 0, 1, 0]);
        assert_eq!(health.sources[0].source.sequence, 5);
        assert!(health.sources[1].counters.last_seen_ms.is_some());

        assert_eq!(describe(next(&mut receiver).await), "first lost 2");
        assert_eq!(describe(next(&mut receiver).await), "second lost 1");
        assert_eq!(describe(next(&mut receiver).await), "first /4");

        // A loss that happens now concerns what was next in line.
        first.publish(exchange("/6"));
        first.publish(exchange("/7"));
        let Some(CaptureEvent::Lost(loss)) = next(&mut receiver).await else {
            panic!("the loss should come before the exchanges after it");
        };
        assert_eq!((loss.count, loss.source.sequence), (1, 5));
        assert_eq!(describe(next(&mut receiver).await), "first /6");
        assert_eq!(describe(next(&mut receiver).await), "first /7");
        assert_counters(bus.health().total, [7, 3, 4, 0]);
    }

    #[tokio::test]
    async fn large_exchanges_count_by_memory() {
        let large = |path: &str| {
            let mut exchange = exchange(path);
            // Mostly empty, like after growing piece by piece.
            exchange.request.body = CapturedBody::complete(Vec::with_capacity(100_000));
            exchange
        };
        let (bus, mut receiver) = CaptureBus::new(BusLimits {
            max_exchanges: 100,
            max_bytes: 250_000,
        });
        let source = bus.source(identity("main", None));
        source.publish(large("/1"));
        source.publish(large("/2"));
        assert_eq!(bus.health().total.dropped, 0);
        source.publish(large("/3"));
        assert_eq!(describe(next(&mut receiver).await), "main lost 1");
        assert_eq!(describe(next(&mut receiver).await), "main /2");
        assert_eq!(describe(next(&mut receiver).await), "main /3");

        // One exchange over the limit is still better than none.
        let mut huge = exchange("/huge");
        huge.request.body = CapturedBody::complete(vec![0; 300_000]);
        source.publish(huge);
        assert_eq!(describe(next(&mut receiver).await), "main /huge");
        source.publish(large("/4"));
        source.publish(large("/5"));
        assert_eq!(describe(next(&mut receiver).await), "main /4");
    }

    #[tokio::test]
    async fn the_stream_ends_when_nobody_can_publish() {
        let (bus, mut receiver) = CaptureBus::new(BusLimits::default());
        let source = bus.source(identity("main", None));
        source.publish(exchange("/last"));
        drop((bus, source));
        assert_eq!(describe(next(&mut receiver).await), "main /last");
        assert_eq!(describe(next(&mut receiver).await), "end");
    }

    #[tokio::test]
    async fn a_waiting_consumer_notices_the_end() {
        for way in ["the bus leaves last", "the source leaves last", "closed"] {
            let (bus, mut receiver) = CaptureBus::new(BusLimits::default());
            let source = bus.source(identity("main", None));
            let waiting = tokio::spawn(async move { next(&mut receiver).await });
            yield_now().await;
            // In between, the consumer looks once more and goes on waiting.
            let _still_open = match way {
                "the bus leaves last" => {
                    drop(source);
                    yield_now().await;
                    drop(bus);
                    None
                }
                "the source leaves last" => {
                    drop(bus);
                    yield_now().await;
                    drop(source);
                    None
                }
                _ => {
                    bus.close();
                    Some((bus, source))
                }
            };
            assert_eq!(waiting.await.expect(way), None);
        }
    }

    #[tokio::test]
    async fn closing_delivers_what_waits_and_drops_the_rest() {
        let (bus, mut receiver) = CaptureBus::new(BusLimits::default());
        let source = bus.source(identity("main", None));
        source.publish(exchange("/before"));
        bus.close();
        assert_eq!(describe(next(&mut receiver).await), "main /before");
        assert_eq!(describe(next(&mut receiver).await), "end");

        source.publish(exchange("/after"));
        assert_eq!(describe(next(&mut receiver).await), "end");
        assert_counters(bus.health().total, [2, 1, 1, 0]);
    }

    #[tokio::test]
    async fn nothing_piles_up_without_a_receiver() {
        let (bus, receiver) = CaptureBus::new(BusLimits::default());
        let source = bus.source(identity("main", None));
        source.publish(exchange("/1"));
        drop(receiver);
        source.publish(exchange("/2"));
        assert_counters(bus.health().total, [2, 0, 2, 0]);
        assert!(bus.shared.lock().waiting.is_empty());
    }

    #[tokio::test]
    async fn a_source_that_comes_back_continues_the_sequence() {
        let (bus, mut receiver) = CaptureBus::new(BusLimits::default());
        let old = bus.source(identity("main", None));
        let same = bus.source(SourceIdentity {
            sequence: 5,
            ..identity("main", None)
        });
        old.publish(exchange("/1"));
        same.publish(exchange("/2"));
        assert_eq!(bus.health().sources.len(), 1);
        assert_eq!(bus.health().sources[0].counters.received, 2);
        drop((old, same));

        assert_eq!(bus.health().sources.len(), 1, "two exchanges still wait");
        for expected in 1..=2 {
            let Some(CaptureEvent::Exchange(envelope)) = next(&mut receiver).await else {
                panic!("two exchanges wait");
            };
            assert_eq!(envelope.source.sequence, expected);
        }
        assert_eq!(bus.health().sources.len(), 0);

        bus.source(identity("main", None)).publish(exchange("/3"));
        let Some(CaptureEvent::Exchange(envelope)) = next(&mut receiver).await else {
            panic!("one exchange waits");
        };
        assert_eq!(envelope.source.sequence, 3);
        assert_eq!(bus.health().total.received, 3);
    }
}
